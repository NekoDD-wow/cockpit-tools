//! Explicit, bounded, token-free egress checks. Never retry without the selected proxy.
use serde::Serialize;
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{watch, Semaphore};

static PROBES: Semaphore = Semaphore::const_new(4);
static LATENCY_PROBES: Semaphore = Semaphore::const_new(24);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencyResult {
    pub latency_ms: u64,
    pub checked_at: i64,
}

/// Explicit latency checks never use account tokens or modify active tunnels.
/// Catalog bindings reuse the warm pooled latency engine so single-node re-tests
/// finish in <1s without cold-spawning Mihomo.
#[allow(dead_code)]
pub async fn latency_resource(input: String, test_url: String) -> Result<LatencyResult, String> {
    let test_url = super::codex_proxy_engine::validate_delay_url(&test_url)?;
    let _permit = LATENCY_PROBES
        .try_acquire()
        .map_err(|_| "PROXY_PROBE_BUSY")?;
    if let Some(result) =
        super::codex_proxy_latency_pool::try_measure_binding_via_pool(&input, &test_url).await?
    {
        return Ok(result);
    }
    latency_resource_direct_inner(input, test_url).await
}

pub(crate) async fn latency_resource_direct(
    input: String,
    test_url: String,
) -> Result<LatencyResult, String> {
    let test_url = super::codex_proxy_engine::validate_delay_url(&test_url)?;
    let _permit = LATENCY_PROBES
        .try_acquire()
        .map_err(|_| "PROXY_PROBE_BUSY")?;
    latency_resource_direct_inner(input, test_url).await
}

async fn latency_resource_direct_inner(
    input: String,
    test_url: String,
) -> Result<LatencyResult, String> {
    tokio::time::timeout(Duration::from_secs(20), async {
        let tunnel = crate::modules::codex_proxy_engine::start_latency(&input).await?;
        let result = tunnel.controller().measure_delay(&test_url).await;
        if result.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let result = result.map_err(|error| tunnel.failure(error));
        // Cancellation drops this isolated tunnel; it never touches a bound runtime.
        let _ = tunnel.stop().await;
        result.map(|latency_ms| LatencyResult {
            latency_ms,
            checked_at: chrono::Utc::now().timestamp_millis(),
        })
    })
    .await
    .map_err(|_| "PROXY_PROBE_TIMEOUT")?
}
fn request_error(error: &reqwest::Error) -> String {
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
    "PROXY_PROBE_FAILED".into()
}
enum ProbeEntry {
    Pending {
        account_id: String,
        created_at: Instant,
    },
    Active {
        account_id: String,
        tx: watch::Sender<bool>,
    },
}
static CANCEL: LazyLock<Mutex<HashMap<String, ProbeEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyProbeResult {
    pub ip: String,
    pub latency_ms: u64,
    pub checked_at: i64,
    pub protocol: String,
}

struct ProbeCancel {
    request_id: String,
    tx: watch::Sender<bool>,
    rx: watch::Receiver<bool>,
}

impl ProbeCancel {
    fn register(account_id: &str, request_id: &str) -> Result<Self, String> {
        let (tx, rx) = watch::channel(false);
        let mut map = CANCEL.lock().map_err(|_| "PROXY_PROBE_FAILED")?;
        map.retain(|_, entry| !matches!(entry, ProbeEntry::Pending { created_at, .. } if created_at.elapsed() >= Duration::from_secs(30)));
        if let Some(previous) = map.remove(request_id) {
            match previous {
                ProbeEntry::Pending {
                    account_id: pending,
                    ..
                } if pending == account_id => return Err("PROXY_PROBE_CANCELLED".into()),
                ProbeEntry::Active { tx: previous, .. } => {
                    let _ = previous.send(true);
                }
                _ => {}
            }
        }
        map.insert(
            request_id.to_string(),
            ProbeEntry::Active {
                account_id: account_id.to_string(),
                tx: tx.clone(),
            },
        );
        Ok(Self {
            request_id: request_id.to_string(),
            tx,
            rx,
        })
    }
}

impl Drop for ProbeCancel {
    fn drop(&mut self) {
        if let Ok(mut map) = CANCEL.lock() {
            if map.get(&self.request_id).is_some_and(
                |entry| matches!(entry, ProbeEntry::Active { tx, .. } if tx.same_channel(&self.tx)),
            ) {
                map.remove(&self.request_id);
            }
        }
    }
}

/// Closing the dialog or pressing cancel must stop an in-flight check.
pub fn cancel(account_id: &str, request_id: &str) -> Result<(), String> {
    validate_request_id(request_id)?;
    let mut map = CANCEL.lock().map_err(|_| "PROXY_PROBE_FAILED")?;
    map.retain(|_, entry| !matches!(entry, ProbeEntry::Pending { created_at, .. } if created_at.elapsed() >= Duration::from_secs(30)));
    match map.get(request_id) {
        Some(ProbeEntry::Active {
            account_id: active,
            tx,
        }) if active == account_id => {
            let _ = tx.send(true);
        }
        Some(_) => return Err("PROXY_PROBE_FAILED".into()),
        None if map.len() < 128 => {
            map.insert(
                request_id.to_string(),
                ProbeEntry::Pending {
                    account_id: account_id.to_string(),
                    created_at: Instant::now(),
                },
            );
        }
        None => return Err("PROXY_PROBE_BUSY".into()),
    }
    Ok(())
}

fn validate_request_id(request_id: &str) -> Result<(), String> {
    if request_id.len() != 36
        || !request_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        return Err("PROXY_PROBE_FAILED".into());
    }
    Ok(())
}

async fn wait_cancel(mut rx: watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

pub async fn probe(
    account_id: String,
    request_id: String,
    input: Option<String>,
) -> Result<ProxyProbeResult, String> {
    validate_request_id(&request_id)?;
    let _permit = PROBES.try_acquire().map_err(|_| "PROXY_PROBE_BUSY")?;
    let cancel = ProbeCancel::register(&account_id, &request_id)?;
    tokio::select! {
        _ = wait_cancel(cancel.rx.clone()) => Err("PROXY_PROBE_CANCELLED".into()),
        result = tokio::time::timeout(Duration::from_secs(25), probe_inner(account_id, input)) =>
            result.map_err(|_| "PROXY_PROBE_TIMEOUT".to_string())?,
    }
}

async fn probe_inner(
    account_id: String,
    input: Option<String>,
) -> Result<ProxyProbeResult, String> {
    let account = crate::modules::codex_proxy_runtime::load(&account_id).await?;
    if !crate::modules::codex_account_proxy::eligible(&account) {
        return Err("PROXY_ACCOUNT_UNSUPPORTED".into());
    }
    // 探测必须使用"实际生效"的出口：统一代理开启时账号自身的绑定已经不生效。
    let input = match input {
        Some(input) => input,
        None => crate::modules::codex_account_proxy::configured_url(&account)?
            .map(|value| value.into_owned())
            .ok_or("PROXY_INVALID_URL")?,
    };
    probe_input(input).await
}

/// Resource checks use the same bounded, token-free request and global concurrency limit.
pub async fn probe_resource(input: String) -> Result<ProxyProbeResult, String> {
    let _permit = PROBES.try_acquire().map_err(|_| "PROXY_PROBE_BUSY")?;
    tokio::time::timeout(Duration::from_secs(25), probe_input(input))
        .await
        .map_err(|_| "PROXY_PROBE_TIMEOUT")?
}

async fn probe_input(input: String) -> Result<ProxyProbeResult, String> {
    let mut protocol = url::Url::parse(input.trim())
        .map_err(|_| "PROXY_INVALID_URL")?
        .scheme()
        .to_uppercase();
    if protocol == "COCKPIT-PROXY" {
        protocol = "RESOURCE".into();
    }
    let tunnel = if matches!(protocol.as_str(), "HTTP" | "HTTPS" | "SOCKS5" | "SOCKS5H") {
        None
    } else {
        Some(crate::modules::codex_proxy_engine::start(&input).await?)
    };
    let normalized = match tunnel.as_ref() {
        Some(tunnel) => tunnel.proxy_url().to_string(),
        None => crate::modules::codex_account_proxy::normalize_direct_proxy(&input)?,
    };
    let result = probe_proxy_url(&normalized, protocol).await;
    if result.is_err() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let result = result.map_err(|e| tunnel.as_ref().map_or(e.clone(), |t| t.failure(e)));
    if let Some(tunnel) = tunnel {
        let _ = tunnel.stop().await;
    }
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IpFormat {
    JsonIp,
    CloudflareTrace,
    PlainText,
}

#[derive(Clone, Copy, Debug)]
struct ProbeEndpoint<'a> {
    url: &'a str,
    format: IpFormat,
}

const PRIMARY_ENDPOINTS: [ProbeEndpoint<'static>; 2] = [
    ProbeEndpoint {
        url: "https://api.ipify.org?format=json",
        format: IpFormat::JsonIp,
    },
    ProbeEndpoint {
        url: "https://1.1.1.1/cdn-cgi/trace",
        format: IpFormat::CloudflareTrace,
    },
];

const FALLBACK_ENDPOINTS: [ProbeEndpoint<'static>; 2] = [
    ProbeEndpoint {
        url: "https://api64.ipify.org?format=json",
        format: IpFormat::JsonIp,
    },
    ProbeEndpoint {
        url: "https://icanhazip.com",
        format: IpFormat::PlainText,
    },
];

fn is_fatal_proxy_error(code: &str) -> bool {
    matches!(
        code,
        "PROXY_TLS_FAILED"
            | "PROXY_HANDSHAKE_FAILED"
            | "PROXY_INTERFACE_FAILED"
            | "PROXY_UNSUPPORTED_PROTOCOL"
            | "PROXY_CONNECTION_REFUSED"
            | "PROXY_ECH_DNS"
            | "PROXY_INVALID_URL"
    )
}

/// Optional public-IP check through the selected proxy; it never changes a binding.
/// Uses IPv4-first staggered multi-endpoint fallback so broken VPS IPv6 or a
/// rate-limited/slow ipify endpoint never falsely fails a healthy proxy node.
async fn probe_proxy_url(normalized: &str, protocol: String) -> Result<ProxyProbeResult, String> {
    let proxy = reqwest::Proxy::all(normalized).map_err(|_| "PROXY_INVALID_URL")?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .proxy(proxy)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| "PROXY_PROBE_FAILED")?;
    let (ip, latency_ms) = tokio::time::timeout(
        Duration::from_secs(18),
        probe_endpoints_with_fallback(
            &client,
            PRIMARY_ENDPOINTS,
            FALLBACK_ENDPOINTS,
            Duration::from_millis(1800),
            Duration::from_secs(8),
        ),
    )
    .await
    .map_err(|_| "PROXY_PROBE_TIMEOUT".to_string())??;
    Ok(ProxyProbeResult {
        ip,
        latency_ms,
        checked_at: chrono::Utc::now().timestamp_millis(),
        protocol,
    })
}

async fn probe_endpoints_with_fallback(
    client: &reqwest::Client,
    primary: [ProbeEndpoint<'_>; 2],
    fallback: [ProbeEndpoint<'_>; 2],
    stagger: Duration,
    per_attempt_timeout: Duration,
) -> Result<(String, u64), String> {
    match race_endpoint_pair(client, primary[0], primary[1], stagger, per_attempt_timeout).await {
        Ok(hit) => Ok(hit),
        Err(primary_err) => {
            if is_fatal_proxy_error(&primary_err) {
                return Err(primary_err);
            }
            match race_endpoint_pair(
                client,
                fallback[0],
                fallback[1],
                stagger,
                per_attempt_timeout,
            )
            .await
            {
                Ok(hit) => Ok(hit),
                Err(fallback_err) => {
                    if primary_err == "PROXY_PROBE_FAILED" && fallback_err != "PROXY_PROBE_FAILED" {
                        Err(fallback_err)
                    } else {
                        Err(primary_err)
                    }
                }
            }
        }
    }
}

async fn race_endpoint_pair(
    client: &reqwest::Client,
    first: ProbeEndpoint<'_>,
    second: ProbeEndpoint<'_>,
    stagger: Duration,
    per_attempt_timeout: Duration,
) -> Result<(String, u64), String> {
    let fut1 = query_endpoint(client, first, per_attempt_timeout);
    tokio::pin!(fut1);

    let first_outcome = tokio::select! {
        res = &mut fut1 => Some(res),
        _ = tokio::time::sleep(stagger) => None,
    };

    if let Some(res1) = first_outcome {
        match res1 {
            Ok(hit) => return Ok(hit),
            Err(err1) => {
                if is_fatal_proxy_error(&err1) {
                    return Err(err1);
                }
                return match query_endpoint(client, second, per_attempt_timeout).await {
                    Ok(hit) => Ok(hit),
                    Err(err2) => {
                        if err1 == "PROXY_PROBE_FAILED" && err2 != "PROXY_PROBE_FAILED" {
                            Err(err2)
                        } else {
                            Err(err1)
                        }
                    }
                };
            }
        }
    }

    let fut2 = query_endpoint(client, second, per_attempt_timeout);
    tokio::pin!(fut2);
    let mut err1: Option<String> = None;
    let mut err2: Option<String> = None;

    loop {
        tokio::select! {
            res = &mut fut1, if err1.is_none() => match res {
                Ok(hit) => return Ok(hit),
                Err(e) => {
                    err1 = Some(e);
                    if err2.is_some() {
                        break;
                    }
                }
            },
            res = &mut fut2, if err2.is_none() => match res {
                Ok(hit) => return Ok(hit),
                Err(e) => {
                    err2 = Some(e);
                    if err1.is_some() {
                        break;
                    }
                }
            },
        }
    }

    let first_err = err1.unwrap_or_else(|| "PROXY_PROBE_FAILED".into());
    let second_err = err2.unwrap_or_else(|| "PROXY_PROBE_FAILED".into());
    if first_err == "PROXY_PROBE_FAILED" && second_err != "PROXY_PROBE_FAILED" {
        Err(second_err)
    } else {
        Err(first_err)
    }
}

async fn query_endpoint(
    client: &reqwest::Client,
    endpoint: ProbeEndpoint<'_>,
    timeout: Duration,
) -> Result<(String, u64), String> {
    let started = Instant::now();
    let ip = tokio::time::timeout(timeout, query_ip(client, endpoint.url, endpoint.format))
        .await
        .map_err(|_| "PROXY_PROBE_TIMEOUT".to_string())??;
    Ok((ip, (started.elapsed().as_millis() as u64).max(1)))
}

async fn query_ip(
    client: &reqwest::Client,
    endpoint: &str,
    format: IpFormat,
) -> Result<String, String> {
    let mut response = client
        .get(endpoint)
        .send()
        .await
        .map_err(|e| request_error(&e))?;
    if !response.status().is_success() {
        return Err("PROXY_TARGET_FAILED".into());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "PROXY_PROBE_FAILED")? {
        if body.len() + chunk.len() > 8192 {
            return Err("PROXY_PROBE_RESPONSE".into());
        }
        body.extend_from_slice(&chunk);
    }
    parse_ip_for_format(&body, format)
}

fn parse_ip_for_format(body: &[u8], format: IpFormat) -> Result<String, String> {
    match format {
        IpFormat::JsonIp => parse_ip(body),
        IpFormat::CloudflareTrace => parse_cloudflare_trace_ip(body),
        IpFormat::PlainText => parse_plain_text_ip(body),
    }
}

fn parse_ip(body: &[u8]) -> Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| "PROXY_PROBE_RESPONSE")?;
    let ip = value
        .get("ip")
        .and_then(|ip| ip.as_str())
        .ok_or("PROXY_PROBE_RESPONSE")?;
    ip.trim()
        .parse::<IpAddr>()
        .map(|ip| ip.to_string())
        .map_err(|_| "PROXY_PROBE_RESPONSE".into())
}

fn parse_cloudflare_trace_ip(body: &[u8]) -> Result<String, String> {
    let text = std::str::from_utf8(body).map_err(|_| "PROXY_PROBE_RESPONSE")?;
    let raw = text
        .lines()
        .find_map(|line| line.strip_prefix("ip="))
        .ok_or("PROXY_PROBE_RESPONSE")?;
    raw.trim()
        .parse::<IpAddr>()
        .map(|ip| ip.to_string())
        .map_err(|_| "PROXY_PROBE_RESPONSE".into())
}

fn parse_plain_text_ip(body: &[u8]) -> Result<String, String> {
    let text = std::str::from_utf8(body).map_err(|_| "PROXY_PROBE_RESPONSE")?;
    text.trim()
        .parse::<IpAddr>()
        .map(|ip| ip.to_string())
        .map_err(|_| "PROXY_PROBE_RESPONSE".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, routing::get, Router};

    #[test]
    fn parses_json_cloudflare_trace_and_plain_text_ips() {
        assert_eq!(
            parse_ip_for_format(br#"{"ip":"203.0.113.42"}"#, IpFormat::JsonIp).unwrap(),
            "203.0.113.42"
        );
        assert_eq!(
            parse_ip_for_format(
                b"fl=123f45\nh=1.1.1.1\nip=198.51.100.7\nts=1700000000\n",
                IpFormat::CloudflareTrace,
            )
            .unwrap(),
            "198.51.100.7"
        );
        assert_eq!(
            parse_ip_for_format(b"2001:db8::42\n", IpFormat::PlainText).unwrap(),
            "2001:db8::42"
        );
        assert_eq!(
            parse_ip_for_format(b"<html>not an ip</html>", IpFormat::PlainText).unwrap_err(),
            "PROXY_PROBE_RESPONSE"
        );
        assert_eq!(
            parse_ip_for_format(b"h=1.1.1.1\nloc=US\n", IpFormat::CloudflareTrace).unwrap_err(),
            "PROXY_PROBE_RESPONSE"
        );
    }

    #[tokio::test]
    async fn staggered_probe_falls_back_when_primary_endpoint_hangs_or_fails() {
        let app = Router::new()
            .route(
                "/hang",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    (StatusCode::OK, r#"{"ip":"192.0.2.99"}"#)
                }),
            )
            .route(
                "/trace-ok",
                get(|| async { (StatusCode::OK, "h=1.1.1.1\nip=203.0.113.9\n") }),
            )
            .route(
                "/fail503",
                get(|| async { (StatusCode::SERVICE_UNAVAILABLE, "unavailable") }),
            )
            .route(
                "/plain-ok",
                get(|| async { (StatusCode::OK, "198.51.100.55\n") }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client");

        // Primary #1 hangs -> staggered primary #2 rescues cleanly in <500ms!
        let hang_url = format!("http://{addr}/hang");
        let trace_url = format!("http://{addr}/trace-ok");
        let fail_url = format!("http://{addr}/fail503");
        let plain_url = format!("http://{addr}/plain-ok");

        let started = Instant::now();
        let (ip, latency_ms) = probe_endpoints_with_fallback(
            &client,
            [
                ProbeEndpoint {
                    url: &hang_url,
                    format: IpFormat::JsonIp,
                },
                ProbeEndpoint {
                    url: &trace_url,
                    format: IpFormat::CloudflareTrace,
                },
            ],
            [
                ProbeEndpoint {
                    url: &fail_url,
                    format: IpFormat::JsonIp,
                },
                ProbeEndpoint {
                    url: &plain_url,
                    format: IpFormat::PlainText,
                },
            ],
            Duration::from_millis(80),
            Duration::from_secs(2),
        )
        .await
        .expect("staggered primary #2 should rescue hanging primary #1");
        assert_eq!(ip, "203.0.113.9");
        assert!(latency_ms < 1000);
        assert!(started.elapsed() < Duration::from_secs(1));

        // Both primaries fail 503 -> fallback plain-text endpoint succeeds!
        let (ip2, _) = probe_endpoints_with_fallback(
            &client,
            [
                ProbeEndpoint {
                    url: &fail_url,
                    format: IpFormat::JsonIp,
                },
                ProbeEndpoint {
                    url: &fail_url,
                    format: IpFormat::CloudflareTrace,
                },
            ],
            [
                ProbeEndpoint {
                    url: &fail_url,
                    format: IpFormat::JsonIp,
                },
                ProbeEndpoint {
                    url: &plain_url,
                    format: IpFormat::PlainText,
                },
            ],
            Duration::from_millis(50),
            Duration::from_secs(2),
        )
        .await
        .expect("fallback plain-text endpoint should succeed");
        assert_eq!(ip2, "198.51.100.55");
    }
}
