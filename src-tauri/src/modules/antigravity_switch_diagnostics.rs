// No raw errors, command lines, paths, account identifiers or token material in events.
use super::{
    antigravity_credential::{token_fingerprint, AntigravityCredentialObservation},
    logger,
};
use std::{
    future::Future,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

tokio::task_local! { static SWITCH: u64; }
static LATEST_RUN_ID: AtomicU64 = AtomicU64::new(0);

pub(crate) fn version(raw: &str) -> &str {
    if !raw.is_empty()
        && raw.len() <= 32
        && raw
            .split('.')
            .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
    {
        raw
    } else {
        "unknown"
    }
}

fn reason(error: &str) -> &'static str {
    let code = error.split(':').next().unwrap_or("").trim();
    match code {
        "ANTIGRAVITY_SWITCH_BUSY" => "busy_or_conflict",
        "ANTIGRAVITY_SWITCH_STATE_SAVE_FAILED" => "state_save",
        "ANTIGRAVITY_SWITCH_ROLLED_BACK" => "switch_rolled_back",
        "ANTIGRAVITY_UNIFIED_LOGIN_UNAVAILABLE" | "ANTIGRAVITY_UNIFIED_LOGIN_REQUIRED" => "unified_login",
        "ANTIGRAVITY_DESKTOP_OUTDATED" | "ANTIGRAVITY_IDE_OUTDATED"
        | "ANTIGRAVITY_VERSION_UNKNOWN" => "client_version",
        "ANTIGRAVITY_SWITCH_PREPARATION_TIMEOUT" => "prepare_timeout",
        "ANTIGRAVITY_WINDOWS_CREDENTIAL_STORE_CAPACITY" => "store_capacity",
        "ANTIGRAVITY_WINDOWS_CREDENTIAL_TOO_LARGE" => "credential_size",
        "ANTIGRAVITY_IDE_INITIALIZATION_REQUIRED" => "ide_uninitialized",
        "ANTIGRAVITY_ACCOUNT_USED_BY_MAIN_INSTANCE"
        | "ANTIGRAVITY_ACCOUNT_USED_BY_NAMED_INSTANCE" => "instance_conflict",
        "APP_PATH_NOT_FOUND" => "missing_app",
        "ANTIGRAVITY_CLI_SWITCHED_TERMINAL_FAILED" => "terminal_launch",
        "ANTIGRAVITY_PROXY_STALE"
        | "PROXY_NODE_STALE"
        | "UNIFIED_PROXY_STALE"
        | "CLIENT_PROXY_STALE"
        | "PROXY_ACCOUNT_STALE"
        | "PROXY_NOT_FOUND"
        | "PROXY_RESOURCE_INVALID"
        | "UNIFIED_PROXY_INVALID" => "proxy_stale",
        "PROXY_LAUNCH_TIMEOUT"
        | "PROXY_PROBE_TIMEOUT"
        | "PROXY_CONNECT_TIMEOUT"
        | "PROXY_RUNTIME_READ_TIMEOUT"
        | "UNIFIED_PROXY_TIMEOUT"
        | "ANTIGRAVITY_PROXY_TIMEOUT" => "proxy_timeout",
        "PROXY_NODE_UNREACHABLE"
        | "PROXY_PROBE_FAILED"
        | "PROXY_PROBE_RESPONSE"
        | "PROXY_CLIENT_FAILED"
        | "PROXY_CONNECT_FAILED"
        | "PROXY_CONNECTION_REFUSED"
        | "PROXY_DNS_FAILED"
        | "PROXY_TLS_FAILED"
        | "PROXY_HANDSHAKE_FAILED"
        | "PROXY_ECH_DNS"
        | "PROXY_FAKE_IP_BLOCKED"
        | "PROXY_TARGET_FAILED"
        | "PROXY_INTERFACE_FAILED"
        | "PROXY_NETWORK_INVALID" => "proxy_unreachable",
        _ if code.starts_with("ANTIGRAVITY_PROXY_")
            || code.starts_with("PROXY_")
            || code.starts_with("UNIFIED_PROXY_") => "proxy_error",
        _ if error.contains("invalid_grant") => "invalid_grant",
        _ => "other",
    }
}

pub(crate) fn current() -> Option<u64> {
    SWITCH.try_with(|id| *id).ok()
}

pub(crate) fn latest_run_id() -> u64 {
    LATEST_RUN_ID.load(Ordering::SeqCst)
}

pub(crate) fn event(fields: std::fmt::Arguments<'_>) {
    let _ = SWITCH.try_with(|id| logger::log_info(&format!("[AG Switch] run={id} {fields}")));
}

pub(crate) async fn run<T>(
    target: &'static str,
    launch: bool,
    operation: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    LATEST_RUN_ID.store(id, Ordering::SeqCst);
    SWITCH.scope(id, async {
        let start = Instant::now();
        event(format_args!("stage=start os={} cockpit={} target={target} launch={launch}", std::env::consts::OS, env!("CARGO_PKG_VERSION")));
        let result = operation.await;
        let elapsed = start.elapsed().as_millis();
        match &result {
            Ok(_) => event(format_args!("stage=finish transaction=ok elapsed_ms={elapsed}")),
            Err(error) => logger::log_warn(&format!(
                "[AG Switch] run={id} stage=finish transaction=failed reason={} elapsed_ms={elapsed}",
                reason(error)
            )),
        }
        result
    }).await
}

// Carry the task-local trace only into the existing blocking transaction.
pub(crate) fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    let id = current();
    tokio::task::spawn_blocking(move || match id {
        Some(id) => SWITCH.sync_scope(id, work),
        None => work(),
    })
}

pub(crate) fn acquired() {
    if let Ok(mut pending) = PENDING.try_lock() {
        *pending = None;
    }
    let (desktop, ide) = crate::commands::system::cached_antigravity_switch_versions();
    event(format_args!(
        "stage=prepare desktop={} ide={}",
        version(desktop.as_deref().unwrap_or_default()),
        version(ide.as_deref().unwrap_or_default())
    ));
}

// The existing watcher holds the switch permit. Compare only in memory and never
// interpret a changed refresh token as proof of a logout or account change.
struct Pending {
    id: u64,
    started: Instant,
    digest: String,
    email_digest: String,
    last_login: Option<bool>,
    login_confirmed: bool,
    last: Option<&'static str>,
}
static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

pub(crate) fn launched(account: &crate::models::Account) {
    let _ = SWITCH.try_with(|id| {
        if let Ok(mut pending) = PENDING.try_lock() {
            *pending = Some(Pending {
                id: *id,
                started: Instant::now(),
                digest: token_fingerprint(&account.token.refresh_token),
                email_digest: token_fingerprint(&account.email.trim().to_ascii_lowercase()),
                last_login: None,
                login_confirmed: false,
                last: None,
            });
        }
    });
}

// A fresh snapshot belongs to the attachment created by this launch.
// Ignore late messages from earlier windows after a subsequent switch.
pub(crate) fn client_snapshot(id: u64, email: &str) {
    let Ok(mut pending) = PENDING.try_lock() else {
        return;
    };
    let Some(watch) = pending.as_mut() else {
        return;
    };
    if let Some(matched) = watch.login(id, email) {
        logger::log_info(&format!(
            "[AG Switch] run={id} stage=post_launch source=client_snapshot account_match={matched}"
        ));
    }
}

pub(crate) fn login_match_state(id: u64) -> Option<bool> {
    let Ok(pending) = PENDING.try_lock() else {
        return None;
    };
    let watch = pending.as_ref()?;
    if watch.id != id {
        return None;
    }
    if watch.login_confirmed {
        Some(true)
    } else {
        watch.last_login
    }
}

pub(crate) fn mark_login_confirmed(id: u64, source: &'static str) {
    let Ok(mut pending) = PENDING.try_lock() else {
        return;
    };
    let Some(watch) = pending.as_mut() else {
        return;
    };
    if watch.id != id || watch.login_confirmed {
        return;
    }
    watch.login_confirmed = true;
    watch.last_login = Some(true);
    logger::log_info(&format!(
        "[AG Switch] run={id} stage=post_launch source={source} login_confirmed=true elapsed_ms={}",
        watch.started.elapsed().as_millis()
    ));
}

impl Pending {
    fn login(&mut self, id: u64, email: &str) -> Option<bool> {
        if self.id != id
            || self.started.elapsed() > Duration::from_secs(60)
            || email.trim().is_empty()
        {
            return None;
        }
        let matched = self.email_digest == token_fingerprint(&email.trim().to_ascii_lowercase());
        if matched {
            self.login_confirmed = true;
        }
        (self.last_login.replace(matched) != Some(matched)).then_some(matched)
    }

    fn login_status_label(&self) -> &'static str {
        if self.login_confirmed {
            "confirmed"
        } else if self.last_login == Some(false) {
            "mismatch"
        } else {
            "pending"
        }
    }

    fn check(&mut self, observed: Result<Option<&str>, ()>) -> Option<&'static str> {
        let state = match observed {
            Err(()) => "unreadable",
            Ok(None) => "absent",
            Ok(Some(value)) if token_fingerprint(value) == self.digest => "match",
            Ok(Some(_)) => "changed",
        };
        (self.last.replace(state) != Some(state)).then_some(state)
    }
}

pub(crate) fn observe(result: &Result<Option<AntigravityCredentialObservation>, String>) {
    let Ok(mut pending) = PENDING.try_lock() else {
        return;
    };
    let Some(watch) = pending.as_mut() else {
        return;
    };
    let elapsed = watch.started.elapsed();
    if elapsed > Duration::from_secs(60) {
        *pending = None;
        return;
    }
    let observed = result
        .as_ref()
        .map(|v| v.as_ref().map(|item| item.refresh_token.as_str()))
        .map_err(|_| ());
    if let Some(state) = watch.check(observed) {
        // Explicit separation: silent store match only proves the written credential
        // is still in the OS store, NOT that the official client signed in.
        logger::log_info(&format!(
            "[AG Switch] run={} stage=post_launch source=silent_store credential={state} login_confirmed={} elapsed_ms={}",
            watch.id,
            watch.login_status_label(),
            elapsed.as_millis()
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_never_echo_untrusted_values() {
        assert_eq!(version("2.42.0.0"), "2.42.0.0");
        assert_eq!(version("2.42\nuser@example.org"), "unknown");
        assert_eq!(
            reason("ANTIGRAVITY_SWITCH_STATE_SAVE_FAILED: /Users/private/token"),
            "state_save"
        );
        assert_eq!(reason("Bearer secret"), "other");
    }

    #[test]
    fn diagnostics_reason_maps_proxy_and_rollback_codes_explicitly() {
        assert_eq!(reason("ANTIGRAVITY_PROXY_STALE"), "proxy_stale");
        assert_eq!(reason("PROXY_NODE_STALE"), "proxy_stale");
        assert_eq!(reason("UNIFIED_PROXY_STALE"), "proxy_stale");
        assert_eq!(reason("PROXY_NODE_UNREACHABLE"), "proxy_unreachable");
        assert_eq!(reason("PROXY_CONNECT_FAILED"), "proxy_unreachable");
        assert_eq!(reason("PROXY_LAUNCH_TIMEOUT"), "proxy_timeout");
        assert_eq!(reason("PROXY_PROBE_TIMEOUT"), "proxy_timeout");
        assert_eq!(reason("ANTIGRAVITY_PROXY_ENTRY_UNAVAILABLE"), "proxy_error");
        assert_eq!(reason("ANTIGRAVITY_PROXY_STORAGE"), "proxy_error");
        assert_eq!(reason("PROXY_ENGINE_START_FAILED"), "proxy_error");
        assert_eq!(reason("ANTIGRAVITY_SWITCH_ROLLED_BACK: spawn failed"), "switch_rolled_back");
    }

    #[test]
    fn passive_observation_only_reports_changes() {
        let mut watch = Pending {
            id: 1,
            started: Instant::now(),
            digest: token_fingerprint("fixture"),
            email_digest: token_fingerprint("user@example.org"),
            last_login: None,
            login_confirmed: false,
            last: None,
        };
        assert_eq!(watch.login_status_label(), "pending");
        assert_eq!(watch.login(2, "old@example.org"), None);
        assert_eq!(watch.login(1, "other@example.org"), Some(false));
        assert_eq!(watch.login_status_label(), "mismatch");
        assert_eq!(watch.login(1, "USER@example.org"), Some(true));
        assert_eq!(watch.login_status_label(), "confirmed");
        assert_eq!(watch.login(1, "user@example.org"), None);
        assert_eq!(watch.check(Ok(Some("fixture"))), Some("match"));
        assert_eq!(watch.check(Ok(Some("fixture"))), None);
        assert_eq!(watch.check(Ok(Some("rotated"))), Some("changed"));
        assert_eq!(watch.check(Ok(None)), Some("absent"));
        assert_eq!(watch.check(Err(())), Some("unreadable"));
    }

    #[tokio::test]
    async fn blocking_trace_is_scoped_and_preserves_results() {
        let result = run("ide", false, async {
            let id = SWITCH.get();
            assert_eq!(blocking(|| SWITCH.get()).await.unwrap(), id);
            Err::<(), _>("original failure".to_string())
        })
        .await;
        assert_eq!(result.unwrap_err(), "original failure");
        assert!(SWITCH.try_with(|_| ()).is_err());
    }
}
