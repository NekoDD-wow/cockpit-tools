//! Mirror Antigravity's own usage panel data into Cockpit's account quota.
//!
//! The official desktop panel calls `RetrieveUserQuotaSummary` on its local
//! language server. The response is only held in the renderer and is not
//! written to disk, but the language server writes a line for each call to
//! `language_server.log`. We use those persisted user-view events as the
//! primary trigger and a low-frequency randomized fallback as a safety net.

use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::Rng;
use serde::Deserialize;
use serde_json::Value;
use tauri::{AppHandle, Emitter};

use crate::models::quota::{QuotaData, QuotaSummaryGroup};

const QUOTA_PROCEDURE: &str = "RetrieveUserQuotaSummary";
const LOG_TICK: Duration = Duration::from_secs(2);
const MIN_FETCH_GAP: Duration = Duration::from_secs(10 * 60);
const CACHE_FRESH_SECONDS: i64 = 10 * 60;
const FALLBACK_MIN_SECONDS: u64 = 20 * 60;
const FALLBACK_MAX_SECONDS: u64 = 40 * 60;

static STARTED: AtomicBool = AtomicBool::new(false);

#[derive(Deserialize)]
struct HubDiscovery {
    #[serde(rename = "httpPort")]
    http_port: Option<u16>,
    #[serde(rename = "csrfToken")]
    csrf_token: Option<String>,
    #[serde(rename = "subclientType")]
    subclient_type: Option<String>,
}

fn language_server_log_path() -> Option<PathBuf> {
    crate::modules::antigravity_paths::legacy_default_user_data_dir()
        .ok()
        .map(|dir| dir.join("logs").join("language_server.log"))
}

fn hub_candidates() -> Vec<PathBuf> {
    let Some(daemon_dir) = dirs::home_dir().map(|home| {
        home.join(".gemini")
            .join("antigravity")
            .join("daemon")
    }) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(daemon_dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("hub_") && name.ends_with(".json"))
        })
        .collect();
    files.sort_by_key(|path| {
        Reverse(
            std::fs::metadata(path)
                .and_then(|meta| meta.modified())
                .unwrap_or(UNIX_EPOCH),
        )
    });
    files
}

async fn fetch_quota_groups(client: &reqwest::Client) -> Result<Vec<QuotaSummaryGroup>, String> {
    let mut last_error = "未找到 Antigravity language server hub 文件".to_string();
    for path in hub_candidates().into_iter().take(3) {
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) => {
                last_error = format!("读取 hub 文件失败: {error}");
                continue;
            }
        };
        let hub: HubDiscovery = match serde_json::from_str(&raw) {
            Ok(hub) => hub,
            Err(error) => {
                last_error = format!("解析 hub 文件失败: {error}");
                continue;
            }
        };
        if hub
            .subclient_type
            .as_deref()
            .is_some_and(|kind| !kind.eq_ignore_ascii_case("hub"))
        {
            continue;
        }
        let Some(port) = hub.http_port.filter(|port| *port != 0) else {
            continue;
        };
        let Some(csrf_token) = hub.csrf_token.filter(|token| !token.trim().is_empty()) else {
            continue;
        };
        let url = format!(
            "http://127.0.0.1:{port}/exa.language_server_pb.LanguageServerService/{QUOTA_PROCEDURE}"
        );
        let response = match client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("connect-protocol-version", "1")
            .header("x-codeium-csrf-token", csrf_token.trim())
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
        return Ok(groups);
    }
    Err(last_error)
}

fn current_official_account_id() -> Result<Option<String>, String> {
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
    let Some(email) = email else {
        return Ok(None);
    };
    let accounts = crate::modules::list_accounts()?;
    Ok(accounts
        .into_iter()
        .find(|account| account.email.trim().eq_ignore_ascii_case(&email))
        .map(|account| account.id))
}

fn apply_groups_to_current_account(groups: Vec<QuotaSummaryGroup>) -> Result<String, String> {
    let Some(account_id) = current_official_account_id()? else {
        return Err("未找到与当前官方账号匹配的 Cockpit 账号".to_string());
    };
    let account = crate::modules::load_account(&account_id)?;
    let now = chrono::Utc::now().timestamp();
    let mut quota = account.quota.clone().unwrap_or_else(QuotaData::new);
    quota.quota_summary_groups = Some(groups);
    quota.quota_summary_stale = false;
    quota.quota_summary_updated_at = Some(now);
    quota.last_updated = now;
    crate::modules::update_account_quota(&account, quota)?;
    Ok(account_id)
}

fn cached_summary_is_fresh() -> bool {
    let Ok(Some(account_id)) = current_official_account_id() else {
        return false;
    };
    let Ok(account) = crate::modules::load_account(&account_id) else {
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

fn read_quota_log_count(path: &Path) -> Option<usize> {
    let text = std::fs::read_to_string(path).ok()?;
    Some(text.matches(QUOTA_PROCEDURE).count())
}

fn log_signature(path: &Path) -> Option<(Option<SystemTime>, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

async fn fetch_and_store(
    app: &AppHandle,
    client: &reqwest::Client,
    trigger: &'static str,
) -> Result<String, String> {
    let groups = fetch_quota_groups(client).await?;
    let account_id = tokio::task::spawn_blocking(move || apply_groups_to_current_account(groups))
        .await
        .map_err(|error| error.to_string())??;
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
    Ok(account_id)
}

/// Start the official-summary watcher once. In pure-switch mode the host's
/// own quota requests are disabled, so this uses the running official
/// language server instead of touching Google endpoints directly.
pub fn ensure_started(app: AppHandle) {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(3))
            .no_proxy()
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                crate::modules::logger::log_warn(&format!(
                    "[AG Official Quota] 初始化本地 RPC 客户端失败: {error}"
                ));
                return;
            }
        };
        let log_path = language_server_log_path();
        let mut log_signature_seen: Option<(Option<SystemTime>, u64)> = None;
        let mut log_baseline: Option<usize> = None;
        let mut last_fetch: Option<Instant> = None;
        let mut next_fallback = Instant::now() + random_fallback_interval();

        loop {
            tokio::time::sleep(LOG_TICK).await;
            let enabled = crate::modules::config::antigravity_offline_switch_mode();
            let mut trigger: Option<&'static str> = None;

            if let Some(path) = log_path.as_ref() {
                if let Some(signature) = log_signature(path) {
                    if log_signature_seen != Some(signature) {
                        log_signature_seen = Some(signature);
                        if let Some(count) = read_quota_log_count(path) {
                            match log_baseline {
                                None => log_baseline = Some(count),
                                Some(previous) if count < previous => {
                                    log_baseline = Some(count);
                                }
                                Some(previous) if count > previous => {
                                    log_baseline = Some(count);
                                    if enabled {
                                        trigger = Some("user-view-log");
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }

            if enabled && Instant::now() >= next_fallback {
                trigger = trigger.or(Some("fallback"));
            }

            let Some(current_trigger) = trigger else {
                continue;
            };
            let memory_cache_fresh =
                last_fetch.is_some_and(|at| at.elapsed() < MIN_FETCH_GAP);
            let disk_cache_fresh = if memory_cache_fresh {
                true
            } else {
                tokio::task::spawn_blocking(cached_summary_is_fresh)
                    .await
                    .unwrap_or(false)
            };
            if memory_cache_fresh || disk_cache_fresh {
                crate::modules::logger::log_info(&format!(
                    "[AG Official Quota] 命中缓存，跳过本次刷新 (trigger={current_trigger}, cooldown=10min)"
                ));
                if current_trigger == "fallback" {
                    next_fallback = Instant::now() + random_fallback_interval();
                }
                continue;
            }
            last_fetch = Some(Instant::now());
            if let Err(error) = fetch_and_store(&app, &client, current_trigger).await {
                crate::modules::logger::log_warn(&format!(
                    "[AG Official Quota] 获取官方额度摘要失败 (trigger={current_trigger}): {error}"
                ));
            }

            // The RPC itself also writes RetrieveUserQuotaSummary to
            // language_server.log. Read the new count before the next poll so
            // our own call cannot re-trigger the watcher.
            tokio::time::sleep(Duration::from_millis(400)).await;
            if let Some(path) = log_path.as_ref() {
                if let Some(signature) = log_signature(path) {
                    log_signature_seen = Some(signature);
                    if let Some(count) = read_quota_log_count(path) {
                        log_baseline = Some(count);
                    }
                }
            }
            next_fallback = Instant::now() + random_fallback_interval();
        }
    });
}
