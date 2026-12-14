//! The engine's URLTest result is the latency, not the host's controller RTT.
use super::EngineController;
use std::{sync::LazyLock, time::Duration};

const DELAY_TIMEOUT: Duration = Duration::from_secs(8);
const RESPONSE_LIMIT: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DelayOutcome {
    Ok(u64),
    Timeout,
    Failed(String),
}

/// Build a keep-alive loopback HTTP client for Mihomo controller delay queries.
/// Authenticated controller traffic must never inherit a system/environment
/// proxy or follow a redirect that could disclose the random local secret.
pub(crate) fn build_delay_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .pool_max_idle_per_host(64)
        .pool_idle_timeout(Duration::from_secs(60))
        .build()
        .map_err(|_| "PROXY_PROBE_FAILED".to_string())
}

static SHARED_DELAY_CLIENT: LazyLock<Option<reqwest::Client>> =
    LazyLock::new(|| build_delay_client().ok());

pub(crate) fn validate_delay_url(value: &str) -> Result<String, String> {
    if value.len() > 4096 {
        return Err("PROXY_INVALID_URL".into());
    }
    let url = url::Url::parse(value).map_err(|_| "PROXY_INVALID_URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("PROXY_INVALID_URL".into());
    }
    Ok(url.into())
}

impl EngineController {
    pub(crate) async fn measure_delay(&self, test_url: &str) -> Result<u64, String> {
        if self.entry.is_empty() {
            let url = validate_delay_url(test_url)?;
            let client = reqwest::Client::builder()
                .no_proxy()
                .proxy(reqwest::Proxy::all(&self.proxy_url).map_err(|_| "PROXY_PROBE_FAILED")?)
                .timeout(DELAY_TIMEOUT)
                .build()
                .map_err(|_| "PROXY_PROBE_FAILED")?;
            let started = std::time::Instant::now();
            let response = client
                .head(url)
                .send()
                .await
                .map_err(|_| "PROXY_PROBE_FAILED")?;
            if !response.status().is_success() {
                return Err("PROXY_PROBE_FAILED".into());
            }
            return Ok((started.elapsed().as_millis() as u64).max(1));
        }
        query_delay(self, &self.entry, test_url, DELAY_TIMEOUT).await
    }

    pub(crate) async fn measure_leaf_delay(
        &self,
        tag: &str,
        test_url: &str,
    ) -> Result<u64, String> {
        query_delay(self, tag, test_url, DELAY_TIMEOUT).await
    }
}

pub(crate) async fn query_delay_pooled(
    client: &reqwest::Client,
    endpoint: &str,
    secret: &str,
    provider: Option<&str>,
    tag: &str,
    test_url: &str,
    timeout: Duration,
) -> DelayOutcome {
    let test_url = match validate_delay_url(test_url) {
        Ok(url) => url,
        Err(code) => return DelayOutcome::Failed(code),
    };
    let deadline = timeout + Duration::from_millis(500);
    // Provider-backed proxies in Mihomo live under `/providers/proxies/{provider}/{name}/healthcheck`,
    // whereas inline proxies live under `/proxies/{name}/delay`. Both return `{"delay": N}`.
    let url = match provider.filter(|p| !p.is_empty()) {
        Some(prov) => format!(
            "{endpoint}/providers/proxies/{}/{}/healthcheck",
            urlencoding::encode(prov),
            urlencoding::encode(tag)
        ),
        None => format!("{endpoint}/proxies/{}/delay", urlencoding::encode(tag)),
    };
    let timeout_ms_str = timeout.as_millis().to_string();

    let result = tokio::time::timeout(deadline, async {
        let mut response = match client
            .get(&url)
            .bearer_auth(secret)
            .query(&[("url", test_url.as_str()), ("timeout", timeout_ms_str.as_str())])
            .timeout(deadline)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(error) => {
                return if error.is_timeout() {
                    DelayOutcome::Timeout
                } else {
                    DelayOutcome::Failed("PROXY_PROBE_FAILED".into())
                };
            }
        };

        let status = response.status();
        if status == reqwest::StatusCode::GATEWAY_TIMEOUT
            || status == reqwest::StatusCode::REQUEST_TIMEOUT
        {
            return DelayOutcome::Timeout;
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return DelayOutcome::Failed("PROXY_NOT_FOUND".into());
        }
        if response
            .content_length()
            .is_some_and(|size| size > RESPONSE_LIMIT as u64)
        {
            return DelayOutcome::Failed("PROXY_PROBE_RESPONSE".into());
        }
        let mut body = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if body.len() + chunk.len() > RESPONSE_LIMIT {
                        return DelayOutcome::Failed("PROXY_PROBE_RESPONSE".into());
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(error) => {
                    return if error.is_timeout() {
                        DelayOutcome::Timeout
                    } else {
                        DelayOutcome::Failed("PROXY_PROBE_FAILED".into())
                    };
                }
            }
        }

        if status != reqwest::StatusCode::OK {
            return classify_controller_error(&body);
        }

        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body) else {
            return DelayOutcome::Failed("PROXY_PROBE_RESPONSE".into());
        };
        match value["delay"]
            .as_u64()
            .filter(|delay| *delay > 0 && *delay <= u16::MAX as u64)
        {
            Some(delay) => DelayOutcome::Ok(delay),
            None => DelayOutcome::Failed("PROXY_PROBE_RESPONSE".into()),
        }
    })
    .await;

    match result {
        Ok(outcome) => outcome,
        Err(_) => DelayOutcome::Timeout,
    }
}

/// Classify Mihomo error bodies into fixed short error codes without ever exposing
/// raw upstream URLs, hostnames, or controller error text.
fn classify_controller_error(body: &[u8]) -> DelayOutcome {
    let message = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["message"].as_str().map(|s| s.to_ascii_lowercase()))
        .unwrap_or_else(|| String::from_utf8_lossy(body).to_ascii_lowercase());

    if message.contains("timeout")
        || message.contains("timed out")
        || message.contains("deadline exceeded")
        || message.contains("context deadline")
    {
        return DelayOutcome::Timeout;
    }
    if message.contains("no such host")
        || message.contains("dns")
        || message.contains("lookup ")
    {
        return DelayOutcome::Failed("PROXY_DNS_FAILED".into());
    }
    if message.contains("tls") || message.contains("x509") || message.contains("certificate") {
        return DelayOutcome::Failed("PROXY_TLS_FAILED".into());
    }
    if message.contains("connection refused") {
        return DelayOutcome::Failed("PROXY_CONNECTION_REFUSED".into());
    }
    if message.contains("handshake")
        || message.contains("unexpected eof")
        || message.contains("eof")
        || message.contains("connection reset")
    {
        return DelayOutcome::Failed("PROXY_HANDSHAKE_FAILED".into());
    }
    if message.contains("unsupported") {
        return DelayOutcome::Failed("PROXY_UNSUPPORTED_PROTOCOL".into());
    }
    DelayOutcome::Failed("PROXY_PROBE_FAILED".into())
}

async fn query_delay(
    controller: &EngineController,
    tag: &str,
    test_url: &str,
    timeout: Duration,
) -> Result<u64, String> {
    let owned_client;
    let client = match SHARED_DELAY_CLIENT.as_ref() {
        Some(client) => client,
        None => {
            owned_client = build_delay_client()?;
            &owned_client
        }
    };
    match query_delay_pooled(
        client,
        &controller.endpoint,
        &controller.secret,
        None,
        tag,
        test_url,
        timeout,
    )
    .await
    {
        DelayOutcome::Ok(delay) => Ok(delay),
        DelayOutcome::Timeout => Err("PROXY_PROBE_TIMEOUT".into()),
        DelayOutcome::Failed(code) => Err(code),
    }
}
