//! Mirror Antigravity's own usage panel data into Cockpit's account quota.
//!
//! The official desktop panel calls `RetrieveUserQuotaSummary` on its local
//! language server. The response is only held in the renderer and is not
//! written to disk, but the language server writes a line for each call to
//! `language_server.log`. We use those persisted user-view events as the
//! primary trigger and a low-frequency randomized fallback as a safety net.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::Rng;
use serde::Deserialize;
use serde_json::Value;
use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};
use tauri::{AppHandle, Emitter};

use crate::models::quota::{QuotaData, QuotaSummaryGroup};

const QUOTA_PROCEDURE: &str = "RetrieveUserQuotaSummary";
const LOG_TICK: Duration = Duration::from_secs(2);
const MIN_FETCH_GAP: Duration = Duration::from_secs(10 * 60);
const FAILURE_BACKOFF: Duration = Duration::from_secs(45);
const CACHE_FRESH_SECONDS: i64 = 10 * 60;
const FALLBACK_MIN_SECONDS: u64 = 20 * 60;
const FALLBACK_MAX_SECONDS: u64 = 40 * 60;
const MAX_LOG_CHUNK_BYTES: usize = 256 * 1024;
const MAX_LOG_POLL_BYTES: usize = 1024 * 1024;
const HUB_PROCESS_TIME_DRIFT_TOLERANCE: Duration = Duration::from_secs(2);
const MAX_HUB_CANDIDATES: usize = 3;
const MAX_TRACKED_HUB_BINDINGS: usize = 32;

static STARTED: AtomicBool = AtomicBool::new(false);

pub const OFFLINE_FROZEN_ACCOUNT_ERROR_PREFIX: &str = "ANTIGRAVITY_OFFLINE_FROZEN_ACCOUNT";
pub const OFFLINE_NO_ACTIVE_ACCOUNT_ERROR_PREFIX: &str = "ANTIGRAVITY_OFFLINE_NO_ACTIVE_ACCOUNT";

#[derive(Debug, Clone)]
pub enum ManualRefreshOutcome {
    Refreshed(crate::models::Account),
    FrozenNonActiveAccount {
        requested_id: String,
        active_account_id: Option<String>,
    },
    NoMatchingActiveAccount,
}

#[derive(Debug, Default)]
struct OfficialQuotaSharedState {
    cooldown: RefreshCooldownTracker,
    hub_guard: HubFreshnessGuard,
    rejected_hub_by_account: HashMap<String, Option<HubInstanceKey>>,
}

fn shared_state() -> &'static Mutex<OfficialQuotaSharedState> {
    static STATE: OnceLock<Mutex<OfficialQuotaSharedState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(OfficialQuotaSharedState::default()))
}

fn shared_log_state() -> &'static Mutex<LogTailState> {
    static LOG_STATE: OnceLock<Mutex<LogTailState>> = OnceLock::new();
    LOG_STATE.get_or_init(|| Mutex::new(LogTailState::default()))
}

fn local_rpc_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    match CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(3))
            .no_proxy()
            .build()
            .map_err(|error| format!("初始化本地 RPC 客户端失败: {error}"))
    }) {
        Ok(client) => Ok(client),
        Err(error) => Err(error.clone()),
    }
}

#[derive(Deserialize)]
struct HubDiscovery {
    #[serde(rename = "httpPort")]
    http_port: Option<u16>,
    #[serde(rename = "csrfToken")]
    csrf_token: Option<String>,
    #[serde(rename = "subclientType")]
    subclient_type: Option<String>,
    pid: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OfficialAccountRef {
    account_id: String,
    email: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HubInstanceKey {
    path: PathBuf,
    pid: Option<u32>,
    started_at: Option<SystemTime>,
}

#[derive(Debug, Clone)]
struct HubCandidate {
    path: PathBuf,
    pid: Option<u32>,
    started_at: Option<SystemTime>,
    subclient_type: Option<String>,
    http_port: u16,
    csrf_token: String,
}

impl HubCandidate {
    fn instance_key(&self) -> HubInstanceKey {
        HubInstanceKey {
            path: self.path.clone(),
            pid: self.pid,
            started_at: self.started_at,
        }
    }

    fn is_modern_hub(&self) -> bool {
        self.subclient_type
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("hub"))
    }
}

#[derive(Debug, Clone, Default)]
struct LogTailState {
    initialized: bool,
    offset: u64,
    last_len: u64,
    last_modified: Option<SystemTime>,
    tail_overlap: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CooldownDecision {
    Allow,
    SkipSuccessCooldown,
    SkipFailureBackoff,
}

#[derive(Debug, Default)]
struct RefreshCooldownTracker {
    last_success_by_account: HashMap<String, Instant>,
    last_failure_by_account: HashMap<String, Instant>,
    last_global_failure: Option<Instant>,
}

impl RefreshCooldownTracker {
    fn decision_for(&self, account_id: Option<&str>, now: Instant) -> CooldownDecision {
        match account_id {
            Some(account_id) => {
                if self
                    .last_success_by_account
                    .get(account_id)
                    .is_some_and(|at| now.saturating_duration_since(*at) < MIN_FETCH_GAP)
                {
                    return CooldownDecision::SkipSuccessCooldown;
                }
                if self
                    .last_failure_by_account
                    .get(account_id)
                    .is_some_and(|at| now.saturating_duration_since(*at) < FAILURE_BACKOFF)
                {
                    return CooldownDecision::SkipFailureBackoff;
                }
                CooldownDecision::Allow
            }
            None => {
                if self
                    .last_global_failure
                    .is_some_and(|at| now.saturating_duration_since(at) < FAILURE_BACKOFF)
                {
                    CooldownDecision::SkipFailureBackoff
                } else {
                    CooldownDecision::Allow
                }
            }
        }
    }

    fn record_success(&mut self, account_id: &str, now: Instant) {
        self.last_success_by_account
            .insert(account_id.to_owned(), now);
        self.last_failure_by_account.remove(account_id);
        self.last_global_failure = None;
    }

    fn record_failure(&mut self, account_id: Option<&str>, now: Instant) {
        match account_id {
            Some(account_id) => {
                self.last_failure_by_account
                    .insert(account_id.to_owned(), now);
            }
            None => {
                self.last_global_failure = Some(now);
            }
        }
    }

    fn clear_failure_for(&mut self, account_id: &str) {
        self.last_failure_by_account.remove(account_id);
    }
}

#[derive(Debug, Clone)]
struct ActiveSwitchState {
    account_id: String,
    switched_at: Option<SystemTime>,
}

#[derive(Debug, Default)]
struct HubFreshnessGuard {
    last_observed_account_id: Option<String>,
    recent_switch: Option<ActiveSwitchState>,
    hub_bound_account: HashMap<HubInstanceKey, String>,
}

impl HubFreshnessGuard {
    fn observe_state(
        &mut self,
        current_account_id: Option<&str>,
        primary_hub: Option<&HubCandidate>,
        credential_updated_at: Option<SystemTime>,
        unified_scope_pending_restart: bool,
        now: SystemTime,
    ) {
        let Some(account_id) = current_account_id else {
            return;
        };
        let account_changed = self
            .last_observed_account_id
            .as_deref()
            .is_some_and(|previous| previous != account_id);

        if account_changed {
            self.recent_switch = Some(ActiveSwitchState {
                account_id: account_id.to_owned(),
                switched_at: credential_updated_at.or(Some(now)),
            });
            self.last_observed_account_id = Some(account_id.to_owned());
            return;
        }

        self.last_observed_account_id = Some(account_id.to_owned());

        let Some(hub) = primary_hub else {
            return;
        };
        if self
            .verify_hub_for_account(
                hub,
                account_id,
                credential_updated_at,
                unified_scope_pending_restart,
            )
            .is_ok()
        {
            self.bind_hub(hub, account_id);
        }
    }

    fn verify_hub_for_account(
        &self,
        hub: &HubCandidate,
        target_account_id: &str,
        credential_updated_at: Option<SystemTime>,
        unified_scope_pending_restart: bool,
    ) -> Result<(), String> {
        let key = hub.instance_key();
        if let Some(bound_account) = self.hub_bound_account.get(&key) {
            if bound_account != target_account_id {
                return Err(format!(
                    "本地 hub (pid={:?}) 仍绑定旧账号 {bound_account}，尚未为目标账号 {target_account_id} 重启",
                    hub.pid
                ));
            }
        }

        if let Some(switch) = self.recent_switch.as_ref() {
            if switch.account_id == target_account_id {
                let already_bound_to_target = self
                    .hub_bound_account
                    .get(&key)
                    .is_some_and(|bound| bound == target_account_id);
                if !already_bound_to_target {
                    if let (Some(hub_started), Some(switched_at)) =
                        (hub.started_at, switch.switched_at)
                    {
                        if hub_started < switched_at {
                            return Err(format!(
                                "本地 hub (pid={:?}) 启动时间早于账号切换时间，等待 Antigravity 重启后再同步 {target_account_id}",
                                hub.pid
                            ));
                        }
                    }
                }
            }
        }

        if unified_scope_pending_restart && hub.is_modern_hub() {
            if let (Some(hub_started), Some(cred_updated)) =
                (hub.started_at, credential_updated_at)
            {
                if hub_started < cred_updated {
                    return Err(format!(
                        "检测到统一凭据已切换但 Antigravity 尚未重启 (credential-user-scope 缺失且 hub 启动早于凭据写入)，跳过同步 {target_account_id}"
                    ));
                }
            }
        }

        Ok(())
    }

    fn record_hub_verified_for_account(&mut self, hub: &HubCandidate, account_id: &str) {
        self.bind_hub(hub, account_id);
        if self
            .recent_switch
            .as_ref()
            .is_some_and(|switch| switch.account_id == account_id)
        {
            self.recent_switch = None;
        }
    }

    fn bind_hub(&mut self, hub: &HubCandidate, account_id: &str) {
        if self.hub_bound_account.len() >= MAX_TRACKED_HUB_BINDINGS {
            self.hub_bound_account.clear();
        }
        self.hub_bound_account
            .insert(hub.instance_key(), account_id.to_owned());
    }
}

struct RuntimeObservation {
    account: Option<OfficialAccountRef>,
    credential_updated_at: Option<SystemTime>,
    unified_scope_pending_restart: bool,
    hubs: Vec<HubCandidate>,
}

struct ManualRefreshRuntime {
    credential_updated_at: Option<SystemTime>,
    unified_scope_pending_restart: bool,
    hubs: Vec<HubCandidate>,
}

struct PollStepResult {
    user_view_detected: bool,
    watch_stamp: String,
}

fn language_server_log_path() -> Option<PathBuf> {
    crate::modules::antigravity_paths::legacy_default_user_data_dir()
        .ok()
        .map(|dir| dir.join("logs").join("language_server.log"))
}

fn resolve_hub_started_at(
    file_time: Option<SystemTime>,
    pid_start_time: Option<SystemTime>,
) -> Option<SystemTime> {
    match (file_time, pid_start_time) {
        (Some(file_ts), Some(pid_ts)) => {
            if let Ok(delta) = file_ts.duration_since(pid_ts) {
                if delta <= HUB_PROCESS_TIME_DRIFT_TOLERANCE {
                    Some(file_ts)
                } else {
                    Some(pid_ts)
                }
            } else {
                Some(file_ts)
            }
        }
        (Some(file_ts), None) => Some(file_ts),
        (None, Some(pid_ts)) => Some(pid_ts),
        (None, None) => None,
    }
}

fn inspect_pid_start_time(system: &mut System, pid: u32) -> (bool, Option<SystemTime>) {
    if pid == 0 {
        return (false, None);
    }
    let handle = Pid::from_u32(pid);
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[handle]),
        true,
        ProcessRefreshKind::nothing(),
    );
    let Some(process) = system.process(handle) else {
        return (false, None);
    };
    if process.status() == ProcessStatus::Zombie {
        return (false, None);
    }
    let start_secs = process.start_time();
    let started_at = (start_secs > 0).then(|| UNIX_EPOCH + Duration::from_secs(start_secs));
    (true, started_at)
}

fn hub_files_in_dir(daemon_dir: &Path) -> Vec<(PathBuf, Option<SystemTime>)> {
    let Ok(entries) = std::fs::read_dir(daemon_dir) else {
        return Vec::new();
    };
    let mut files: Vec<(PathBuf, Option<SystemTime>)> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("hub_") && name.ends_with(".json"))
        })
        .map(|path| {
            let file_time = std::fs::metadata(&path)
                .ok()
                .and_then(|meta| meta.modified().ok().or_else(|| meta.created().ok()));
            (path, file_time)
        })
        .collect();
    files.sort_by_key(|(_, ts)| Reverse(ts.unwrap_or(UNIX_EPOCH)));
    files
}

fn load_hub_candidates() -> Vec<HubCandidate> {
    let Some(daemon_dir) = dirs::home_dir().map(|home| {
        home.join(".gemini")
            .join("antigravity")
            .join("daemon")
    }) else {
        return Vec::new();
    };
    let mut system = System::new();
    let mut live_candidates = Vec::new();
    let mut fallback_candidates = Vec::new();

    for (path, file_time) in hub_files_in_dir(&daemon_dir).into_iter().take(16) {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(hub) = serde_json::from_str::<HubDiscovery>(&raw) else {
            continue;
        };
        if hub
            .subclient_type
            .as_deref()
            .is_some_and(|kind| !kind.eq_ignore_ascii_case("hub"))
        {
            continue;
        }
        let Some(http_port) = hub.http_port.filter(|port| *port != 0) else {
            continue;
        };
        let Some(csrf_token) = hub
            .csrf_token
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
        else {
            continue;
        };
        let (pid_alive, pid_start_time) = match hub.pid {
            Some(pid) => {
                let (alive, started) = inspect_pid_start_time(&mut system, pid);
                (Some(alive), started)
            }
            None => (None, None),
        };
        let candidate = HubCandidate {
            path,
            pid: hub.pid,
            started_at: resolve_hub_started_at(file_time, pid_start_time),
            subclient_type: hub.subclient_type,
            http_port,
            csrf_token,
        };
        if pid_alive == Some(true) {
            live_candidates.push(candidate);
            if live_candidates.len() >= MAX_HUB_CANDIDATES {
                break;
            }
        } else if fallback_candidates.len() < MAX_HUB_CANDIDATES {
            fallback_candidates.push(candidate);
        }
    }

    if !live_candidates.is_empty() {
        live_candidates
    } else {
        fallback_candidates
    }
}

fn unified_scope_pending_restart() -> bool {
    let Some(home) = dirs::home_dir() else {
        return false;
    };
    let gemini_dir = home.join(".gemini");
    let unified_active = gemini_dir.join("antigravity-unified-session").is_file()
        || gemini_dir
            .join("jetski-standalone-oauth-token-unified-session")
            .is_file();
    if !unified_active {
        return false;
    }
    let data_dirs = crate::modules::antigravity_paths::all_antigravity_user_data_dirs();
    if data_dirs.is_empty() {
        return false;
    }
    !data_dirs
        .iter()
        .any(|dir| dir.join("credential-user-scope").is_file())
}

fn is_plausible_email(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((local, domain)) = trimmed.split_once('@') else {
        return false;
    };
    !local.is_empty() && !domain.is_empty() && !domain.contains('@')
}

fn mask_email(email: &str) -> String {
    let trimmed = email.trim();
    let Some((local, domain)) = trimmed.split_once('@') else {
        return "<unknown>".to_owned();
    };
    let prefix: String = local.chars().take(2).collect();
    format!("{prefix}***@{domain}")
}

fn extract_email_from_object(obj: &serde_json::Map<String, Value>) -> Option<String> {
    const EMAIL_KEYS: &[&str] = &[
        "email",
        "userEmail",
        "user_email",
        "accountEmail",
        "account_email",
    ];
    for key in EMAIL_KEYS {
        if let Some(value) = obj.get(*key).and_then(Value::as_str) {
            let trimmed = value.trim();
            if is_plausible_email(trimmed) {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn extract_response_email(value: &Value, payload: &Value) -> Option<String> {
    const NESTED_USER_KEYS: &[&str] = &[
        "user",
        "userStatus",
        "user_status",
        "account",
        "userInfo",
        "user_info",
    ];
    for container in [payload, value] {
        let Some(obj) = container.as_object() else {
            continue;
        };
        if let Some(email) = extract_email_from_object(obj) {
            return Some(email);
        }
        for nested_key in NESTED_USER_KEYS {
            if let Some(nested_obj) = obj.get(*nested_key).and_then(Value::as_object) {
                if let Some(email) = extract_email_from_object(nested_obj) {
                    return Some(email);
                }
            }
        }
    }
    None
}

fn verify_response_email(
    value: &Value,
    payload: &Value,
    expected_email: &str,
) -> Result<(), String> {
    let Some(actual_email) = extract_response_email(value, payload) else {
        return Ok(());
    };
    if actual_email.eq_ignore_ascii_case(expected_email.trim()) {
        return Ok(());
    }
    Err(format!(
        "本地额度 RPC 返回的账号邮箱 ({}) 与当前官方账号 ({}) 不一致，已拒绝写入以避免跨账号污染",
        mask_email(&actual_email),
        mask_email(expected_email),
    ))
}

async fn fetch_quota_groups_from_hubs(
    client: &reqwest::Client,
    hubs: &[HubCandidate],
    expected_email: &str,
) -> Result<(Vec<QuotaSummaryGroup>, HubCandidate), String> {
    let mut last_error = "未找到可用的 Antigravity language server hub 文件".to_string();
    for hub in hubs {
        let url = format!(
            "http://127.0.0.1:{}/exa.language_server_pb.LanguageServerService/{QUOTA_PROCEDURE}",
            hub.http_port
        );
        let response = match client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("connect-protocol-version", "1")
            .header("x-codeium-csrf-token", hub.csrf_token.as_str())
            .body("{}")
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                last_error = format!("调用本地额度 RPC 失败: {error}");
                continue;
            }
        };
        if !response.status().is_success() {
            last_error = format!("本地额度 RPC 返回 {}", response.status());
            continue;
        }
        let value: Value = match response.json().await {
            Ok(value) => value,
            Err(error) => {
                last_error = format!("解析本地额度 RPC 响应失败: {error}");
                continue;
            }
        };
        let payload = value.get("response").unwrap_or(&value);
        if let Err(mismatch_error) = verify_response_email(&value, payload, expected_email) {
            crate::modules::logger::log_warn(&format!(
                "[AG Official Quota] {mismatch_error}"
            ));
            last_error = mismatch_error;
            continue;
        }
        let Some(groups) =
            QuotaSummaryGroup::parse(payload).map(QuotaSummaryGroup::without_retired_argon)
        else {
            last_error = "本地额度 RPC 响应缺少有效的 groups".to_string();
            continue;
        };
        if groups.is_empty() {
            last_error = "本地额度 RPC 返回空的 groups".to_string();
            continue;
        }
        return Ok((groups, hub.clone()));
    }
    Err(last_error)
}

fn current_official_account() -> Result<Option<OfficialAccountRef>, String> {
    let Some(credential) =
        crate::modules::antigravity_credential::read_preferred_antigravity_credential()?
    else {
        return Ok(None);
    };
    let email = credential.verified_email().or_else(|| {
        credential
            .id_token_email
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    });
    let accounts = crate::modules::list_accounts()?;
    if let Some(email) = email {
        if let Some(account) = accounts
            .iter()
            .find(|account| account.email.trim().eq_ignore_ascii_case(&email))
        {
            return Ok(Some(OfficialAccountRef {
                account_id: account.id.clone(),
                email: account.email.clone(),
            }));
        }
    }
    let live_refresh = credential.refresh_token.trim();
    if live_refresh.is_empty() {
        return Ok(None);
    }
    Ok(accounts
        .into_iter()
        .find(|account| {
            account.token.refresh_token.trim() == live_refresh
                || account
                    .alternate_login
                    .as_ref()
                    .is_some_and(|alt| alt.refresh_token.trim() == live_refresh)
        })
        .map(|account| OfficialAccountRef {
            account_id: account.id,
            email: account.email,
        }))
}

fn observe_runtime_state() -> Result<RuntimeObservation, String> {
    let account = current_official_account()?;
    let credential_updated_at =
        crate::modules::antigravity_credential::current_antigravity_credential_updated_at();
    let scope_pending = unified_scope_pending_restart();
    let hubs = load_hub_candidates();
    Ok(RuntimeObservation {
        account,
        credential_updated_at,
        unified_scope_pending_restart: scope_pending,
        hubs,
    })
}

fn observe_manual_runtime() -> ManualRefreshRuntime {
    let credential_updated_at =
        crate::modules::antigravity_credential::current_antigravity_credential_updated_at();
    let scope_pending = unified_scope_pending_restart();
    let hubs = load_hub_candidates();
    ManualRefreshRuntime {
        credential_updated_at,
        unified_scope_pending_restart: scope_pending,
        hubs,
    }
}

fn build_updated_quota_from_groups(
    existing_quota: Option<&QuotaData>,
    groups: Vec<QuotaSummaryGroup>,
    now: i64,
) -> QuotaData {
    let mut quota = existing_quota.cloned().unwrap_or_else(QuotaData::new);
    // The UI checks window-level `models` entries before falling back to the
    // summary groups, and `platform_quota_history` / `quota_calibration` read
    // summary-window rows (`gemini-weekly`, `gemini-5h`, `3p-weekly`, ...) from
    // `quota.models`. Upsert every active summary window so freshly imported
    // offline accounts populate quota history & calibration while refreshing
    // existing rows in place across case/canonical-id aliases.
    for group in &groups {
        for window in &group.windows {
            if window.id.trim().is_empty()
                || crate::models::quota::QuotaSummaryWindow::is_retired_argon(&window.id)
            {
                continue;
            }
            let canonical = window.canonical_id();
            let mut matched = false;
            for model in &mut quota.models {
                let model_trimmed = model.name.trim();
                let model_canonical = crate::models::quota::QuotaSummaryWindow {
                    id: model_trimmed.to_owned(),
                    period: String::new(),
                    percentage: 0,
                    reset_time: String::new(),
                    summary_exhausted: None,
                }
                .canonical_id();
                if model_trimmed.eq_ignore_ascii_case(&window.id)
                    || model_trimmed.eq_ignore_ascii_case(&canonical)
                    || model_canonical.eq_ignore_ascii_case(&canonical)
                {
                    model.percentage = window.percentage;
                    model.reset_time = window.reset_time.clone();
                    model.summary_exhausted = window.summary_exhausted;
                    matched = true;
                }
            }
            if !matched {
                quota.models.push(crate::models::quota::ModelQuota {
                    name: window.id.clone(),
                    display_name: None,
                    percentage: window.percentage,
                    reset_time: window.reset_time.clone(),
                    summary_exhausted: window.summary_exhausted,
                });
            }
        }
    }
    let has_valid_groups = !groups.is_empty();
    quota.quota_summary_groups = Some(groups);
    quota.quota_summary_stale = false;
    quota.quota_summary_updated_at = Some(now);
    if has_valid_groups {
        quota.is_forbidden = false;
        quota.quota_data_stale = false;
        quota.quota_unsupported = None;
    }
    quota.last_updated = now;
    quota
}

fn apply_groups_to_account(
    expected_account: &OfficialAccountRef,
    groups: Vec<QuotaSummaryGroup>,
) -> Result<crate::models::Account, String> {
    let Some(current_account) = current_official_account()? else {
        return Err("未找到与当前官方账号匹配的 Cockpit 账号".to_string());
    };
    if current_account.account_id != expected_account.account_id
        || !current_account
            .email
            .trim()
            .eq_ignore_ascii_case(expected_account.email.trim())
    {
        return Err(format!(
            "同步期间当前官方账号已从 {} 切换为 {}，已放弃写入以避免跨账号污染",
            expected_account.account_id, current_account.account_id
        ));
    }
    let account = crate::modules::load_account(&current_account.account_id)?;
    let now = chrono::Utc::now().timestamp();
    let quota = build_updated_quota_from_groups(account.quota.as_ref(), groups, now);
    crate::modules::account::update_account_official_quota(&account, quota)
}

fn cached_summary_is_fresh_for(account_id: &str) -> bool {
    let Ok(account) = crate::modules::load_account(account_id) else {
        return false;
    };
    let Some(quota) = account.quota.as_ref() else {
        return false;
    };
    !quota.quota_summary_stale
        && quota
            .quota_summary_updated_at
            .is_some_and(|updated| {
                chrono::Utc::now().timestamp().saturating_sub(updated) < CACHE_FRESH_SECONDS
            })
}

fn random_fallback_interval() -> Duration {
    let seconds = rand::thread_rng().gen_range(FALLBACK_MIN_SECONDS..=FALLBACK_MAX_SECONDS);
    Duration::from_secs(seconds)
}

fn suffix_for_overlap(text: &str, max_bytes: usize) -> String {
    if max_bytes == 0 || text.is_empty() {
        return String::new();
    }
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

fn poll_log_for_quota_event_with_caps(
    path: &Path,
    state: &mut LogTailState,
    max_chunk_bytes: usize,
    max_poll_bytes: usize,
) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let file_len = meta.len();
    let modified = meta.modified().ok();

    if !state.initialized {
        state.initialized = true;
        state.offset = file_len;
        state.last_len = file_len;
        state.last_modified = modified;
        state.tail_overlap.clear();
        return false;
    }

    if file_len == state.offset && file_len == state.last_len && modified == state.last_modified {
        return false;
    }

    if file_len < state.offset {
        state.offset = 0;
        state.tail_overlap.clear();
    }

    state.last_len = file_len;
    state.last_modified = modified;

    if file_len <= state.offset {
        return false;
    }

    let Ok(mut file) = File::open(path) else {
        return false;
    };
    if file.seek(SeekFrom::Start(state.offset)).is_err() {
        return false;
    }

    let chunk_cap = max_chunk_bytes.max(1);
    let poll_cap = max_poll_bytes.max(chunk_cap);
    let overlap_len = QUOTA_PROCEDURE.len().saturating_sub(1);
    let mut remaining_poll = (file_len - state.offset).min(poll_cap as u64) as usize;
    let mut buf = vec![0u8; remaining_poll.min(chunk_cap)];
    let mut detected = false;

    while remaining_poll > 0 {
        let to_read = remaining_poll.min(buf.len());
        let Ok(bytes_read) = file.read(&mut buf[..to_read]) else {
            break;
        };
        if bytes_read == 0 {
            break;
        }
        state.offset = state.offset.saturating_add(bytes_read as u64);
        remaining_poll = remaining_poll.saturating_sub(bytes_read);

        let chunk = String::from_utf8_lossy(&buf[..bytes_read]);
        let mut combined = String::with_capacity(state.tail_overlap.len() + chunk.len());
        combined.push_str(&state.tail_overlap);
        combined.push_str(&chunk);
        if combined.contains(QUOTA_PROCEDURE) {
            detected = true;
        }
        state.tail_overlap = suffix_for_overlap(&combined, overlap_len);
    }

    detected
}

fn poll_log_for_quota_event(path: &Path, state: &mut LogTailState) -> bool {
    poll_log_for_quota_event_with_caps(path, state, MAX_LOG_CHUNK_BYTES, MAX_LOG_POLL_BYTES)
}

fn advance_log_offset_to_eof(path: &Path, state: &mut LogTailState) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    let file_len = meta.len();
    state.initialized = true;
    state.offset = file_len;
    state.last_len = file_len;
    state.last_modified = meta.modified().ok();
    state.tail_overlap.clear();
}

fn advance_shared_log_offset_to_eof(path: &Path) {
    let mut state = shared_log_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    advance_log_offset_to_eof(path, &mut state);
}

async fn refresh_manual_with_deps<
    ObserveAccount,
    ObserveAccountFut,
    ObserveRuntime,
    ObserveRuntimeFut,
    ApplyGroups,
    ApplyGroupsFut,
>(
    app: Option<&AppHandle>,
    target_account_id: Option<&str>,
    client: &reqwest::Client,
    state_lock: &Mutex<OfficialQuotaSharedState>,
    log_state_lock: &Mutex<LogTailState>,
    log_path: Option<&Path>,
    schedule_delayed_log_advance: bool,
    observe_account: ObserveAccount,
    observe_runtime: ObserveRuntime,
    apply_groups: ApplyGroups,
) -> Result<ManualRefreshOutcome, String>
where
    ObserveAccount: FnOnce() -> ObserveAccountFut,
    ObserveAccountFut: std::future::Future<Output = Result<Option<OfficialAccountRef>, String>>,
    ObserveRuntime: FnOnce() -> ObserveRuntimeFut,
    ObserveRuntimeFut: std::future::Future<Output = Result<ManualRefreshRuntime, String>>,
    ApplyGroups: FnOnce(OfficialAccountRef, Vec<QuotaSummaryGroup>) -> ApplyGroupsFut,
    ApplyGroupsFut: std::future::Future<Output = Result<crate::models::Account, String>>,
{
    let Some(active_account) = observe_account().await? else {
        return Ok(ManualRefreshOutcome::NoMatchingActiveAccount);
    };
    if let Some(requested_id) = target_account_id {
        if requested_id != active_account.account_id {
            return Ok(ManualRefreshOutcome::FrozenNonActiveAccount {
                requested_id: requested_id.to_owned(),
                active_account_id: Some(active_account.account_id),
            });
        }
    }

    let runtime = observe_runtime().await?;
    let primary_hub_key = runtime.hubs.first().map(HubCandidate::instance_key);
    let valid_hubs_result: Result<Vec<HubCandidate>, String> = {
        let mut state = state_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.hub_guard.observe_state(
            Some(&active_account.account_id),
            runtime.hubs.first(),
            runtime.credential_updated_at,
            runtime.unified_scope_pending_restart,
            SystemTime::now(),
        );
        if let Some(previous_rejected) = state
            .rejected_hub_by_account
            .get(&active_account.account_id)
        {
            if primary_hub_key.is_some() && primary_hub_key != *previous_rejected {
                state.cooldown.clear_failure_for(&active_account.account_id);
                state
                    .rejected_hub_by_account
                    .remove(&active_account.account_id);
            }
        }

        let mut valid_hubs = Vec::new();
        let mut last_guard_rejection: Option<String> = None;
        for hub in runtime.hubs {
            match state.hub_guard.verify_hub_for_account(
                &hub,
                &active_account.account_id,
                runtime.credential_updated_at,
                runtime.unified_scope_pending_restart,
            ) {
                Ok(()) => valid_hubs.push(hub),
                Err(reason) => last_guard_rejection = Some(reason),
            }
        }

        if valid_hubs.is_empty() {
            let err_msg = if let Some(reason) = last_guard_rejection {
                crate::modules::logger::log_warn(&format!(
                    "[AG Official Quota] 手动刷新跳过过期的本地 hub，避免跨账号污染 (account_id={}): {reason}",
                    active_account.account_id
                ));
                state
                    .rejected_hub_by_account
                    .insert(active_account.account_id.clone(), primary_hub_key);
                reason
            } else {
                "未找到运行中的 Antigravity language server hub，请先启动官方客户端".to_string()
            };
            state
                .cooldown
                .record_failure(Some(&active_account.account_id), Instant::now());
            Err(err_msg)
        } else {
            Ok(valid_hubs)
        }
    };
    let valid_hubs = valid_hubs_result?;

    let (groups, matched_hub) = match fetch_quota_groups_from_hubs(
        client,
        &valid_hubs,
        &active_account.email,
    )
    .await
    {
        Ok(result) => result,
        Err(error) => {
            let mut state = state_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state
                .cooldown
                .record_failure(Some(&active_account.account_id), Instant::now());
            return Err(error);
        }
    };

    let expected_id = active_account.account_id.clone();
    let updated_account = match apply_groups(active_account, groups).await {
        Ok(account) => account,
        Err(error) => {
            let mut state = state_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state
                .cooldown
                .record_failure(Some(&expected_id), Instant::now());
            return Err(error);
        }
    };

    {
        let mut state = state_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .cooldown
            .record_success(&updated_account.id, Instant::now());
        state
            .hub_guard
            .record_hub_verified_for_account(&matched_hub, &updated_account.id);
        state.rejected_hub_by_account.remove(&updated_account.id);
    }

    if let Some(path) = log_path {
        let path_buf = path.to_path_buf();
        if schedule_delayed_log_advance {
            let immediate_path = path_buf.clone();
            let _ = tokio::task::spawn_blocking(move || {
                advance_shared_log_offset_to_eof(&immediate_path);
            })
            .await;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(400)).await;
                let _ = tokio::task::spawn_blocking(move || {
                    advance_shared_log_offset_to_eof(&path_buf);
                })
                .await;
            });
        } else {
            let mut log_state = log_state_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            advance_log_offset_to_eof(&path_buf, &mut log_state);
        }
    }

    if let Some(app_handle) = app {
        let _ = app_handle.emit(
            "accounts:changed",
            serde_json::json!({
                "platformId": "antigravity",
                "accountId": updated_account.id,
                "reason": "automatic-quota-refresh",
            }),
        );
    }
    crate::modules::logger::log_info(&format!(
        "[AG Official Quota] 手动刷新已更新官方额度摘要: account_id={}",
        updated_account.id
    ));
    Ok(ManualRefreshOutcome::Refreshed(updated_account))
}

/// Probe whether a freshly launched Antigravity language server hub (started
/// at or after `started_after`) reports an authenticated session matching
/// `expected_email` over strictly local `127.0.0.1` RPC (0 outbound internet calls).
pub(crate) async fn probe_local_ls_authenticated_for(
    expected_email: &str,
    started_after: SystemTime,
) -> bool {
    let hubs = match tokio::task::spawn_blocking(load_hub_candidates).await {
        Ok(hubs) => hubs,
        Err(_) => return false,
    };
    let fresh_hubs: Vec<HubCandidate> = hubs
        .into_iter()
        .filter(|hub| {
            hub.pid.is_some()
                && hub.started_at.is_some_and(|started| {
                    started
                        .checked_add(HUB_PROCESS_TIME_DRIFT_TOLERANCE)
                        .is_some_and(|adjusted| adjusted >= started_after)
                })
        })
        .collect();
    if fresh_hubs.is_empty() {
        return false;
    }
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .connect_timeout(Duration::from_secs(1))
        .no_proxy()
        .build()
    else {
        return false;
    };
    fetch_quota_groups_from_hubs(&client, &fresh_hubs, expected_email)
        .await
        .is_ok()
}

/// Manually refresh the currently active official Antigravity account through
/// the local language server RPC (`127.0.0.1`), bypassing the 10-minute
/// background cooldown while keeping all non-active accounts 100% frozen.
pub async fn refresh_manual(
    app: Option<&AppHandle>,
    target_account_id: Option<&str>,
) -> Result<ManualRefreshOutcome, String> {
    let client = local_rpc_client()?;
    let log_path = language_server_log_path();
    refresh_manual_with_deps(
        app,
        target_account_id,
        client,
        shared_state(),
        shared_log_state(),
        log_path.as_deref(),
        true,
        || async {
            tokio::task::spawn_blocking(current_official_account)
                .await
                .map_err(|error| error.to_string())?
        },
        || async {
            tokio::task::spawn_blocking(observe_manual_runtime)
                .await
                .map_err(|error| error.to_string())
        },
        |target_account, groups| async move {
            tokio::task::spawn_blocking(move || apply_groups_to_account(&target_account, groups))
                .await
                .map_err(|error| error.to_string())?
        },
    )
    .await
}

async fn fetch_and_store(
    app: &AppHandle,
    client: &reqwest::Client,
    target_account: OfficialAccountRef,
    valid_hubs: Vec<HubCandidate>,
    trigger: &'static str,
) -> Result<(String, HubCandidate), String> {
    let (groups, matched_hub) =
        fetch_quota_groups_from_hubs(client, &valid_hubs, &target_account.email).await?;
    let updated_account =
        tokio::task::spawn_blocking(move || apply_groups_to_account(&target_account, groups))
            .await
            .map_err(|error| error.to_string())??;
    let account_id = updated_account.id;
    let _ = app.emit(
        "accounts:changed",
        serde_json::json!({
            "platformId": "antigravity",
            "accountId": account_id,
            "reason": "automatic-quota-refresh",
        }),
    );
    crate::modules::logger::log_info(&format!(
        "[AG Official Quota] 已更新官方额度摘要: account_id={account_id}, trigger={trigger}"
    ));
    Ok((account_id, matched_hub))
}

/// Start the official-summary watcher once. In pure-switch mode the host's
/// own quota requests are disabled, so this uses the running official
/// language server instead of touching Google endpoints directly.
pub fn ensure_started(app: AppHandle) {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let client = match local_rpc_client() {
            Ok(client) => client,
            Err(error) => {
                crate::modules::logger::log_warn(&format!("[AG Official Quota] {error}"));
                return;
            }
        };
        let log_path = language_server_log_path();
        let mut last_watch_stamp: Option<String> = None;
        let mut next_fallback = Instant::now() + random_fallback_interval();

        loop {
            tokio::time::sleep(LOG_TICK).await;
            let enabled = crate::modules::config::antigravity_offline_switch_mode();

            let poll_path = log_path.clone();
            let poll_step = tokio::task::spawn_blocking(move || {
                let user_view_detected = {
                    let mut state = shared_log_state()
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    match poll_path.as_deref() {
                        Some(path) if enabled => poll_log_for_quota_event(path, &mut state),
                        Some(path) => {
                            advance_log_offset_to_eof(path, &mut state);
                            false
                        }
                        None => false,
                    }
                };
                let watch_stamp = if enabled {
                    crate::modules::antigravity_credential::read_antigravity_watch_stamp()
                } else {
                    String::new()
                };
                PollStepResult {
                    user_view_detected,
                    watch_stamp,
                }
            })
            .await;

            let Ok(poll_step) = poll_step else {
                continue;
            };

            if !enabled {
                continue;
            }

            let stamp_changed = last_watch_stamp.as_deref() != Some(poll_step.watch_stamp.as_str());
            if stamp_changed {
                last_watch_stamp = Some(poll_step.watch_stamp);
            }

            let mut trigger: Option<&'static str> = None;
            if poll_step.user_view_detected {
                trigger = Some("user-view-log");
            }
            if Instant::now() >= next_fallback {
                trigger = trigger.or(Some("fallback"));
            }

            let needs_observation = stamp_changed || trigger.is_some();
            if !needs_observation {
                continue;
            }

            let observation = match tokio::task::spawn_blocking(observe_runtime_state).await {
                Ok(Ok(obs)) => obs,
                Ok(Err(error)) => {
                    if let Some(current_trigger) = trigger {
                        crate::modules::logger::log_warn(&format!(
                            "[AG Official Quota] 读取当前官方账号失败 (trigger={current_trigger}): {error}"
                        ));
                        shared_state()
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .cooldown
                            .record_failure(None, Instant::now());
                        if current_trigger == "fallback" {
                            next_fallback = Instant::now() + random_fallback_interval();
                        }
                    }
                    continue;
                }
                Err(error) => {
                    if let Some(current_trigger) = trigger {
                        crate::modules::logger::log_warn(&format!(
                            "[AG Official Quota] 观察官方账号状态任务失败 (trigger={current_trigger}): {error}"
                        ));
                        shared_state()
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .cooldown
                            .record_failure(None, Instant::now());
                        if current_trigger == "fallback" {
                            next_fallback = Instant::now() + random_fallback_interval();
                        }
                    }
                    continue;
                }
            };

            {
                let mut state = shared_state()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.hub_guard.observe_state(
                    observation.account.as_ref().map(|acc| acc.account_id.as_str()),
                    observation.hubs.first(),
                    observation.credential_updated_at,
                    observation.unified_scope_pending_restart,
                    SystemTime::now(),
                );
            }

            let Some(current_trigger) = trigger else {
                continue;
            };

            let Some(target_account) = observation.account else {
                let now = Instant::now();
                let should_log = {
                    let mut state = shared_state()
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if state.cooldown.decision_for(None, now) == CooldownDecision::Allow {
                        state.cooldown.record_failure(None, now);
                        true
                    } else {
                        false
                    }
                };
                if should_log {
                    crate::modules::logger::log_warn(&format!(
                        "[AG Official Quota] 未找到与当前官方账号匹配的 Cockpit 账号，跳过本次刷新 (trigger={current_trigger})"
                    ));
                }
                if current_trigger == "fallback" {
                    next_fallback = Instant::now() + random_fallback_interval();
                }
                continue;
            };

            let primary_hub_key = observation.hubs.first().map(HubCandidate::instance_key);
            let cooldown_decision = {
                let mut state = shared_state()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(previous_rejected) =
                    state.rejected_hub_by_account.get(&target_account.account_id)
                {
                    if primary_hub_key.is_some() && primary_hub_key != *previous_rejected {
                        state.cooldown.clear_failure_for(&target_account.account_id);
                        state
                            .rejected_hub_by_account
                            .remove(&target_account.account_id);
                    }
                }
                state
                    .cooldown
                    .decision_for(Some(&target_account.account_id), Instant::now())
            };

            match cooldown_decision {
                CooldownDecision::SkipSuccessCooldown => {
                    crate::modules::logger::log_info(&format!(
                        "[AG Official Quota] 命中缓存，跳过本次刷新 (account_id={}, trigger={current_trigger}, cooldown=10min)",
                        target_account.account_id
                    ));
                    if current_trigger == "fallback" {
                        next_fallback = Instant::now() + random_fallback_interval();
                    }
                    continue;
                }
                CooldownDecision::SkipFailureBackoff => {
                    crate::modules::logger::log_info(&format!(
                        "[AG Official Quota] 处于失败退避窗口，跳过本次刷新 (account_id={}, trigger={current_trigger}, backoff={}s)",
                        target_account.account_id,
                        FAILURE_BACKOFF.as_secs()
                    ));
                    if current_trigger == "fallback" {
                        next_fallback = Instant::now() + random_fallback_interval();
                    }
                    continue;
                }
                CooldownDecision::Allow => {}
            }

            let disk_check_id = target_account.account_id.clone();
            let disk_cache_fresh =
                tokio::task::spawn_blocking(move || cached_summary_is_fresh_for(&disk_check_id))
                    .await
                    .unwrap_or(false);
            if disk_cache_fresh {
                crate::modules::logger::log_info(&format!(
                    "[AG Official Quota] 命中磁盘缓存，跳过本次刷新 (account_id={}, trigger={current_trigger}, cooldown=10min)",
                    target_account.account_id
                ));
                if current_trigger == "fallback" {
                    next_fallback = Instant::now() + random_fallback_interval();
                }
                continue;
            }

            let (valid_hubs, last_guard_rejection) = {
                let mut state = shared_state()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let mut valid_hubs = Vec::new();
                let mut last_guard_rejection: Option<String> = None;
                for hub in observation.hubs {
                    match state.hub_guard.verify_hub_for_account(
                        &hub,
                        &target_account.account_id,
                        observation.credential_updated_at,
                        observation.unified_scope_pending_restart,
                    ) {
                        Ok(()) => valid_hubs.push(hub),
                        Err(reason) => last_guard_rejection = Some(reason),
                    }
                }
                if valid_hubs.is_empty() {
                    if last_guard_rejection.is_some() {
                        state
                            .rejected_hub_by_account
                            .insert(target_account.account_id.clone(), primary_hub_key);
                    }
                    state
                        .cooldown
                        .record_failure(Some(&target_account.account_id), Instant::now());
                }
                (valid_hubs, last_guard_rejection)
            };

            if valid_hubs.is_empty() {
                if let Some(reason) = last_guard_rejection {
                    crate::modules::logger::log_warn(&format!(
                        "[AG Official Quota] 跳过过期的本地 hub 额度同步，避免跨账号污染 (account_id={}, trigger={current_trigger}): {reason}",
                        target_account.account_id
                    ));
                } else {
                    crate::modules::logger::log_warn(&format!(
                        "[AG Official Quota] 获取官方额度摘要失败 (account_id={}, trigger={current_trigger}): 未找到 Antigravity language server hub 文件",
                        target_account.account_id
                    ));
                }
                if current_trigger == "fallback" {
                    next_fallback = Instant::now() + random_fallback_interval();
                }
                continue;
            }

            let target_account_id = target_account.account_id.clone();
            match fetch_and_store(&app, client, target_account, valid_hubs, current_trigger).await
            {
                Ok((account_id, matched_hub)) => {
                    let mut state = shared_state()
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.cooldown.record_success(&account_id, Instant::now());
                    state
                        .hub_guard
                        .record_hub_verified_for_account(&matched_hub, &account_id);
                    state.rejected_hub_by_account.remove(&account_id);
                    next_fallback = Instant::now() + random_fallback_interval();
                }
                Err(error) => {
                    crate::modules::logger::log_warn(&format!(
                        "[AG Official Quota] 获取官方额度摘要失败 (account_id={target_account_id}, trigger={current_trigger}): {error}"
                    ));
                    shared_state()
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .cooldown
                        .record_failure(Some(&target_account_id), Instant::now());
                    if current_trigger == "fallback" {
                        next_fallback = Instant::now() + random_fallback_interval();
                    }
                }
            }

            // The RPC itself also writes RetrieveUserQuotaSummary to
            // language_server.log. Advance the byte offset to EOF inside
            // spawn_blocking so our own call cannot re-trigger the watcher.
            tokio::time::sleep(Duration::from_millis(400)).await;
            if let Some(path) = log_path.clone() {
                let _ = tokio::task::spawn_blocking(move || {
                    advance_shared_log_offset_to_eof(&path);
                })
                .await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    fn sample_hub(
        name: &str,
        pid: Option<u32>,
        started_at: Option<SystemTime>,
        subclient_type: Option<&str>,
    ) -> HubCandidate {
        HubCandidate {
            path: PathBuf::from(name),
            pid,
            started_at,
            subclient_type: subclient_type.map(str::to_owned),
            http_port: 55463,
            csrf_token: "test-csrf".to_owned(),
        }
    }

    #[test]
    fn log_tailer_baseline_sets_offset_without_triggering_on_existing_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("language_server.log");
        let existing = format!("old line 1\nold {QUOTA_PROCEDURE} line\n");
        fs::write(&path, &existing).unwrap();

        let mut state = LogTailState::default();
        assert!(!poll_log_for_quota_event(&path, &mut state));
        assert!(state.initialized);
        assert_eq!(state.offset, existing.len() as u64);
        assert_eq!(state.last_len, existing.len() as u64);
        assert!(!poll_log_for_quota_event(&path, &mut state));
    }

    #[test]
    fn log_tailer_detects_appended_quota_event_and_ignores_unrelated_appends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("language_server.log");
        fs::write(&path, "initial line\n").unwrap();

        let mut state = LogTailState::default();
        assert!(!poll_log_for_quota_event(&path, &mut state));

        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(file, "unrelated heartbeat message").unwrap();
        }
        assert!(!poll_log_for_quota_event(&path, &mut state));

        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(
                file,
                "INFO handled /exa.language_server_pb.LanguageServerService/{QUOTA_PROCEDURE}"
            )
            .unwrap();
        }
        assert!(poll_log_for_quota_event(&path, &mut state));
        assert!(!poll_log_for_quota_event(&path, &mut state));
    }

    #[test]
    fn log_tailer_handles_split_token_across_appends_and_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("language_server.log");
        fs::write(&path, "boot\n").unwrap();

        let mut state = LogTailState::default();
        assert!(!poll_log_for_quota_event_with_caps(&path, &mut state, 16, 64));

        let (first_half, second_half) = QUOTA_PROCEDURE.split_at(10);
        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            write!(file, "prefix {first_half}").unwrap();
        }
        assert!(!poll_log_for_quota_event_with_caps(&path, &mut state, 16, 64));

        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(file, "{second_half} suffix").unwrap();
        }
        assert!(poll_log_for_quota_event_with_caps(&path, &mut state, 16, 64));
    }

    #[test]
    fn log_tailer_resets_offset_on_truncation_or_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("language_server.log");
        fs::write(&path, "a".repeat(512)).unwrap();

        let mut state = LogTailState::default();
        assert!(!poll_log_for_quota_event(&path, &mut state));
        assert_eq!(state.offset, 512);

        let rotated = format!("rotated {QUOTA_PROCEDURE}\n");
        fs::write(&path, &rotated).unwrap();
        assert!(poll_log_for_quota_event(&path, &mut state));
        assert_eq!(state.offset, rotated.len() as u64);
        assert!(!poll_log_for_quota_event(&path, &mut state));
    }

    #[test]
    fn log_tailer_self_write_advance_skips_own_rpc_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("language_server.log");
        fs::write(&path, "start\n").unwrap();

        let mut state = LogTailState::default();
        assert!(!poll_log_for_quota_event(&path, &mut state));

        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(file, "self rpc {QUOTA_PROCEDURE}").unwrap();
        }
        advance_log_offset_to_eof(&path, &mut state);
        assert!(!poll_log_for_quota_event(&path, &mut state));
    }

    #[test]
    fn cooldown_isolates_accounts_so_switch_refreshes_immediately() {
        let mut tracker = RefreshCooldownTracker::default();
        let t0 = Instant::now();

        assert_eq!(tracker.decision_for(Some("acc-a"), t0), CooldownDecision::Allow);
        tracker.record_success("acc-a", t0);

        let t1 = t0 + Duration::from_secs(60);
        assert_eq!(
            tracker.decision_for(Some("acc-a"), t1),
            CooldownDecision::SkipSuccessCooldown
        );
        assert_eq!(
            tracker.decision_for(Some("acc-b"), t1),
            CooldownDecision::Allow
        );

        let t_after = t0 + MIN_FETCH_GAP;
        assert_eq!(
            tracker.decision_for(Some("acc-a"), t_after),
            CooldownDecision::Allow
        );
    }

    #[test]
    fn cooldown_failure_uses_short_backoff_without_locking_ten_min_window() {
        let mut tracker = RefreshCooldownTracker::default();
        let t0 = Instant::now();

        tracker.record_failure(Some("acc-a"), t0);
        assert_eq!(
            tracker.decision_for(Some("acc-a"), t0 + Duration::from_secs(10)),
            CooldownDecision::SkipFailureBackoff
        );
        assert_eq!(
            tracker.decision_for(Some("acc-b"), t0 + Duration::from_secs(10)),
            CooldownDecision::Allow
        );
        assert_eq!(
            tracker.decision_for(Some("acc-a"), t0 + FAILURE_BACKOFF),
            CooldownDecision::Allow
        );

        tracker.record_success("acc-a", t0 + FAILURE_BACKOFF);
        assert_eq!(
            tracker.decision_for(Some("acc-a"), t0 + FAILURE_BACKOFF + Duration::from_secs(5)),
            CooldownDecision::SkipSuccessCooldown
        );
    }

    #[test]
    fn response_email_verification_rejects_mismatch_and_allows_match_or_absent() {
        let no_email = serde_json::json!({ "response": { "groups": [] } });
        assert!(verify_response_email(&no_email, &no_email["response"], "user@example.com").is_ok());

        let matching = serde_json::json!({
            "response": {
                "userEmail": "USER@example.com",
                "groups": []
            }
        });
        assert!(
            verify_response_email(&matching, &matching["response"], "user@example.com").is_ok()
        );

        let mismatched_top = serde_json::json!({
            "response": {
                "accountEmail": "old@example.com",
                "groups": []
            }
        });
        assert!(
            verify_response_email(
                &mismatched_top,
                &mismatched_top["response"],
                "new@example.com"
            )
            .is_err()
        );

        let mismatched_nested = serde_json::json!({
            "userStatus": { "email": "old@example.com" },
            "response": { "groups": [] }
        });
        assert!(
            verify_response_email(
                &mismatched_nested,
                &mismatched_nested["response"],
                "new@example.com"
            )
            .is_err()
        );
    }

    #[test]
    fn hub_freshness_guard_rejects_stale_hub_after_account_switch_until_restart() {
        let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t_switch = t0 + Duration::from_secs(300);
        let t_restart = t_switch + Duration::from_secs(5);

        let old_hub = sample_hub("hub_1.json", Some(1001), Some(t0), Some("hub"));
        let new_hub = sample_hub("hub_2.json", Some(2002), Some(t_restart), Some("hub"));

        let mut guard = HubFreshnessGuard::default();
        guard.observe_state(Some("acc-a"), Some(&old_hub), Some(t0), false, t0);
        assert!(guard
            .verify_hub_for_account(&old_hub, "acc-a", Some(t0), false)
            .is_ok());

        // Account switched to acc-b while old_hub is still running.
        guard.observe_state(
            Some("acc-b"),
            Some(&old_hub),
            Some(t_switch),
            true,
            t_switch + Duration::from_secs(1),
        );
        assert!(guard
            .verify_hub_for_account(&old_hub, "acc-b", Some(t_switch), true)
            .is_err());

        // Once Antigravity restarts with a new hub after the switch, acc-b is allowed.
        assert!(guard
            .verify_hub_for_account(&new_hub, "acc-b", Some(t_switch), false)
            .is_ok());
        guard.record_hub_verified_for_account(&new_hub, "acc-b");
        assert!(guard
            .verify_hub_for_account(&new_hub, "acc-b", Some(t_switch), false)
            .is_ok());
    }

    #[test]
    fn hub_freshness_guard_allows_same_account_oauth_token_refresh_without_false_positive() {
        let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t_oauth_refresh = t0 + Duration::from_secs(3300);

        let hub = sample_hub("hub_1.json", Some(1001), Some(t0), Some("hub"));
        let mut guard = HubFreshnessGuard::default();

        guard.observe_state(Some("acc-a"), Some(&hub), Some(t0), false, t0);
        // Credential updated an hour later by OAuth refresh while account stayed acc-a
        // and credential-user-scope remained intact.
        guard.observe_state(
            Some("acc-a"),
            Some(&hub),
            Some(t_oauth_refresh),
            false,
            t_oauth_refresh,
        );
        assert!(guard
            .verify_hub_for_account(&hub, "acc-a", Some(t_oauth_refresh), false)
            .is_ok());
    }

    #[test]
    fn hub_freshness_guard_rejects_unrestarted_unified_switch_on_cold_start() {
        let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t_switch = t0 + Duration::from_secs(120);

        let stale_hub = sample_hub("hub_old.json", Some(1001), Some(t0), Some("hub"));
        let mut guard = HubFreshnessGuard::default();

        // Cockpit started after a unified switch cleared credential-user-scope,
        // while the old hub predating the credential write is still running.
        guard.observe_state(
            Some("acc-b"),
            Some(&stale_hub),
            Some(t_switch),
            true,
            t_switch + Duration::from_secs(2),
        );
        assert!(guard
            .verify_hub_for_account(&stale_hub, "acc-b", Some(t_switch), true)
            .is_err());

        // Legacy hubs without subclientType are not falsely blocked by scope absence.
        let legacy_hub = sample_hub("hub_legacy.json", Some(1002), Some(t0), None);
        assert!(guard
            .verify_hub_for_account(&legacy_hub, "acc-b", Some(t_switch), true)
            .is_ok());
    }

    #[test]
    fn resolve_hub_started_at_prefers_subsecond_file_time_when_close_to_pid_start() {
        let pid_ts = UNIX_EPOCH + Duration::from_secs(1_700_000_010);
        let file_ts_close = pid_ts + Duration::from_millis(600);
        assert_eq!(
            resolve_hub_started_at(Some(file_ts_close), Some(pid_ts)),
            Some(file_ts_close)
        );

        let file_ts_touched_later = pid_ts + Duration::from_secs(30);
        assert_eq!(
            resolve_hub_started_at(Some(file_ts_touched_later), Some(pid_ts)),
            Some(pid_ts)
        );
    }

    #[test]
    fn build_updated_quota_from_groups_clears_stale_and_forbidden_and_updates_models() {
        let mut prev = QuotaData::new();
        prev.is_forbidden = true;
        prev.quota_data_stale = true;
        prev.quota_summary_stale = true;
        prev.add_model("gemini-5h".into(), None, 10, "old-reset".into());

        let groups = vec![QuotaSummaryGroup {
            id: "gemini".into(),
            name: "Gemini".into(),
            models: vec!["gemini-2.5-pro".into()],
            windows: vec![crate::models::quota::QuotaSummaryWindow {
                id: "gemini-5h".into(),
                period: "5h".into(),
                percentage: 88,
                reset_time: "2099-01-01T00:00:00Z".into(),
                summary_exhausted: Some(false),
            }],
        }];

        let updated = build_updated_quota_from_groups(Some(&prev), groups, 1_700_000_555);
        assert!(!updated.is_forbidden);
        assert!(!updated.quota_data_stale);
        assert!(!updated.quota_summary_stale);
        assert_eq!(updated.quota_summary_updated_at, Some(1_700_000_555));
        assert_eq!(updated.last_updated, 1_700_000_555);
        assert_eq!(updated.models[0].percentage, 88);
        assert_eq!(updated.models[0].reset_time, "2099-01-01T00:00:00Z");
        assert_eq!(updated.quota_summary_groups.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn build_updated_quota_from_groups_upserts_calibration_metrics_and_preserves_blank_period_weekly_gate() {
        let now_ms = 1_796_299_200_000_i64; // 2026-12-03T12:00:00Z
        let past = "2026-12-03T11:59:00Z";
        let future = "2026-12-04T12:00:00Z";

        // Fresh offline account (no prior models) receives RPC payload where
        // weekly window has blank period (v1.6.5 weekly-gate regression case).
        let payload = serde_json::json!({
            "groups": [
                {
                    "displayName": "Gemini",
                    "description": "Models within this group: gemini-4-helium-high, gemini-4-hydrogen-high",
                    "buckets": [
                        {
                            "bucketId": "gemini-5h",
                            "window": "5h",
                            "remainingFraction": 0.0,
                            "resetTime": past
                        },
                        {
                            "bucketId": "gemini-weekly",
                            "window": "",
                            "remainingFraction": 0.0,
                            "resetTime": future
                        }
                    ]
                },
                {
                    "displayName": "Claude",
                    "buckets": [
                        {
                            "bucketId": "3p-weekly",
                            "window": " WEEKLY ",
                            "remainingFraction": 0.72,
                            "resetTime": future
                        }
                    ]
                }
            ]
        });
        let groups = QuotaSummaryGroup::without_retired_argon(
            QuotaSummaryGroup::parse(&payload).expect("valid RPC groups"),
        );

        let updated = build_updated_quota_from_groups(None, groups.clone(), 1_796_299_200);
        let metric_keys: Vec<String> =
            crate::modules::platform_quota_history::antigravity_metrics(&updated)
                .into_iter()
                .map(|m| m.key)
                .collect();
        assert!(metric_keys.contains(&"gemini-5h".to_string()));
        assert!(metric_keys.contains(&"gemini-weekly".to_string()));
        assert!(metric_keys.contains(&"3p-weekly".to_string()));

        // Blank weekly period normalized by QuotaSummaryGroup::parse must keep
        // the expired gemini-5h window gated at 0% until the weekly reset passes.
        let effective = updated.effective_at(now_ms);
        let gemini_5h = effective
            .models
            .iter()
            .find(|m| m.name == "gemini-5h")
            .unwrap();
        assert_eq!(gemini_5h.percentage, 0);

        // Case-insensitive & canonical alias refresh updates existing rows in place without duplicates.
        let mut legacy = QuotaData::new();
        legacy.add_model("gemini:WEEKLY".into(), None, 50, past.into());
        legacy.add_model("claude:weekly".into(), None, 10, past.into());
        let refreshed = build_updated_quota_from_groups(Some(&legacy), groups, 1_796_299_201);
        assert_eq!(
            refreshed
                .models
                .iter()
                .filter(|m| m.name.eq_ignore_ascii_case("gemini:weekly") || m.name == "gemini-weekly")
                .count(),
            1
        );
        let updated_claude = refreshed
            .models
            .iter()
            .find(|m| m.name == "claude:weekly")
            .unwrap();
        assert_eq!(updated_claude.percentage, 72);
        assert_eq!(updated_claude.reset_time, future);
    }

    #[tokio::test]
    async fn manual_refresh_bypasses_cooldown_clears_stale_errors_and_advances_log_offset() {
        use axum::{routing::post, Json, Router};
        use std::sync::{
            atomic::{AtomicUsize, Ordering as AtomicOrdering},
            Arc,
        };

        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("language_server.log");
        fs::write(&log_path, "boot line\n").unwrap();

        let log_state = Mutex::new(LogTailState::default());
        {
            let mut guard = log_state.lock().unwrap();
            assert!(!poll_log_for_quota_event(&log_path, &mut guard));
        }

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let rpc_log_path = log_path.clone();
        let router = Router::new().route(
            "/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary",
            post(move || {
                let hits_clone = hits_clone.clone();
                let rpc_log_path = rpc_log_path.clone();
                async move {
                    hits_clone.fetch_add(1, AtomicOrdering::SeqCst);
                    let mut file = OpenOptions::new().append(true).open(&rpc_log_path).unwrap();
                    writeln!(
                        file,
                        "INFO handled /exa.language_server_pb.LanguageServerService/{QUOTA_PROCEDURE}"
                    )
                    .unwrap();
                    Json(serde_json::json!({
                        "response": {
                            "userEmail": "active@example.test",
                            "groups": [{
                                "displayName": "Gemini",
                                "buckets": [{
                                    "bucketId": "gemini-5h",
                                    "window": "5h",
                                    "remainingFraction": 0.91,
                                    "resetTime": "2099-01-01T00:00:00Z"
                                }]
                            }]
                        }
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let shared = Mutex::new(OfficialQuotaSharedState::default());
        {
            let mut state = shared.lock().unwrap();
            // Active 10-minute cooldown must be bypassed by explicit manual refresh.
            state.cooldown.record_success("acc-active", Instant::now());
            assert_eq!(
                state.cooldown.decision_for(Some("acc-active"), Instant::now()),
                CooldownDecision::SkipSuccessCooldown
            );
        }

        let mut hub = sample_hub("hub_manual.json", Some(4242), Some(SystemTime::now()), Some("hub"));
        hub.http_port = port;

        let client = local_rpc_client().unwrap();
        let outcome = refresh_manual_with_deps(
            None,
            Some("acc-active"),
            client,
            &shared,
            &log_state,
            Some(&log_path),
            false,
            || async {
                Ok(Some(OfficialAccountRef {
                    account_id: "acc-active".into(),
                    email: "active@example.test".into(),
                }))
            },
            move || async move {
                Ok(ManualRefreshRuntime {
                    credential_updated_at: None,
                    unified_scope_pending_restart: false,
                    hubs: vec![hub],
                })
            },
            |expected, groups| async move {
                assert_eq!(expected.account_id, "acc-active");
                let mut account = crate::models::Account::new(
                    expected.account_id,
                    expected.email,
                    crate::models::TokenData::new("a".into(), "r".into(), 3600, None, None, None),
                );
                let mut stale_quota = QuotaData::new();
                stale_quota.is_forbidden = true;
                stale_quota.quota_data_stale = true;
                stale_quota.quota_summary_stale = true;
                account.quota = Some(stale_quota);
                account.quota_error = Some(crate::models::QuotaErrorInfo {
                    code: Some(403),
                    message: "old error".into(),
                    reason: Some("FORBIDDEN".into()),
                    validation_url: None,
                    timestamp: 1,
                });
                let next_quota =
                    build_updated_quota_from_groups(account.quota.as_ref(), groups, 1_700_000_999);
                account.update_quota(next_quota);
                account.quota_error = None;
                Ok(account)
            },
        )
        .await
        .unwrap();

        server.abort();

        assert_eq!(hits.load(AtomicOrdering::SeqCst), 1);
        match outcome {
            ManualRefreshOutcome::Refreshed(account) => {
                assert_eq!(account.id, "acc-active");
                assert!(account.quota_error.is_none());
                let quota = account.quota.as_ref().unwrap();
                assert!(!quota.is_forbidden);
                assert!(!quota.quota_data_stale);
                assert!(!quota.quota_summary_stale);
                assert_eq!(
                    quota.quota_summary_groups.as_ref().unwrap()[0].windows[0].percentage,
                    91
                );
            }
            other => panic!("expected Refreshed, got {other:?}"),
        }

        // Own RPC line was skipped cleanly so background watcher won't immediately re-trigger.
        let mut guard = log_state.lock().unwrap();
        assert!(!poll_log_for_quota_event(&log_path, &mut guard));
    }

    #[tokio::test]
    async fn manual_refresh_freezes_non_active_account_and_handles_missing_active_with_zero_network_calls() {
        let shared = Mutex::new(OfficialQuotaSharedState::default());
        let log_state = Mutex::new(LogTailState::default());
        let client = local_rpc_client().unwrap();

        let frozen = refresh_manual_with_deps(
            None,
            Some("acc-other"),
            client,
            &shared,
            &log_state,
            None,
            false,
            || async {
                Ok(Some(OfficialAccountRef {
                    account_id: "acc-active".into(),
                    email: "active@example.test".into(),
                }))
            },
            || async {
                panic!("runtime hub discovery must not run for frozen non-active accounts");
            },
            |_expected, _groups| async {
                panic!("apply_groups must not run for frozen non-active accounts");
            },
        )
        .await
        .unwrap();

        match frozen {
            ManualRefreshOutcome::FrozenNonActiveAccount {
                requested_id,
                active_account_id,
            } => {
                assert_eq!(requested_id, "acc-other");
                assert_eq!(active_account_id.as_deref(), Some("acc-active"));
            }
            other => panic!("expected FrozenNonActiveAccount, got {other:?}"),
        }

        let no_active = refresh_manual_with_deps(
            None,
            Some("acc-any"),
            client,
            &shared,
            &log_state,
            None,
            false,
            || async { Ok(None) },
            || async {
                panic!("runtime hub discovery must not run when no official account is active");
            },
            |_expected, _groups| async {
                panic!("apply_groups must not run when no official account is active");
            },
        )
        .await
        .unwrap();

        assert!(matches!(
            no_active,
            ManualRefreshOutcome::NoMatchingActiveAccount
        ));
    }

    #[tokio::test]
    async fn manual_refresh_enforces_hub_freshness_guard_and_response_email_verification() {
        use axum::{routing::post, Json, Router};
        use std::sync::{
            atomic::{AtomicUsize, Ordering as AtomicOrdering},
            Arc,
        };

        let client = local_rpc_client().unwrap();
        let log_state = Mutex::new(LogTailState::default());
        let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t_switch = t0 + Duration::from_secs(120);

        // 1) Stale hub previously bound to acc-old must be rejected before any RPC call.
        let shared = Mutex::new(OfficialQuotaSharedState::default());
        let old_hub = sample_hub("hub_stale.json", Some(1111), Some(t0), Some("hub"));
        {
            let mut state = shared.lock().unwrap();
            state
                .hub_guard
                .observe_state(Some("acc-old"), Some(&old_hub), Some(t0), false, t0);
        }
        let stale_err = refresh_manual_with_deps(
            None,
            Some("acc-new"),
            client,
            &shared,
            &log_state,
            None,
            false,
            || async {
                Ok(Some(OfficialAccountRef {
                    account_id: "acc-new".into(),
                    email: "new@example.test".into(),
                }))
            },
            move || async move {
                Ok(ManualRefreshRuntime {
                    credential_updated_at: Some(t_switch),
                    unified_scope_pending_restart: true,
                    hubs: vec![old_hub],
                })
            },
            |_expected, _groups| async {
                panic!("apply_groups must not run for a stale hub");
            },
        )
        .await
        .unwrap_err();
        assert!(stale_err.contains("仍绑定旧账号") || stale_err.contains("尚未重启"));

        // 2) Response with mismatched email must be rejected before apply_groups.
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let router = Router::new().route(
            "/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary",
            post(move || {
                let hits_clone = hits_clone.clone();
                async move {
                    hits_clone.fetch_add(1, AtomicOrdering::SeqCst);
                    Json(serde_json::json!({
                        "response": {
                            "userEmail": "wrong@example.test",
                            "groups": [{
                                "displayName": "Gemini",
                                "buckets": [{
                                    "bucketId": "gemini-5h",
                                    "window": "5h",
                                    "remainingFraction": 0.5
                                }]
                            }]
                        }
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let mut mismatch_hub = sample_hub("hub_mismatch.json", Some(2222), Some(t_switch), Some("hub"));
        mismatch_hub.http_port = port;
        let fresh_shared = Mutex::new(OfficialQuotaSharedState::default());

        let mismatch_err = refresh_manual_with_deps(
            None,
            Some("acc-new"),
            client,
            &fresh_shared,
            &log_state,
            None,
            false,
            || async {
                Ok(Some(OfficialAccountRef {
                    account_id: "acc-new".into(),
                    email: "new@example.test".into(),
                }))
            },
            move || async move {
                Ok(ManualRefreshRuntime {
                    credential_updated_at: Some(t0),
                    unified_scope_pending_restart: false,
                    hubs: vec![mismatch_hub],
                })
            },
            |_expected, _groups| async {
                panic!("apply_groups must not run when RPC response email mismatches");
            },
        )
        .await
        .unwrap_err();

        server.abort();
        assert_eq!(hits.load(AtomicOrdering::SeqCst), 1);
        assert!(mismatch_err.contains("跨账号污染"));
    }

    #[test]
    fn valid_official_groups_clear_stale_quota_unsupported_and_preserve_tier() {
        let mut existing = QuotaData::new();
        existing.subscription_tier = Some("g1-pro-tier".into());
        existing.tier_id = Some("g1-pro-tier".into());
        existing.quota_unsupported = Some(true);
        existing.is_forbidden = true;

        let groups = QuotaSummaryGroup::parse(&serde_json::json!({
            "groups": [{
                "displayName": "Gemini",
                "buckets": [{
                    "bucketId": "gemini-5h",
                    "window": "5h",
                    "remainingFraction": 0.8,
                    "resetTime": "2026-12-23T00:00:00Z"
                }]
            }]
        }))
        .unwrap();

        let updated = build_updated_quota_from_groups(Some(&existing), groups, 1_700_000_123);
        assert_eq!(updated.quota_unsupported, None);
        assert!(!updated.is_forbidden);
        assert!(!updated.quota_data_stale);
        assert_eq!(updated.subscription_tier.as_deref(), Some("g1-pro-tier"));
        assert_eq!(updated.tier_id.as_deref(), Some("g1-pro-tier"));
        assert_eq!(updated.models.len(), 1);
        assert_eq!(updated.models[0].name, "gemini-5h");
        assert_eq!(updated.models[0].percentage, 80);
    }
}
