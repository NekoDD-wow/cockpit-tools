//! Launch-time proxy validation: fail-closed staleness checks and bounded
//! live upstream reachability probes across Codex, Antigravity, and platform launchers.
//!
//! Never expose upstream URLs, hostnames, IPs, or credentials in error codes or logs.
use crate::models::codex::CodexAccount;
use crate::modules::{
    codex_account_proxy, codex_proxy_catalog as catalog, codex_proxy_catalog_binding as binding,
    codex_proxy_engine::{self, DelayOutcome, EngineController},
    codex_proxy_runtime::DesktopTunnel,
    codex_unified_proxy, logger,
};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

const LAUNCH_PROBE_PRIMARY_URL: &str = "https://www.gstatic.com/generate_204";
const LAUNCH_PROBE_SECONDARY_URL: &str = "https://cp.cloudflare.com/generate_204";
const LAUNCH_PROBE_STAGGER: Duration = Duration::from_millis(1200);
const LAUNCH_PROBE_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(3500);
const LAUNCH_PROBE_TOTAL_TIMEOUT: Duration = Duration::from_millis(5000);
const RECENT_PASS_TTL: Duration = Duration::from_secs(8);
const MAX_CACHE_ENTRIES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    route_id: String,
    signature: String,
    tunnel_id: Option<uuid::Uuid>,
}

static RECENT_PASS_CACHE: LazyLock<Mutex<HashMap<CacheKey, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static SHARED_CONTROLLER_CLIENT: LazyLock<Option<reqwest::Client>> =
    LazyLock::new(|| codex_proxy_engine::build_delay_client().ok());

/// Invalidate cached launch-check passes for a route (e.g. after binding update).
#[allow(dead_code)]
pub(crate) fn invalidate_route_cache(route_id: &str) {
    if let Ok(mut cache) = RECENT_PASS_CACHE.lock() {
        cache.retain(|key, _| key.route_id != route_id);
    }
}

fn cache_has_fresh_pass(key: &CacheKey, now: Instant) -> bool {
    let Ok(mut cache) = RECENT_PASS_CACHE.lock() else {
        return false;
    };
    if let Some(&checked_at) = cache.get(key) {
        if now.saturating_duration_since(checked_at) < RECENT_PASS_TTL {
            return true;
        }
        cache.remove(key);
    }
    false
}

fn cache_record_pass(key: CacheKey, now: Instant) {
    let Ok(mut cache) = RECENT_PASS_CACHE.lock() else {
        return;
    };
    if cache.len() >= MAX_CACHE_ENTRIES {
        cache.retain(|_, checked_at| now.saturating_duration_since(*checked_at) < RECENT_PASS_TTL);
    }
    cache.insert(key, now);
}

fn cache_evict_route(route_id: &str) {
    if let Ok(mut cache) = RECENT_PASS_CACHE.lock() {
        cache.retain(|key, _| key.route_id != route_id);
    }
}

/// Fail closed when the active Cockpit-wide unified proxy has been marked stale
/// or its catalog node/source no longer exists.
pub(crate) async fn validate_unified_proxy_fresh() -> Result<(), String> {
    let state = codex_unified_proxy::ensure_loaded().await?;
    if !state.active() {
        return Ok(());
    }
    if state.stale_error.is_some() {
        return Err("UNIFIED_PROXY_STALE".into());
    }
    if let Some(reference) = state.reference.as_ref() {
        if !catalog::reference_exists(&reference.source_id, &reference.item_id).await? {
            return Err("UNIFIED_PROXY_STALE".into());
        }
    }
    Ok(())
}

/// Validate that a Codex OAuth account's effective catalog/unified proxy binding
/// still references an existing source/node before launching the client.
pub(crate) async fn validate_codex_account_binding_fresh(
    account: &CodexAccount,
) -> Result<(), String> {
    if !codex_account_proxy::eligible(account)
        || account.egress_proxy_disabled
        || account.egress_proxy_client_defaults
    {
        return Ok(());
    }
    if let Some(own) = account
        .egress_proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if own.starts_with(binding::PREFIX) {
            let decoded = binding::decode(own)?;
            if !catalog::reference_exists(&decoded.source_id, &decoded.item_id).await? {
                return Err("PROXY_NODE_STALE".into());
            }
        }
        return Ok(());
    }
    validate_unified_proxy_fresh().await
}

/// Verify that a resolved launch proxy target (Mihomo tunnel or direct proxy URL)
/// can actually reach upstream endpoints before launching a desktop/CLI client.
///
/// Uses a short 8s pass-only cache keyed by `(route_id, signature, tunnel_id)` so
/// back-to-back preflight + resolve within the same launch transaction only probes once,
/// while failures are never cached and every retry re-tests live.
pub(crate) async fn verify_launch_target_reachable(
    route_id: &str,
    signature: &str,
    proxy_url: &str,
    tunnel: Option<&Arc<DesktopTunnel>>,
) -> Result<(), String> {
    #[cfg(test)]
    {
        let _ = (route_id, signature, proxy_url, tunnel);
        return Ok(());
    }

    #[cfg(not(test))]
    {
        verify_launch_target_reachable_with_endpoints(
            route_id,
            signature,
            proxy_url,
            tunnel,
            [LAUNCH_PROBE_PRIMARY_URL, LAUNCH_PROBE_SECONDARY_URL],
            LAUNCH_PROBE_STAGGER,
            LAUNCH_PROBE_ATTEMPT_TIMEOUT,
            LAUNCH_PROBE_TOTAL_TIMEOUT,
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn verify_launch_target_reachable_with_endpoints(
    route_id: &str,
    signature: &str,
    proxy_url: &str,
    tunnel: Option<&Arc<DesktopTunnel>>,
    endpoints: [&str; 2],
    stagger: Duration,
    attempt_timeout: Duration,
    total_timeout: Duration,
) -> Result<(), String> {
    if let Some(tunnel) = tunnel {
        if !tunnel.is_running() {
            cache_evict_route(route_id);
            return Err(tunnel.failure("PROXY_ENGINE_STOPPED".into()));
        }
    }

    let key = CacheKey {
        route_id: route_id.to_owned(),
        signature: signature.to_owned(),
        tunnel_id: tunnel.map(|item| item.diagnostic_id()),
    };
    let now = Instant::now();
    if cache_has_fresh_pass(&key, now) {
        return Ok(());
    }

    let started = Instant::now();
    let probe_result = tokio::time::timeout(total_timeout, async {
        match tunnel {
            Some(tunnel) => {
                let controller = tunnel.controller();
                if !controller.entry.is_empty() {
                    probe_controller_endpoints(&controller, endpoints, stagger, attempt_timeout)
                        .await
                } else {
                    probe_proxy_http_endpoints(
                        tunnel.proxy_url(),
                        endpoints,
                        stagger,
                        attempt_timeout,
                    )
                    .await
                }
            }
            None => probe_proxy_http_endpoints(proxy_url, endpoints, stagger, attempt_timeout).await,
        }
    })
    .await;

    let final_result = match probe_result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(code)) => {
            if let Some(tunnel) = tunnel {
                if !tunnel.is_running() {
                    Err(tunnel.failure("PROXY_ENGINE_STOPPED".into()))
                } else {
                    // Drain brief stderr classification if the engine reported a specific transport fault.
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    Err(normalize_launch_probe_error(tunnel.failure(code)))
                }
            } else {
                Err(normalize_launch_probe_error(code))
            }
        }
        Err(_) => {
            if let Some(tunnel) = tunnel {
                if !tunnel.is_running() {
                    Err(tunnel.failure("PROXY_ENGINE_STOPPED".into()))
                } else {
                    Err(normalize_launch_probe_error(
                        tunnel.failure("PROXY_PROBE_TIMEOUT".into()),
                    ))
                }
            } else {
                Err("PROXY_PROBE_TIMEOUT".into())
            }
        }
    };

    match final_result {
        Ok(()) => {
            cache_record_pass(key, Instant::now());
            logger::log_info(&format!(
                "[ProxyLaunchCheck] reachable: route={}, elapsed_ms={}",
                route_id,
                started.elapsed().as_millis()
            ));
            Ok(())
        }
        Err(code) => {
            cache_evict_route(route_id);
            logger::log_warn(&format!(
                "[ProxyLaunchCheck] blocked launch on invalid/unreachable proxy: route={}, code={}, elapsed_ms={}",
                route_id,
                code,
                started.elapsed().as_millis()
            ));
            Err(code)
        }
    }
}

fn normalize_launch_probe_error(code: String) -> String {
    match code.as_str() {
        "PROXY_NOT_FOUND" => "PROXY_NODE_STALE".into(),
        "PROXY_PROBE_FAILED" | "PROXY_PROBE_RESPONSE" => "PROXY_NODE_UNREACHABLE".into(),
        _ => code,
    }
}

fn error_priority(code: &str) -> u8 {
    match code {
        "PROXY_NODE_STALE"
        | "PROXY_NOT_FOUND"
        | "PROXY_FAKE_IP_BLOCKED"
        | "PROXY_ENGINE_STOPPED"
        | "PROXY_UNSUPPORTED_PROTOCOL"
        | "PROXY_INVALID_URL"
        | "PROXY_ECH_DNS"
        | "PROXY_INTERFACE_FAILED" => 4,
        "PROXY_TLS_FAILED"
        | "PROXY_HANDSHAKE_FAILED"
        | "PROXY_CONNECTION_REFUSED"
        | "PROXY_DNS_FAILED"
        | "PROXY_CONNECT_TIMEOUT"
        | "PROXY_CONNECT_FAILED" => 3,
        "PROXY_PROBE_TIMEOUT" => 2,
        _ => 1,
    }
}

fn pick_best_error(first: String, second: String) -> String {
    if error_priority(&second) > error_priority(&first) {
        second
    } else {
        first
    }
}

fn should_short_circuit_error(code: &str) -> bool {
    matches!(
        code,
        "PROXY_NODE_STALE"
            | "PROXY_NOT_FOUND"
            | "PROXY_INVALID_URL"
            | "PROXY_UNSUPPORTED_PROTOCOL"
            | "PROXY_ENGINE_STOPPED"
    )
}

async fn race_staggered_pair<'a, F, Fut>(
    endpoints: [&'a str; 2],
    stagger: Duration,
    probe: F,
) -> Result<(), String>
where
    F: Fn(&'a str) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let primary = probe(endpoints[0]);
    tokio::pin!(primary);

    let first_error = tokio::select! {
        res = &mut primary => match res {
            Ok(()) => return Ok(()),
            Err(code) if should_short_circuit_error(&code) => return Err(code),
            Err(code) => Some(code),
        },
        _ = tokio::time::sleep(stagger) => None,
    };

    if let Some(first_error) = first_error {
        return match probe(endpoints[1]).await {
            Ok(()) => Ok(()),
            Err(second_error) => Err(pick_best_error(first_error, second_error)),
        };
    }

    let secondary = probe(endpoints[1]);
    tokio::pin!(secondary);
    let mut primary_done = false;
    let mut secondary_done = false;
    let mut primary_err: Option<String> = None;
    let mut secondary_err: Option<String> = None;

    while !primary_done || !secondary_done {
        tokio::select! {
            res = &mut primary, if !primary_done => {
                primary_done = true;
                match res {
                    Ok(()) => return Ok(()),
                    Err(code) if should_short_circuit_error(&code) => return Err(code),
                    Err(code) => primary_err = Some(code),
                }
            }
            res = &mut secondary, if !secondary_done => {
                secondary_done = true;
                match res {
                    Ok(()) => return Ok(()),
                    Err(code) if should_short_circuit_error(&code) => return Err(code),
                    Err(code) => secondary_err = Some(code),
                }
            }
        }
    }

    Err(match (primary_err, secondary_err) {
        (Some(a), Some(b)) => pick_best_error(a, b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => "PROXY_NODE_UNREACHABLE".into(),
    })
}

async fn probe_controller_endpoints(
    controller: &EngineController,
    endpoints: [&str; 2],
    stagger: Duration,
    attempt_timeout: Duration,
) -> Result<(), String> {
    let owned_client;
    let client = match SHARED_CONTROLLER_CLIENT.as_ref() {
        Some(client) => client,
        None => {
            owned_client = codex_proxy_engine::build_delay_client()?;
            &owned_client
        }
    };
    race_staggered_pair(endpoints, stagger, |url| async move {
        match codex_proxy_engine::query_delay_pooled(
            client,
            &controller.endpoint,
            &controller.secret,
            None,
            &controller.entry,
            url,
            attempt_timeout,
        )
        .await
        {
            DelayOutcome::Ok(_) => Ok(()),
            DelayOutcome::Timeout => Err("PROXY_PROBE_TIMEOUT".into()),
            DelayOutcome::Failed(code) => Err(normalize_launch_probe_error(code)),
        }
    })
    .await
}

async fn probe_proxy_http_endpoints(
    proxy_url: &str,
    endpoints: [&str; 2],
    stagger: Duration,
    attempt_timeout: Duration,
) -> Result<(), String> {
    let proxy = reqwest::Proxy::all(proxy_url).map_err(|_| "PROXY_INVALID_URL")?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .proxy(proxy)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(attempt_timeout.min(Duration::from_secs(3)))
        .timeout(attempt_timeout)
        .build()
        .map_err(|_| "PROXY_NODE_UNREACHABLE")?;

    race_staggered_pair(endpoints, stagger, |url| {
        let client = client.clone();
        async move {
            let response = client
                .get(url)
                .send()
                .await
                .map_err(|error| classify_reqwest_error(&error))?;
            let status = response.status();
            if status.is_success() || status.is_redirection() {
                Ok(())
            } else if status == reqwest::StatusCode::GATEWAY_TIMEOUT
                || status == reqwest::StatusCode::REQUEST_TIMEOUT
            {
                Err("PROXY_PROBE_TIMEOUT".into())
            } else if status == reqwest::StatusCode::PROXY_AUTHENTICATION_REQUIRED {
                Err("PROXY_CONNECT_FAILED".into())
            } else {
                Err("PROXY_NODE_UNREACHABLE".into())
            }
        }
    })
    .await
}

fn classify_reqwest_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return if error.is_connect() {
            "PROXY_CONNECT_TIMEOUT"
        } else {
            "PROXY_PROBE_TIMEOUT"
        }
        .into();
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    for _ in 0..8 {
        let Some(current) = source else { break };
        let text = current.to_string();
        if let Some(code) = super::codex_proxy_engine_errors::code(
            super::codex_proxy_engine_errors::classify(&text.as_bytes()[..text.len().min(4096)]),
        ) {
            return code.into();
        }
        let lower = text.to_ascii_lowercase();
        if lower.contains("connection refused") || lower.contains("actively refused") {
            return "PROXY_CONNECTION_REFUSED".into();
        }
        if lower.contains("timed out") || lower.contains("timeout") {
            return if error.is_connect() {
                "PROXY_CONNECT_TIMEOUT"
            } else {
                "PROXY_PROBE_TIMEOUT"
            }
            .into();
        }
        source = current.source();
    }
    "PROXY_NODE_UNREACHABLE".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::codex::CodexTokens;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn spawn_http_responder(
        status_line: &'static str,
        body: &'static str,
        delay: Duration,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let response = format!(
                        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    #[tokio::test]
    async fn staggered_probe_succeeds_immediately_when_primary_is_healthy() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let result = race_staggered_pair(
            ["primary", "secondary"],
            Duration::from_millis(400),
            move |endpoint| {
                let calls = calls_ref.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    if endpoint == "primary" {
                        Ok(())
                    } else {
                        Err("PROXY_PROBE_TIMEOUT".into())
                    }
                }
            },
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn staggered_probe_falls_back_to_secondary_when_primary_fails() {
        let result = race_staggered_pair(
            ["primary", "secondary"],
            Duration::from_millis(500),
            |endpoint| async move {
                if endpoint == "primary" {
                    Err("PROXY_PROBE_TIMEOUT".into())
                } else {
                    Ok(())
                }
            },
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn staggered_probe_short_circuits_on_missing_node_stale_error() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let err = race_staggered_pair(
            ["primary", "secondary"],
            Duration::from_millis(500),
            move |_| {
                let calls = calls_ref.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err("PROXY_NODE_STALE".into())
                }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err, "PROXY_NODE_STALE");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn controller_probe_detects_healthy_missing_dead_and_timeout_nodes() {
        let (ok_ep, ok_task) =
            spawn_http_responder("HTTP/1.1 200 OK", r#"{"delay":42}"#, Duration::ZERO).await;
        let ok_ctrl = EngineController {
            entry: "node-ok".into(),
            proxy_url: String::new(),
            endpoint: ok_ep,
            secret: "test-secret".into(),
            tunnel_id: uuid::Uuid::new_v4(),
        };
        assert!(probe_controller_endpoints(
            &ok_ctrl,
            ["http://example.invalid/a", "http://example.invalid/b"],
            Duration::from_millis(100),
            Duration::from_millis(800),
        )
        .await
        .is_ok());
        ok_task.abort();

        let (missing_ep, missing_task) = spawn_http_responder(
            "HTTP/1.1 404 Not Found",
            r#"{"message":"not found"}"#,
            Duration::ZERO,
        )
        .await;
        let missing_ctrl = EngineController {
            entry: "deleted-node".into(),
            proxy_url: String::new(),
            endpoint: missing_ep,
            secret: "test-secret".into(),
            tunnel_id: uuid::Uuid::new_v4(),
        };
        assert_eq!(
            probe_controller_endpoints(
                &missing_ctrl,
                ["http://example.invalid/a", "http://example.invalid/b"],
                Duration::from_millis(100),
                Duration::from_millis(800),
            )
            .await
            .unwrap_err(),
            "PROXY_NODE_STALE"
        );
        missing_task.abort();

        let (dead_ep, dead_task) = spawn_http_responder(
            "HTTP/1.1 503 Service Unavailable",
            r#"{"message":"dial tcp: lookup dead.invalid: no such host"}"#,
            Duration::ZERO,
        )
        .await;
        let dead_ctrl = EngineController {
            entry: "dead-node".into(),
            proxy_url: String::new(),
            endpoint: dead_ep,
            secret: "test-secret".into(),
            tunnel_id: uuid::Uuid::new_v4(),
        };
        assert_eq!(
            probe_controller_endpoints(
                &dead_ctrl,
                ["http://example.invalid/a", "http://example.invalid/b"],
                Duration::from_millis(50),
                Duration::from_millis(800),
            )
            .await
            .unwrap_err(),
            "PROXY_DNS_FAILED"
        );
        dead_task.abort();

        let (slow_ep, slow_task) = spawn_http_responder(
            "HTTP/1.1 504 Gateway Timeout",
            r#"{"message":"context deadline exceeded"}"#,
            Duration::ZERO,
        )
        .await;
        let slow_ctrl = EngineController {
            entry: "timeout-node".into(),
            proxy_url: String::new(),
            endpoint: slow_ep,
            secret: "test-secret".into(),
            tunnel_id: uuid::Uuid::new_v4(),
        };
        assert_eq!(
            probe_controller_endpoints(
                &slow_ctrl,
                ["http://example.invalid/a", "http://example.invalid/b"],
                Duration::from_millis(50),
                Duration::from_millis(800),
            )
            .await
            .unwrap_err(),
            "PROXY_PROBE_TIMEOUT"
        );
        slow_task.abort();
    }

    #[tokio::test]
    async fn http_proxy_probe_detects_refused_bad_gateway_and_healthy_proxy() {
        // 1. Dead closed loopback port -> refused / unreachable
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);
        let dead_err = probe_proxy_http_endpoints(
            &format!("http://127.0.0.1:{closed_port}"),
            ["http://example.invalid/a", "http://example.invalid/b"],
            Duration::from_millis(50),
            Duration::from_secs(3),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                dead_err.as_str(),
                "PROXY_CONNECTION_REFUSED"
                    | "PROXY_NODE_UNREACHABLE"
                    | "PROXY_CONNECT_FAILED"
                    | "PROXY_CONNECT_TIMEOUT"
                    | "PROXY_PROBE_TIMEOUT"
            ),
            "unexpected dead proxy error: {dead_err}"
        );

        // 2. Proxy returning 502 Bad Gateway -> unreachable
        let (bad_proxy, bad_task) =
            spawn_http_responder("HTTP/1.1 502 Bad Gateway", "", Duration::ZERO).await;
        let bad_err = probe_proxy_http_endpoints(
            &bad_proxy,
            ["http://example.invalid/a", "http://example.invalid/b"],
            Duration::from_millis(50),
            Duration::from_millis(800),
        )
        .await
        .unwrap_err();
        assert_eq!(bad_err, "PROXY_NODE_UNREACHABLE");
        bad_task.abort();

        // 3. Healthy HTTP proxy returning 204 No Content -> pass
        let (ok_proxy, ok_task) =
            spawn_http_responder("HTTP/1.1 204 No Content", "", Duration::ZERO).await;
        assert!(probe_proxy_http_endpoints(
            &ok_proxy,
            ["http://example.invalid/a", "http://example.invalid/b"],
            Duration::from_millis(100),
            Duration::from_millis(800),
        )
        .await
        .is_ok());
        ok_task.abort();
    }

    #[tokio::test]
    async fn recent_pass_cache_skips_repeat_probe_and_busts_on_signature_change() {
        let (ok_proxy, ok_task) =
            spawn_http_responder("HTTP/1.1 204 No Content", "", Duration::ZERO).await;
        let route = format!("test-cache-route-{}", uuid::Uuid::new_v4());
        verify_launch_target_reachable_with_endpoints(
            &route,
            "sig-v1",
            &ok_proxy,
            None,
            ["http://example.invalid/a", "http://example.invalid/b"],
            Duration::from_millis(50),
            Duration::from_millis(800),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        ok_task.abort();

        // Same route + signature within TTL uses cached pass without hitting the stopped server.
        assert!(verify_launch_target_reachable_with_endpoints(
            &route,
            "sig-v1",
            &ok_proxy,
            None,
            ["http://example.invalid/a", "http://example.invalid/b"],
            Duration::from_millis(50),
            Duration::from_millis(400),
            Duration::from_secs(1),
        )
        .await
        .is_ok());

        // Different signature forces a fresh probe and catches the now-stopped server.
        let (bad_proxy, bad_task) =
            spawn_http_responder("HTTP/1.1 502 Bad Gateway", "", Duration::ZERO).await;
        assert_eq!(
            verify_launch_target_reachable_with_endpoints(
                &route,
                "sig-v2",
                &bad_proxy,
                None,
                ["http://example.invalid/a", "http://example.invalid/b"],
                Duration::from_millis(50),
                Duration::from_millis(400),
                Duration::from_secs(1),
            )
            .await
            .unwrap_err(),
            "PROXY_NODE_UNREACHABLE"
        );
        bad_task.abort();
        invalidate_route_cache(&route);
    }

    #[tokio::test]
    async fn codex_oauth_catalog_binding_and_unified_proxy_stale_checks_fail_closed() {
        let _env = crate::modules::account::TEST_DATA_DIR_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let keys = ["COCKPIT_TOOLS_TEST_DATA_DIR", "COCKPIT_TOOLS_DATA_DIR"];
        let previous = keys.map(std::env::var_os);
        for key in keys {
            std::env::set_var(key, root.path());
        }

        let catalog_parsed = crate::modules::codex_proxy_subscription_parser::parse(
            "http://fixture-user:PRIVATE_PASSWORD@node.invalid:8080#Fixture",
        )
        .unwrap();
        let snapshot = binding::encode(
            "missing-source",
            "Missing source",
            &catalog_parsed.nodes[0].id,
            &catalog_parsed,
            &std::collections::BTreeMap::new(),
        )
        .unwrap();

        let mut account = CodexAccount::new(
            "oauth-stale-test".into(),
            "oauth-stale@fixture.invalid".into(),
            CodexTokens {
                access_token: "at".into(),
                id_token: "it".into(),
                refresh_token: Some("rt".into()),
            },
        );
        account.egress_proxy_url = Some(snapshot.clone());
        assert_eq!(
            validate_codex_account_binding_fresh(&account)
                .await
                .unwrap_err(),
            "PROXY_NODE_STALE"
        );

        // Disabled (Direct) bypasses stale check.
        account.egress_proxy_disabled = true;
        assert!(validate_codex_account_binding_fresh(&account).await.is_ok());

        // Account inheriting a stale unified proxy fails closed with UNIFIED_PROXY_STALE.
        account.egress_proxy_disabled = false;
        account.egress_proxy_url = None;
        codex_unified_proxy::enable(
            codex_unified_proxy::Reference {
                source_id: "missing-unified-source".into(),
                source_name: "Missing".into(),
                item_id: catalog_parsed.nodes[0].id.clone(),
                group_id: None,
                name: "Fixture".into(),
                selections: std::collections::BTreeMap::new(),
            },
            snapshot,
        )
        .unwrap();
        assert_eq!(
            validate_codex_account_binding_fresh(&account)
                .await
                .unwrap_err(),
            "UNIFIED_PROXY_STALE"
        );

        let _ = codex_unified_proxy::disable();
        for (key, old) in keys.into_iter().zip(previous) {
            match old {
                Some(old) => std::env::set_var(key, old),
                None => std::env::remove_var(key),
            }
        }
    }

    #[test]
    fn launch_proxy_error_codes_are_preserved_and_recognized_as_local_proxy_errors() {
        for code in [
            "PROXY_NODE_STALE",
            "PROXY_NODE_UNREACHABLE",
            "PROXY_ACCOUNT_STALE",
            "UNIFIED_PROXY_STALE",
        ] {
            assert!(
                crate::modules::codex_quota::is_local_proxy_error(code),
                "{code} must be classified as a local proxy error"
            );
        }
        for code in [
            "PROXY_NODE_STALE",
            "PROXY_NODE_UNREACHABLE",
            "UNIFIED_PROXY_STALE",
            "PROXY_PROBE_TIMEOUT",
            "PROXY_DNS_FAILED",
            "PROXY_TLS_FAILED",
            "PROXY_HANDSHAKE_FAILED",
            "PROXY_CONNECTION_REFUSED",
            "PROXY_CONNECT_FAILED",
            "PROXY_FAKE_IP_BLOCKED",
            "PROXY_ENGINE_START_FAILED",
        ] {
            assert_eq!(
                crate::modules::codex_account::format_account_switch_error(
                    "nonexistent-account",
                    code.to_string(),
                ),
                code,
                "{code} must never be wrapped into an auth-required error"
            );
        }
    }
}
