//! Pre-switch recovery snapshot, CAS-safe credential rollback, and bounded
//! post-launch login verification watchdog for Antigravity Desktop switches.
//!
//! Never log raw tokens, secrets, paths, or account emails.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use tauri::Emitter;

use crate::models::Account;
use crate::modules::{
    account, antigravity_credential, antigravity_legacy_instance, antigravity_official_quota,
    antigravity_paths, antigravity_switch_diagnostics as diag, atomic_write, instance, logger,
    process, secure_account_storage,
};

const SNAPSHOT_FILE: &str = "antigravity_last_pre_switch_snapshot.json";
const SNAPSHOT_ENVELOPE_KIND: &str = "antigravity-pre-switch-snapshot";
const WATCHDOG_POLL_INTERVAL: Duration = Duration::from_secs(2);
const WATCHDOG_MAX_WAIT: Duration = Duration::from_secs(26);
const WATCHDOG_EARLY_EXIT_MIN_ELAPSED: Duration = Duration::from_secs(6);
const WATCHDOG_LS_PROBE_MIN_ELAPSED: Duration = Duration::from_secs(4);
const WATCHDOG_DEAD_PROCESS_TICKS_REQUIRED: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DefaultBindingSnapshot {
    pub bind_account_id: Option<String>,
    pub follow_local_account: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ActiveCredentialTarget {
    UnifiedKeychain,
    UnifiedFile(PathBuf),
    LegacyKeychain,
    LegacyFile(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileChangeRecord {
    pub path: PathBuf,
    pub previous: Option<String>,
    pub written: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PreSwitchSnapshot {
    pub run_id: Option<u64>,
    pub target_account_id: String,
    pub target_email: String,
    pub target_unified: bool,
    pub desktop_is_shared: bool,
    pub ide_is_shared: bool,
    pub previous_current_account_id: Option<String>,
    pub previous_current_account_email: Option<String>,
    pub previous_desktop_default: Option<DefaultBindingSnapshot>,
    pub previous_ide_default: Option<DefaultBindingSnapshot>,
    pub gemini_dir: PathBuf,
    pub profile_dir: Option<PathBuf>,
    pub file_only_before: bool,
    pub unified_route_before: bool,
    pub previous_unified_keychain: Option<String>,
    pub previous_legacy_keychain: Option<String>,
    pub previous_files: Vec<(PathBuf, Option<String>)>,
    pub credential_user_scope_path: Option<PathBuf>,
    pub previous_credential_user_scope: Option<String>,
    pub app_storage_existed: bool,
    pub previous_app_storage_last_login_username: Option<String>,
    pub written_target: Option<ActiveCredentialTarget>,
    pub written_payload_sha256: Option<String>,
    pub written_files: Vec<FileChangeRecord>,
    pub scope_removed_before_launch: bool,
    pub captured_at_unix: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RollbackOutcome {
    Restored,
    SkippedExternalChange,
    NothingToRestore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WatchdogOutcome {
    AbortedSuperseded,
    ConfirmedScope,
    ConfirmedClientSnapshot,
    ConfirmedLanguageServer,
    AbortedCredentialChanged,
    RolledBack,
    RollbackSkipped,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AntigravitySwitchRolledBackPayload {
    pub failed_account_id: String,
    pub failed_email: String,
    pub restored_account_id: Option<String>,
    pub restored_email: Option<String>,
    pub reason: String,
}

fn read_optional_file(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn tracked_gemini_paths(gemini_dir: &Path) -> Vec<PathBuf> {
    let cli_dir = gemini_dir.join("antigravity-cli");
    vec![
        gemini_dir.join(antigravity_credential::DESKTOP_UNIFIED_FILE),
        gemini_dir.join(antigravity_credential::DESKTOP_LEGACY_FILE),
        gemini_dir.join(antigravity_credential::DESKTOP_UNIFIED_SESSION_FILE),
        gemini_dir.join(antigravity_credential::DESKTOP_UNIFIED_FILE_FLAG),
        cli_dir.join(antigravity_credential::CLI_UNIFIED_TOKEN_FILE_NAME),
        cli_dir.join(antigravity_credential::CLI_UNIFIED_SESSION_FILE_NAME),
        cli_dir.join(antigravity_credential::CLI_TOKEN_FILE_NAME),
    ]
}

fn snapshot_file_path() -> Result<PathBuf, String> {
    Ok(account::get_data_dir()?.join(SNAPSHOT_FILE))
}

fn is_scope_recreated_non_empty(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .is_some_and(|content| !content.trim().is_empty())
}

fn log_stage(run_id: Option<u64>, stage: &str, details: &str) {
    match run_id {
        Some(id) => logger::log_info(&format!("[AG Switch] run={id} stage={stage} {details}")),
        None => logger::log_info(&format!("[AG Switch] stage={stage} {details}")),
    }
}

fn log_stage_warn(run_id: Option<u64>, stage: &str, details: &str) {
    match run_id {
        Some(id) => logger::log_warn(&format!("[AG Switch] run={id} stage={stage} {details}")),
        None => logger::log_warn(&format!("[AG Switch] stage={stage} {details}")),
    }
}

impl PreSwitchSnapshot {
    /// Capture live pre-switch credentials, desktop profile metadata, and Cockpit
    /// default bindings BEFORE overwriting anything on disk or in the OS keychain.
    pub(crate) fn capture(
        account_target: &Account,
        desktop_is_shared: bool,
        ide_is_shared: bool,
    ) -> Option<Self> {
        let home = dirs::home_dir()?;
        let gemini_dir = home.join(".gemini");
        let profile_dir = antigravity_paths::legacy_default_user_data_dir().ok();
        let (file_only_before, unified_route_before) =
            antigravity_credential::desktop_storage_route(&gemini_dir).unwrap_or((false, false));
        let target_unified = account_target.token.is_unified_oauth();

        let previous_unified_keychain =
            if !file_only_before && (unified_route_before || target_unified) {
                antigravity_credential::read_system_secret_raw(
                    antigravity_credential::UNIFIED_KEYCHAIN_USER,
                )
                .ok()
                .flatten()
            } else {
                None
            };
        let previous_legacy_keychain =
            if !file_only_before && (!unified_route_before || !target_unified) {
                antigravity_credential::read_system_secret_raw(
                    antigravity_credential::LEGACY_KEYCHAIN_USER,
                )
                .ok()
                .flatten()
            } else {
                None
            };

        let previous_files = tracked_gemini_paths(&gemini_dir)
            .into_iter()
            .map(|path| {
                let content = read_optional_file(&path);
                (path, content)
            })
            .collect();

        let credential_user_scope_path = profile_dir
            .as_ref()
            .map(|dir| dir.join("credential-user-scope"));
        let previous_credential_user_scope = credential_user_scope_path
            .as_deref()
            .and_then(read_optional_file);

        let (app_storage_existed, previous_app_storage_last_login_username) = match profile_dir
            .as_deref()
            .and_then(|dir| {
                antigravity_credential::read_desktop_app_storage_last_login_username(dir).ok()
            })
            .flatten()
        {
            Some(username) => (true, username),
            None => (false, None),
        };

        let previous_current_account_id = account::get_current_account_id().ok().flatten();
        let previous_current_account_email = previous_current_account_id
            .as_deref()
            .and_then(|id| account::load_account(id).ok())
            .map(|acc| acc.email);

        let previous_desktop_default = desktop_is_shared
            .then(|| antigravity_legacy_instance::load_default_settings().ok())
            .flatten()
            .map(|settings| DefaultBindingSnapshot {
                bind_account_id: settings.bind_account_id,
                follow_local_account: settings.follow_local_account,
            });
        let previous_ide_default = ide_is_shared
            .then(|| instance::load_default_settings().ok())
            .flatten()
            .map(|settings| DefaultBindingSnapshot {
                bind_account_id: settings.bind_account_id,
                follow_local_account: settings.follow_local_account,
            });

        let snapshot = Self {
            run_id: diag::current(),
            target_account_id: account_target.id.clone(),
            target_email: account_target.email.clone(),
            target_unified,
            desktop_is_shared,
            ide_is_shared,
            previous_current_account_id,
            previous_current_account_email,
            previous_desktop_default,
            previous_ide_default,
            gemini_dir,
            profile_dir,
            file_only_before,
            unified_route_before,
            previous_unified_keychain,
            previous_legacy_keychain,
            previous_files,
            credential_user_scope_path,
            previous_credential_user_scope,
            app_storage_existed,
            previous_app_storage_last_login_username,
            written_target: None,
            written_payload_sha256: None,
            written_files: Vec::new(),
            scope_removed_before_launch: false,
            captured_at_unix: chrono::Utc::now().timestamp(),
        };
        snapshot.persist_best_effort();
        Some(snapshot)
    }

    /// Record the exact active credential target, SHA-256 fingerprint, and modified files
    /// immediately after `write_credentials` + `sync_desktop_profile_state` succeed.
    pub(crate) fn record_written_state(&mut self) {
        self.record_written_state_with(antigravity_credential::read_system_secret_raw);
        self.persist_best_effort();
    }

    fn record_written_state_with(
        &mut self,
        read_keychain: impl Fn(&str) -> Result<Option<String>, String>,
    ) {
        let (file_only_after, _) =
            antigravity_credential::desktop_storage_route(&self.gemini_dir)
                .unwrap_or((self.file_only_before, self.target_unified));
        let unified_file = self
            .gemini_dir
            .join(antigravity_credential::DESKTOP_UNIFIED_FILE);
        let legacy_file = self
            .gemini_dir
            .join(antigravity_credential::DESKTOP_LEGACY_FILE);

        let (target, raw_written) = if self.target_unified {
            if !file_only_after {
                match read_keychain(antigravity_credential::UNIFIED_KEYCHAIN_USER)
                    .ok()
                    .flatten()
                {
                    Some(raw) => (Some(ActiveCredentialTarget::UnifiedKeychain), Some(raw)),
                    None => (
                        Some(ActiveCredentialTarget::UnifiedFile(unified_file.clone())),
                        read_optional_file(&unified_file),
                    ),
                }
            } else {
                (
                    Some(ActiveCredentialTarget::UnifiedFile(unified_file.clone())),
                    read_optional_file(&unified_file),
                )
            }
        } else if !file_only_after {
            match read_keychain(antigravity_credential::LEGACY_KEYCHAIN_USER)
                .ok()
                .flatten()
            {
                Some(raw) => (Some(ActiveCredentialTarget::LegacyKeychain), Some(raw)),
                None => (
                    Some(ActiveCredentialTarget::LegacyFile(legacy_file.clone())),
                    read_optional_file(&legacy_file),
                ),
            }
        } else {
            (
                Some(ActiveCredentialTarget::LegacyFile(legacy_file.clone())),
                read_optional_file(&legacy_file),
            )
        };

        self.written_payload_sha256 = raw_written
            .as_deref()
            .and_then(antigravity_credential::normalized_secret_sha256);
        self.written_target = self.written_payload_sha256.as_ref().and(target);

        self.written_files = self
            .previous_files
            .iter()
            .filter_map(|(path, prev)| {
                let current = read_optional_file(path);
                if &current != prev {
                    Some(FileChangeRecord {
                        path: path.clone(),
                        previous: prev.clone(),
                        written: current,
                    })
                } else {
                    None
                }
            })
            .collect();

        self.scope_removed_before_launch = self
            .previous_credential_user_scope
            .as_deref()
            .is_some_and(|prev| !prev.trim().is_empty())
            && self
                .credential_user_scope_path
                .as_deref()
                .is_some_and(|path| !is_scope_recreated_non_empty(path));
    }

    pub(crate) fn has_previous_live_unified(&self) -> bool {
        if self.previous_unified_keychain.is_some() {
            return true;
        }
        let unified_file = self
            .gemini_dir
            .join(antigravity_credential::DESKTOP_UNIFIED_FILE);
        self.previous_files
            .iter()
            .any(|(path, content)| path == &unified_file && content.is_some())
    }

    pub(crate) fn eligible_for_post_launch_watchdog(&self) -> bool {
        self.target_unified
            && self.run_id.is_some()
            && self.written_target.is_some()
            && self.written_payload_sha256.is_some()
            && self.has_previous_live_unified()
            && self.scope_removed_before_launch
    }

    /// Persist encrypted recovery snapshot atomically with restricted file permissions
    /// (`0o600` on Unix, AES-256-GCM envelope on all platforms, no `.bak` file, never logged).
    pub(crate) fn persist(&self) -> Result<(), String> {
        let path = snapshot_file_path()?;
        let encrypted =
            secure_account_storage::serialize_account_file(SNAPSHOT_ENVELOPE_KIND, self)?;
        atomic_write::write_secret_string_atomic(&path, &encrypted)
    }

    fn persist_best_effort(&self) {
        if self.persist().is_err() {
            log_stage_warn(
                self.run_id,
                "snapshot",
                "status=persist_failed fallback=in_memory_only",
            );
        }
    }
}

#[cfg(test)]
fn load_persisted_snapshot_from(data_dir: &Path) -> Result<Option<PreSwitchSnapshot>, String> {
    let path = data_dir.join(SNAPSHOT_FILE);
    if !path.is_file() {
        return Ok(None);
    }
    let key = data_dir.join("secure-account-storage.key");
    secure_account_storage::read_account_file_readonly(&path, &key).map(Some)
}

fn read_live_written_target(
    target: &ActiveCredentialTarget,
    read_keychain: &impl Fn(&str) -> Result<Option<String>, String>,
) -> Result<Option<String>, String> {
    match target {
        ActiveCredentialTarget::UnifiedKeychain => {
            read_keychain(antigravity_credential::UNIFIED_KEYCHAIN_USER)
        }
        ActiveCredentialTarget::LegacyKeychain => {
            read_keychain(antigravity_credential::LEGACY_KEYCHAIN_USER)
        }
        ActiveCredentialTarget::UnifiedFile(path) | ActiveCredentialTarget::LegacyFile(path) => {
            match std::fs::read_to_string(path) {
                Ok(content) => Ok(Some(content)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err.to_string()),
            }
        }
    }
}

fn live_credential_matches_snapshot(
    snapshot: &PreSwitchSnapshot,
    read_keychain: &impl Fn(&str) -> Result<Option<String>, String>,
) -> bool {
    let (Some(target), Some(expected_sha)) = (
        snapshot.written_target.as_ref(),
        snapshot.written_payload_sha256.as_deref(),
    ) else {
        return false;
    };
    let Ok(Some(live_raw)) = read_live_written_target(target, read_keychain) else {
        return false;
    };
    antigravity_credential::normalized_secret_sha256(&live_raw).as_deref() == Some(expected_sha)
}

fn restore_default_binding_desktop(prev: &DefaultBindingSnapshot) -> Result<(), String> {
    if prev.follow_local_account {
        antigravity_legacy_instance::update_default_settings(None, None, Some(true))?;
    } else {
        antigravity_legacy_instance::update_default_settings(
            Some(prev.bind_account_id.clone()),
            None,
            Some(false),
        )?;
    }
    Ok(())
}

fn restore_default_binding_ide(prev: &DefaultBindingSnapshot) -> Result<(), String> {
    if prev.follow_local_account {
        instance::update_default_settings(None, None, Some(true))?;
    } else {
        instance::update_default_settings(Some(prev.bind_account_id.clone()), None, Some(false))?;
    }
    Ok(())
}

fn restore_cockpit_account_state(snapshot: &PreSwitchSnapshot) -> Result<(), String> {
    if let Some(prev_id) = snapshot.previous_current_account_id.as_deref() {
        account::set_current_account_id(prev_id)?;
    }
    if snapshot.desktop_is_shared {
        if let Some(prev) = snapshot.previous_desktop_default.as_ref() {
            restore_default_binding_desktop(prev)?;
        }
    }
    if snapshot.ide_is_shared {
        if let Some(prev) = snapshot.previous_ide_default.as_ref() {
            restore_default_binding_ide(prev)?;
        }
    }
    Ok(())
}

/// CAS-safe rollback: verifies that the live OS/file credential store STILL holds
/// the exact payload written by THIS switch (and that `credential-user-scope` has
/// not been recreated by a fresh login) before restoring previous credentials,
/// desktop profile state, and Cockpit default bindings.
pub(crate) fn rollback_if_unchanged(
    snapshot: &PreSwitchSnapshot,
) -> Result<RollbackOutcome, String> {
    rollback_if_unchanged_with(
        snapshot,
        antigravity_credential::read_system_secret_raw,
        antigravity_credential::write_system_secret_raw_safe,
        restore_cockpit_account_state,
    )
}

pub(crate) fn rollback_if_unchanged_with(
    snapshot: &PreSwitchSnapshot,
    read_keychain: impl Fn(&str) -> Result<Option<String>, String>,
    write_keychain: impl Fn(&str, &str) -> Result<(), String>,
    restore_account_state: impl FnOnce(&PreSwitchSnapshot) -> Result<(), String>,
) -> Result<RollbackOutcome, String> {
    let (Some(target), Some(_)) = (
        snapshot.written_target.as_ref(),
        snapshot.written_payload_sha256.as_deref(),
    ) else {
        return Ok(RollbackOutcome::NothingToRestore);
    };

    // Never overwrite if the official client already created a fresh credential-user-scope.
    if snapshot.scope_removed_before_launch
        && snapshot
            .credential_user_scope_path
            .as_deref()
            .is_some_and(is_scope_recreated_non_empty)
    {
        log_stage(
            snapshot.run_id,
            "rollback",
            "status=skipped_external_change reason=scope_recreated",
        );
        return Ok(RollbackOutcome::SkippedExternalChange);
    }

    // Strict CAS check on the live active credential store.
    if !live_credential_matches_snapshot(snapshot, &read_keychain) {
        log_stage(snapshot.run_id, "rollback", "status=skipped_external_change");
        return Ok(RollbackOutcome::SkippedExternalChange);
    }

    // 1. Restore active OS keychain slot if it existed before this switch.
    match target {
        ActiveCredentialTarget::UnifiedKeychain => {
            if let Some(prev_raw) = snapshot.previous_unified_keychain.as_deref() {
                write_keychain(antigravity_credential::UNIFIED_KEYCHAIN_USER, prev_raw)?;
            }
        }
        ActiveCredentialTarget::LegacyKeychain => {
            if let Some(prev_raw) = snapshot.previous_legacy_keychain.as_deref() {
                write_keychain(antigravity_credential::LEGACY_KEYCHAIN_USER, prev_raw)?;
            }
        }
        ActiveCredentialTarget::UnifiedFile(_) | ActiveCredentialTarget::LegacyFile(_) => {}
    }

    // 2. Restore modified ~/.gemini and CLI files in reverse order using CAS file replacement.
    for change in snapshot.written_files.iter().rev() {
        let _ = atomic_write::replace_secret_string_if_matches(
            &change.path,
            change.written.as_deref(),
            change.previous.as_deref(),
        )?;
    }

    // 3. Restore credential-user-scope if it existed before switch (only when still absent).
    if let (Some(scope_path), Some(prev_scope)) = (
        snapshot.credential_user_scope_path.as_deref(),
        snapshot.previous_credential_user_scope.as_deref(),
    ) {
        let _ = atomic_write::replace_secret_string_if_matches(
            scope_path,
            None,
            Some(prev_scope),
        )?;
    }

    // 4. Restore app_storage.json `agy.onboarding.lastLoginUsername` CAS-safely.
    if snapshot.app_storage_existed {
        if let Some(profile_dir) = snapshot.profile_dir.as_deref() {
            if let Err(err) =
                antigravity_credential::restore_desktop_app_storage_last_login_username(
                    profile_dir,
                    &snapshot.target_email,
                    snapshot.previous_app_storage_last_login_username.as_deref(),
                )
            {
                logger::log_warn(&format!(
                    "[Antigravity] 回滚 app_storage.json 登录名失败（已忽略）: {err}"
                ));
            }
        }
    }

    // 5. Restore Cockpit current_account_id and desktop/IDE default bindings.
    restore_account_state(snapshot)?;

    log_stage(snapshot.run_id, "rollback", "status=restored");
    Ok(RollbackOutcome::Restored)
}

/// Broadcast account/current-account refresh events and the dedicated rollback banner
/// event to the frontend + tray after a CAS-verified rollback restores the previous session.
pub(crate) fn emit_rollback_notifications(snapshot: &PreSwitchSnapshot, reason: &str) {
    crate::modules::websocket::broadcast_data_changed("antigravity_switch_rolled_back");
    if let (Some(prev_id), Some(prev_email)) = (
        snapshot.previous_current_account_id.as_deref(),
        snapshot.previous_current_account_email.as_deref(),
    ) {
        crate::modules::websocket::broadcast_account_switched(prev_id, prev_email);
    }

    let Some(app) = crate::get_app_handle() else {
        return;
    };

    let mut sync_payload = serde_json::json!({
        "platformId": "antigravity",
        "reason": "antigravity_switch_rolled_back",
    });
    if let Some(prev_id) = snapshot.previous_current_account_id.as_deref() {
        sync_payload["accountId"] = serde_json::json!(prev_id);
    }
    let _ = app.emit("accounts:changed", sync_payload.clone());
    let _ = app.emit("accounts:current-changed", sync_payload);
    let _ = app.emit(
        "antigravity:switch-rolled-back",
        AntigravitySwitchRolledBackPayload {
            failed_account_id: snapshot.target_account_id.clone(),
            failed_email: snapshot.target_email.clone(),
            restored_account_id: snapshot.previous_current_account_id.clone(),
            restored_email: snapshot.previous_current_account_email.clone(),
            reason: reason.to_string(),
        },
    );
    let _ = crate::modules::tray::update_tray_menu(app);
}

/// Spawn a bounded background watchdog for a launched Antigravity Desktop unified switch.
/// Waits for official client sign-in confirmation (`credential-user-scope` recreated,
/// CDP `client_snapshot` account match, local LS RPC auth, or external credential rotation).
/// If confirmation never arrives within the grace window (or the launched process exits
/// prematurely) AND no newer switch started AND live credential CAS still matches what this
/// switch wrote, atomically rolls back to the pre-switch snapshot and notifies the user.
pub(crate) fn spawn_post_launch_login_watchdog(
    snapshot: PreSwitchSnapshot,
    launched_pid: Option<u32>,
) {
    if !snapshot.eligible_for_post_launch_watchdog() {
        return;
    }
    let started_at_wall = SystemTime::now();
    tokio::spawn(async move {
        let target_email = snapshot.target_email.clone();
        let _outcome = run_post_launch_login_watchdog_with(
            snapshot,
            WATCHDOG_POLL_INTERVAL,
            WATCHDOG_MAX_WAIT,
            WATCHDOG_EARLY_EXIT_MIN_ELAPSED,
            WATCHDOG_LS_PROBE_MIN_ELAPSED,
            |run_id| diag::latest_run_id() != run_id,
            is_scope_recreated_non_empty,
            |run_id| diag::login_match_state(run_id) == Some(true),
            move || {
                let email = target_email.clone();
                Box::pin(async move {
                    antigravity_official_quota::probe_local_ls_authenticated_for(
                        &email,
                        started_at_wall,
                    )
                    .await
                })
            },
            |snap| {
                let snap = snap.clone();
                Box::pin(async move {
                    tokio::task::spawn_blocking(move || {
                        live_credential_matches_snapshot(
                            &snap,
                            &antigravity_credential::read_system_secret_raw,
                        )
                    })
                    .await
                    .unwrap_or(false)
                })
            },
            move || {
                Box::pin(async move {
                    tokio::task::spawn_blocking(move || {
                        process::resolve_antigravity_legacy_pid(launched_pid, None).is_some()
                    })
                    .await
                    .unwrap_or(true)
                })
            },
            |snap| {
                let snap = snap.clone();
                Box::pin(async move { execute_post_launch_rollback(snap).await })
            },
        )
        .await;
    });
}

async fn execute_post_launch_rollback(
    snapshot: PreSwitchSnapshot,
) -> Result<RollbackOutcome, String> {
    let run_id = snapshot.run_id.unwrap_or(0);
    // Acquire the Antigravity switch gate non-blockingly; if another switch owns it, abort.
    let _permit = match account::try_begin_antigravity_switch(&account::ANTIGRAVITY_SWITCH_GATE) {
        Ok(permit) => permit,
        Err(_) => {
            log_stage(
                snapshot.run_id,
                "post_launch_rollback",
                "status=aborted_switch_busy",
            );
            return Ok(RollbackOutcome::SkippedExternalChange);
        }
    };

    // Re-verify all preconditions under the switch gate before touching any store.
    if diag::latest_run_id() != run_id {
        log_stage(
            snapshot.run_id,
            "post_launch_rollback",
            "status=aborted_superseded",
        );
        return Ok(RollbackOutcome::SkippedExternalChange);
    }
    if diag::login_match_state(run_id) == Some(true) {
        return Ok(RollbackOutcome::SkippedExternalChange);
    }
    if snapshot
        .credential_user_scope_path
        .as_deref()
        .is_some_and(is_scope_recreated_non_empty)
    {
        diag::mark_login_confirmed(run_id, "credential_user_scope");
        return Ok(RollbackOutcome::SkippedExternalChange);
    }

    let snap_for_rollback = snapshot.clone();
    let outcome =
        tokio::task::spawn_blocking(move || rollback_if_unchanged(&snap_for_rollback))
            .await
            .map_err(|err| err.to_string())??;

    if outcome == RollbackOutcome::Restored {
        log_stage(snapshot.run_id, "post_launch_rollback", "status=restored");
        emit_rollback_notifications(&snapshot, "login_unconfirmed");
    }
    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
async fn run_post_launch_login_watchdog_with<
    FLs,
    FCas,
    FRunning,
    FRollback,
>(
    snapshot: PreSwitchSnapshot,
    poll_interval: Duration,
    max_wait: Duration,
    early_exit_min_elapsed: Duration,
    ls_probe_min_elapsed: Duration,
    is_superseded: impl Fn(u64) -> bool,
    is_scope_confirmed: impl Fn(&Path) -> bool,
    is_client_snapshot_confirmed: impl Fn(u64) -> bool,
    is_ls_authenticated: FLs,
    is_cas_still_matching: FCas,
    is_desktop_running: FRunning,
    execute_rollback: FRollback,
) -> WatchdogOutcome
where
    FLs: Fn() -> Pin<Box<dyn Future<Output = bool> + Send>>,
    FCas: Fn(&PreSwitchSnapshot) -> Pin<Box<dyn Future<Output = bool> + Send>>,
    FRunning: Fn() -> Pin<Box<dyn Future<Output = bool> + Send>>,
    FRollback: FnOnce(&PreSwitchSnapshot) -> Pin<Box<dyn Future<Output = Result<RollbackOutcome, String>> + Send>>,
{
    let Some(run_id) = snapshot.run_id else {
        return WatchdogOutcome::RollbackSkipped;
    };
    let started = Instant::now();
    let mut dead_ticks: u8 = 0;

    loop {
        tokio::time::sleep(poll_interval).await;
        let elapsed = started.elapsed();

        if is_superseded(run_id) {
            log_stage(
                Some(run_id),
                "post_launch_watchdog",
                "status=aborted_superseded",
            );
            return WatchdogOutcome::AbortedSuperseded;
        }

        if snapshot
            .credential_user_scope_path
            .as_deref()
            .is_some_and(&is_scope_confirmed)
        {
            diag::mark_login_confirmed(run_id, "credential_user_scope");
            return WatchdogOutcome::ConfirmedScope;
        }

        if is_client_snapshot_confirmed(run_id) {
            return WatchdogOutcome::ConfirmedClientSnapshot;
        }

        if !is_cas_still_matching(&snapshot).await {
            log_stage(
                Some(run_id),
                "post_launch_watchdog",
                "status=aborted_credential_changed",
            );
            return WatchdogOutcome::AbortedCredentialChanged;
        }

        if elapsed >= ls_probe_min_elapsed && is_ls_authenticated().await {
            diag::mark_login_confirmed(run_id, "language_server_rpc");
            return WatchdogOutcome::ConfirmedLanguageServer;
        }

        if elapsed >= early_exit_min_elapsed {
            if !is_desktop_running().await {
                dead_ticks = dead_ticks.saturating_add(1);
                if dead_ticks >= WATCHDOG_DEAD_PROCESS_TICKS_REQUIRED {
                    log_stage_warn(
                        Some(run_id),
                        "post_launch_watchdog",
                        "status=desktop_exited_unconfirmed triggering_rollback=true",
                    );
                    break;
                }
            } else {
                dead_ticks = 0;
            }
        }

        if elapsed >= max_wait {
            log_stage_warn(
                Some(run_id),
                "post_launch_watchdog",
                "status=login_unconfirmed_timeout triggering_rollback=true",
            );
            break;
        }
    }

    match execute_rollback(&snapshot).await {
        Ok(RollbackOutcome::Restored) => WatchdogOutcome::RolledBack,
        Ok(_) => WatchdogOutcome::RollbackSkipped,
        Err(_) => {
            log_stage_warn(
                Some(run_id),
                "post_launch_rollback",
                "status=failed",
            );
            WatchdogOutcome::RollbackSkipped
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };

    fn make_test_snapshot(
        gemini_dir: &Path,
        profile_dir: &Path,
        prev_unified: &str,
        written_unified: &str,
        prev_scope: &str,
    ) -> PreSwitchSnapshot {
        let scope_path = profile_dir.join("credential-user-scope");
        let marker_path = gemini_dir.join(antigravity_credential::DESKTOP_UNIFIED_SESSION_FILE);
        PreSwitchSnapshot {
            run_id: Some(7),
            target_account_id: "acc-target".into(),
            target_email: "target@example.test".into(),
            target_unified: true,
            desktop_is_shared: true,
            ide_is_shared: true,
            previous_current_account_id: Some("acc-prev".into()),
            previous_current_account_email: Some("prev@example.test".into()),
            previous_desktop_default: Some(DefaultBindingSnapshot {
                bind_account_id: Some("acc-prev".into()),
                follow_local_account: false,
            }),
            previous_ide_default: Some(DefaultBindingSnapshot {
                bind_account_id: None,
                follow_local_account: true,
            }),
            gemini_dir: gemini_dir.to_path_buf(),
            profile_dir: Some(profile_dir.to_path_buf()),
            file_only_before: false,
            unified_route_before: true,
            previous_unified_keychain: Some(prev_unified.to_string()),
            previous_legacy_keychain: None,
            previous_files: vec![(marker_path.clone(), Some(String::new()))],
            credential_user_scope_path: Some(scope_path),
            previous_credential_user_scope: Some(prev_scope.to_string()),
            app_storage_existed: true,
            previous_app_storage_last_login_username: Some("prev@example.test".into()),
            written_target: Some(ActiveCredentialTarget::UnifiedKeychain),
            written_payload_sha256: antigravity_credential::normalized_secret_sha256(written_unified),
            written_files: Vec::new(),
            scope_removed_before_launch: true,
            captured_at_unix: 1_800_000_000,
        }
    }

    #[test]
    fn persisted_snapshot_is_encrypted_at_rest_and_roundtrips() {
        let _lock = account::TEST_DATA_DIR_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let data_dir = tempfile::tempdir().unwrap();
        let keys = ["COCKPIT_TOOLS_TEST_DATA_DIR", "COCKPIT_TOOLS_DATA_DIR"];
        let prev_env = keys.map(std::env::var_os);
        for key in keys {
            std::env::set_var(key, data_dir.path());
        }

        let gemini_dir = data_dir.path().join("gemini");
        let profile_dir = data_dir.path().join("profile");
        std::fs::create_dir_all(&gemini_dir).unwrap();
        std::fs::create_dir_all(&profile_dir).unwrap();

        let prev_secret = r#"{"token":{"refresh_token":"SECRET_PREV_RT"},"unified":true}"#;
        let written_secret = r#"{"token":{"refresh_token":"SECRET_TARGET_RT"},"unified":true}"#;
        let snapshot = make_test_snapshot(
            &gemini_dir,
            &profile_dir,
            prev_secret,
            written_secret,
            "u-prev-scope-123",
        );
        snapshot.persist().unwrap();

        let on_disk = std::fs::read_to_string(data_dir.path().join(SNAPSHOT_FILE)).unwrap();
        assert!(!on_disk.contains("SECRET_PREV_RT"));
        assert!(!on_disk.contains("SECRET_TARGET_RT"));
        assert!(!on_disk.contains("u-prev-scope-123"));
        assert!(!on_disk.contains("prev@example.test"));

        let loaded = load_persisted_snapshot_from(data_dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(
            loaded.previous_unified_keychain.as_deref(),
            Some(prev_secret)
        );
        assert_eq!(
            loaded.previous_credential_user_scope.as_deref(),
            Some("u-prev-scope-123")
        );
        assert_eq!(
            loaded.written_payload_sha256,
            snapshot.written_payload_sha256
        );

        for (key, old) in keys.into_iter().zip(prev_env) {
            match old {
                Some(val) => std::env::set_var(key, val),
                None => std::env::remove_var(key),
            }
        }
    }

    #[test]
    fn cas_match_restores_unified_credential_scope_app_storage_and_account_state() {
        let dir = tempfile::tempdir().unwrap();
        let gemini_dir = dir.path().join("gemini");
        let profile_dir = dir.path().join("profile");
        std::fs::create_dir_all(&gemini_dir).unwrap();
        std::fs::create_dir_all(&profile_dir).unwrap();

        let prev_secret = r#"{"token":{"refresh_token":"rt-prev"},"unified":true}"#;
        let written_secret = r#"{"token":{"refresh_token":"rt-target"},"unified":true}"#;
        let app_storage_path = profile_dir.join("app_storage.json");
        std::fs::write(
            &app_storage_path,
            r#"{"agy.onboarding.lastLoginUsername":"target@example.test","keep":123}"#,
        )
        .unwrap();

        let snapshot = make_test_snapshot(
            &gemini_dir,
            &profile_dir,
            prev_secret,
            written_secret,
            "u-prev-scope",
        );

        let keychain = RefCell::new(Some(written_secret.to_string()));
        let restored_state = RefCell::new(false);

        let outcome = rollback_if_unchanged_with(
            &snapshot,
            |user| {
                assert_eq!(user, antigravity_credential::UNIFIED_KEYCHAIN_USER);
                Ok(keychain.borrow().clone())
            },
            |user, val| {
                assert_eq!(user, antigravity_credential::UNIFIED_KEYCHAIN_USER);
                *keychain.borrow_mut() = Some(val.to_string());
                Ok(())
            },
            |snap| {
                assert_eq!(snap.previous_current_account_id.as_deref(), Some("acc-prev"));
                *restored_state.borrow_mut() = true;
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(outcome, RollbackOutcome::Restored);
        assert_eq!(keychain.borrow().as_deref(), Some(prev_secret));
        assert_eq!(
            std::fs::read_to_string(profile_dir.join("credential-user-scope")).unwrap(),
            "u-prev-scope"
        );
        let storage: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&app_storage_path).unwrap()).unwrap();
        assert_eq!(storage["agy.onboarding.lastLoginUsername"], "prev@example.test");
        assert_eq!(storage["keep"], 123);
        assert!(*restored_state.borrow());
    }

    #[test]
    fn cas_mismatch_preserves_external_login_and_refuses_to_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let gemini_dir = dir.path().join("gemini");
        let profile_dir = dir.path().join("profile");
        std::fs::create_dir_all(&gemini_dir).unwrap();
        std::fs::create_dir_all(&profile_dir).unwrap();

        let prev_secret = r#"{"token":{"refresh_token":"rt-prev"},"unified":true}"#;
        let written_secret = r#"{"token":{"refresh_token":"rt-target"},"unified":true}"#;
        let external_secret = r#"{"token":{"refresh_token":"rt-brand-new-manual-login"},"unified":true}"#;
        let app_storage_path = profile_dir.join("app_storage.json");
        std::fs::write(
            &app_storage_path,
            r#"{"agy.onboarding.lastLoginUsername":"target@example.test"}"#,
        )
        .unwrap();

        let snapshot = make_test_snapshot(
            &gemini_dir,
            &profile_dir,
            prev_secret,
            written_secret,
            "u-prev-scope",
        );

        let keychain = RefCell::new(Some(external_secret.to_string()));
        let outcome = rollback_if_unchanged_with(
            &snapshot,
            |_| Ok(keychain.borrow().clone()),
            |_, _| panic!("must NOT overwrite external login on CAS mismatch"),
            |_| panic!("must NOT revert account state on CAS mismatch"),
        )
        .unwrap();

        assert_eq!(outcome, RollbackOutcome::SkippedExternalChange);
        assert_eq!(keychain.borrow().as_deref(), Some(external_secret));
        assert!(!profile_dir.join("credential-user-scope").exists());
    }

    #[test]
    fn recreated_scope_prevents_rollback_even_when_keychain_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let gemini_dir = dir.path().join("gemini");
        let profile_dir = dir.path().join("profile");
        std::fs::create_dir_all(&gemini_dir).unwrap();
        std::fs::create_dir_all(&profile_dir).unwrap();

        let prev_secret = r#"{"token":{"refresh_token":"rt-prev"},"unified":true}"#;
        let written_secret = r#"{"token":{"refresh_token":"rt-target"},"unified":true}"#;
        std::fs::write(profile_dir.join("credential-user-scope"), "u-fresh-login").unwrap();

        let snapshot = make_test_snapshot(
            &gemini_dir,
            &profile_dir,
            prev_secret,
            written_secret,
            "u-prev-scope",
        );
        let outcome = rollback_if_unchanged_with(
            &snapshot,
            |_| Ok(Some(written_secret.to_string())),
            |_, _| panic!("must NOT overwrite when fresh scope exists"),
            |_| panic!("must NOT revert account state when fresh scope exists"),
        )
        .unwrap();
        assert_eq!(outcome, RollbackOutcome::SkippedExternalChange);
        assert_eq!(
            std::fs::read_to_string(profile_dir.join("credential-user-scope")).unwrap(),
            "u-fresh-login"
        );
    }

    #[tokio::test]
    async fn post_launch_watchdog_aborts_on_superseded_run_or_recreated_scope_and_rolls_back_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let gemini_dir = dir.path().join("gemini");
        let profile_dir = dir.path().join("profile");
        std::fs::create_dir_all(&gemini_dir).unwrap();
        std::fs::create_dir_all(&profile_dir).unwrap();

        let prev_secret = r#"{"token":{"refresh_token":"rt-prev"},"unified":true}"#;
        let written_secret = r#"{"token":{"refresh_token":"rt-target"},"unified":true}"#;
        let snap = make_test_snapshot(
            &gemini_dir,
            &profile_dir,
            prev_secret,
            written_secret,
            "u-prev-scope",
        );
        assert!(snap.eligible_for_post_launch_watchdog());

        // Case 1: superseded run_id aborts immediately with zero rollback.
        let rolled = Arc::new(AtomicBool::new(false));
        let rolled_flag = rolled.clone();
        let outcome = run_post_launch_login_watchdog_with(
            snap.clone(),
            Duration::from_millis(5),
            Duration::from_millis(40),
            Duration::from_millis(20),
            Duration::from_millis(10),
            |_| true,
            |_| false,
            |_| false,
            || Box::pin(async { false }),
            |_| Box::pin(async { true }),
            || Box::pin(async { true }),
            move |_| {
                rolled_flag.store(true, Ordering::SeqCst);
                Box::pin(async { Ok(RollbackOutcome::Restored) })
            },
        )
        .await;
        assert_eq!(outcome, WatchdogOutcome::AbortedSuperseded);
        assert!(!rolled.load(Ordering::SeqCst));

        // Case 2: recreated credential-user-scope confirms login with zero rollback.
        let ticks = Arc::new(AtomicUsize::new(0));
        let ticks_clone = ticks.clone();
        let rolled2 = Arc::new(AtomicBool::new(false));
        let rolled2_flag = rolled2.clone();
        let outcome = run_post_launch_login_watchdog_with(
            snap.clone(),
            Duration::from_millis(5),
            Duration::from_millis(100),
            Duration::from_millis(50),
            Duration::from_millis(50),
            |_| false,
            move |_| ticks_clone.fetch_add(1, Ordering::SeqCst) >= 1,
            |_| false,
            || Box::pin(async { false }),
            |_| Box::pin(async { true }),
            || Box::pin(async { true }),
            move |_| {
                rolled2_flag.store(true, Ordering::SeqCst);
                Box::pin(async { Ok(RollbackOutcome::Restored) })
            },
        )
        .await;
        assert_eq!(outcome, WatchdogOutcome::ConfirmedScope);
        assert!(!rolled2.load(Ordering::SeqCst));

        // Case 3: external credential rotation (CAS mismatch) aborts without rollback.
        let rolled3 = Arc::new(AtomicBool::new(false));
        let rolled3_flag = rolled3.clone();
        let outcome = run_post_launch_login_watchdog_with(
            snap.clone(),
            Duration::from_millis(5),
            Duration::from_millis(50),
            Duration::from_millis(30),
            Duration::from_millis(30),
            |_| false,
            |_| false,
            |_| false,
            || Box::pin(async { false }),
            |_| Box::pin(async { false }),
            || Box::pin(async { true }),
            move |_| {
                rolled3_flag.store(true, Ordering::SeqCst);
                Box::pin(async { Ok(RollbackOutcome::Restored) })
            },
        )
        .await;
        assert_eq!(outcome, WatchdogOutcome::AbortedCredentialChanged);
        assert!(!rolled3.load(Ordering::SeqCst));

        // Case 4: unconfirmed after timeout while CAS matches -> executes rollback!
        let rolled4 = Arc::new(AtomicBool::new(false));
        let rolled4_flag = rolled4.clone();
        let outcome = run_post_launch_login_watchdog_with(
            snap.clone(),
            Duration::from_millis(5),
            Duration::from_millis(20),
            Duration::from_millis(100),
            Duration::from_millis(100),
            |_| false,
            |_| false,
            |_| false,
            || Box::pin(async { false }),
            |_| Box::pin(async { true }),
            || Box::pin(async { true }),
            move |_| {
                rolled4_flag.store(true, Ordering::SeqCst);
                Box::pin(async { Ok(RollbackOutcome::Restored) })
            },
        )
        .await;
        assert_eq!(outcome, WatchdogOutcome::RolledBack);
        assert!(rolled4.load(Ordering::SeqCst));

        // Case 5: Desktop exits prematurely before confirming -> rolls back early!
        let rolled5 = Arc::new(AtomicBool::new(false));
        let rolled5_flag = rolled5.clone();
        let outcome = run_post_launch_login_watchdog_with(
            snap,
            Duration::from_millis(5),
            Duration::from_secs(10),
            Duration::from_millis(10),
            Duration::from_secs(10),
            |_| false,
            |_| false,
            |_| false,
            || Box::pin(async { false }),
            |_| Box::pin(async { true }),
            || Box::pin(async { false }),
            move |_| {
                rolled5_flag.store(true, Ordering::SeqCst);
                Box::pin(async { Ok(RollbackOutcome::Restored) })
            },
        )
        .await;
        assert_eq!(outcome, WatchdogOutcome::RolledBack);
        assert!(rolled5.load(Ordering::SeqCst));
    }
}
