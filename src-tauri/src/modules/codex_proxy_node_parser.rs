//! FlClash-grade tolerant share-link parser; never echo credentials in errors.
//! Emits the legacy intermediate schema whenever compatible with saved bindings,
//! and emits the native Mihomo `{"type":"mihomo","proxy":{...}}` envelope for
//! modern protocols (`anytls`, `hysteria`, `ssr`) and extended Mihomo options
//! (`ss` plugins/ciphers, `vmess` aid!=0, `h2`/`xhttp`, `hysteria2` `ports`/`mport`).
use base64::{engine::general_purpose, Engine as _};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use url::Url;

const INVALID: &str = "PROXY_INVALID_URL";
const UNSUPPORTED: &str = "PROXY_UNSUPPORTED_OPTION";
type Parsed<T> = Result<T, String>;

const LEGACY_SS_CIPHERS: &[&str] = &[
    "aes-128-gcm",
    "aes-192-gcm",
    "aes-256-gcm",
    "chacha20-ietf-poly1305",
    "xchacha20-ietf-poly1305",
    "2022-blake3-aes-128-gcm",
    "2022-blake3-aes-256-gcm",
    "2022-blake3-chacha20-poly1305",
];

const MIHOMO_SS_CIPHERS: &[&str] = &[
    "aes-128-gcm",
    "aes-192-gcm",
    "aes-256-gcm",
    "aes-128-cfb",
    "aes-192-cfb",
    "aes-256-cfb",
    "aes-128-ctr",
    "aes-192-ctr",
    "aes-256-ctr",
    "aes-128-ccm",
    "aes-192-ccm",
    "aes-256-ccm",
    "aes-128-gcm-siv",
    "aes-256-gcm-siv",
    "chacha20-ietf-poly1305",
    "xchacha20-ietf-poly1305",
    "chacha20",
    "chacha20-ietf",
    "xchacha20",
    "rc4",
    "rc4-md5",
    "bf-cfb",
    "camellia-128-cfb",
    "camellia-192-cfb",
    "camellia-256-cfb",
    "salsa20",
    "2022-blake3-aes-128-gcm",
    "2022-blake3-aes-192-gcm",
    "2022-blake3-aes-256-gcm",
    "2022-blake3-chacha20-poly1305",
    "none",
    "dummy",
    "plain",
];

const LEGACY_UTLS_FPS: &[&str] = &[
    "chrome",
    "firefox",
    "safari",
    "ios",
    "android",
    "edge",
    "360",
    "qq",
    "random",
    "randomized",
];

/// Tolerant percent decoder: decodes valid `%XX` sequences and preserves literal
/// `%` whenever not followed by 2 valid ASCII hex digits (e.g. `HK 50% 0.5x`).
pub(crate) fn decode_percent_tolerant(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h1 = (b[i + 1] as char).to_digit(16);
            let h2 = (b[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (h1, h2) {
                bytes.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        bytes.push(b[i]);
        i += 1;
    }
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn decode(s: &str) -> Parsed<String> {
    let result = decode_percent_tolerant(s);
    if result.chars().any(char::is_control) {
        return Err(INVALID.into());
    }
    Ok(result)
}

fn b64(s: &str) -> Parsed<Vec<u8>> {
    let compact: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    [
        general_purpose::STANDARD,
        general_purpose::STANDARD_NO_PAD,
        general_purpose::URL_SAFE,
        general_purpose::URL_SAFE_NO_PAD,
    ]
    .iter()
    .find_map(|e| e.decode(&compact).ok())
    .ok_or_else(|| INVALID.into())
}

/// Parse URL with FlClash-style bare `@` tolerance in userinfo (e.g., email/password containing `@`).
fn parse_url_tolerant(input: &str) -> Parsed<Url> {
    if let Ok(url) = Url::parse(input) {
        return Ok(url);
    }
    if let Some((scheme, rest)) = input.split_once("://") {
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let suffix = &rest[authority_end..];
        if let Some((userinfo, hostport)) = authority.rsplit_once('@') {
            if userinfo.contains('@') {
                let escaped = userinfo.replace('@', "%40");
                let rebuilt = format!("{scheme}://{escaped}@{hostport}{suffix}");
                if let Ok(url) = Url::parse(&rebuilt) {
                    return Ok(url);
                }
            }
        }
    }
    Err(INVALID.into())
}

/// Tolerant query parser:
/// - Ignores unknown/extra query keys (never rejects `spx`, `headerType`, `mode`, `tfo`, etc.).
/// - Tolerates duplicate query params (last wins).
/// - Tolerates valueless flags without `=` (e.g. `?insecure&udp`, stored as `"1"`).
/// - Uses tolerant percent decoding so literal `%` in remarks/params never aborts parsing.
fn query_tolerant(url: &Url) -> Parsed<BTreeMap<String, String>> {
    let mut result = BTreeMap::new();
    for part in url
        .query()
        .unwrap_or("")
        .split('&')
        .filter(|s| !s.is_empty())
    {
        let (k, v) = match part.split_once('=') {
            Some((k, v)) => (decode(k)?, decode(v)?),
            None => (decode(part)?, "1".to_owned()),
        };
        if !k.is_empty() {
            result.insert(k, v);
        }
    }
    Ok(result)
}

fn is_valid_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || ['/', '@', '?', '#'].contains(&c))
}

fn endpoint_host_port(url: &Url, default_port: Option<u16>) -> Parsed<(String, u16)> {
    let host = url
        .host_str()
        .ok_or(INVALID)?
        .trim_start_matches('[')
        .trim_end_matches(']');
    if !valid_host(host) {
        return Err(INVALID.into());
    }
    let port = url.port().or(default_port).ok_or(INVALID)?;
    if port == 0 {
        return Err(INVALID.into());
    }
    // Tolerantly decode fragment just to reject control chars while preserving literal `%`.
    if let Some(fragment) = url.fragment() {
        let _ = decode(fragment)?;
    }
    Ok((host.to_owned(), port))
}

fn q_get<'a>(q: &'a BTreeMap<String, String>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(value) = q.get(*key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

fn parse_bool_str(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn q_bool(q: &BTreeMap<String, String>, keys: &[&str]) -> Option<bool> {
    let mut found = None;
    for key in keys {
        if let Some(val) = q.get(*key) {
            if let Some(b) = parse_bool_str(val) {
                found = Some(found.unwrap_or(false) || b);
            }
        }
    }
    found
}

fn parse_alpn(raw: &str) -> Option<Vec<String>> {
    let items: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 255)
        .map(str::to_owned)
        .collect();
    (!items.is_empty()).then_some(items)
}

fn mihomo_envelope(proxy: Map<String, Value>) -> Value {
    json!({"type": "mihomo", "proxy": Value::Object(proxy)})
}

/// Apply TLS/REALITY parameters to a Mihomo native proxy map tolerantly.
fn apply_tls_mihomo(
    proxy: &mut Map<String, Value>,
    q: &BTreeMap<String, String>,
    kind: &str,
    required: bool,
) -> Parsed<()> {
    let security = q_get(q, &["security"])
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| if required { "tls".into() } else { "none".into() });

    let insecure = q_bool(
        q,
        &["insecure", "allowInsecure", "allow_insecure", "skip-cert-verify"],
    )
    .unwrap_or(false);

    if security == "none" && !required {
        // Ignore any leftover sni/fp/pbk/sid when TLS is disabled.
        return Ok(());
    }

    if matches!(kind, "vmess" | "vless") {
        proxy.insert("tls".into(), json!(true));
    }
    if insecure {
        proxy.insert("skip-cert-verify".into(), json!(true));
    }
    if let Some(sni) = q_get(q, &["sni", "peer", "servername"]) {
        if !sni.chars().any(char::is_whitespace) {
            let field = if matches!(kind, "vmess" | "vless") {
                "servername"
            } else {
                "sni"
            };
            proxy.insert(field.into(), json!(sni));
        }
    }
    if let Some(alpn_raw) = q_get(q, &["alpn"]) {
        if let Some(items) = parse_alpn(alpn_raw) {
            proxy.insert("alpn".into(), json!(items));
        }
    }
    if let Some(fp) = q_get(q, &["fp", "fingerprint", "client-fingerprint"]) {
        proxy.insert("client-fingerprint".into(), json!(fp));
    }
    if security == "reality" {
        let pbk = q_get(q, &["pbk"]).ok_or(INVALID)?;
        let sid = q.get("sid").map(String::as_str).unwrap_or("").trim();
        proxy.insert(
            "reality-opts".into(),
            json!({"public-key": pbk, "short-id": sid}),
        );
        if !proxy.contains_key("client-fingerprint") {
            proxy.insert("client-fingerprint".into(), json!("chrome"));
        }
    }
    Ok(())
}

/// Apply transport parameters to a Mihomo native proxy map tolerantly.
fn apply_transport_mihomo(proxy: &mut Map<String, Value>, q: &BTreeMap<String, String>) {
    let raw_net = q_get(q, &["type", "net"])
        .unwrap_or("tcp")
        .to_ascii_lowercase();
    match raw_net.as_str() {
        "tcp" | "raw" | "none" | "" => {
            // Tolerate leftover/empty path, host, serviceName, headerType.
            if q_get(q, &["headerType"]).is_some_and(|h| h.eq_ignore_ascii_case("http")) {
                proxy.insert("network".into(), json!("http"));
                let mut opts = Map::new();
                if let Some(path) = q_get(q, &["path"]) {
                    opts.insert("path".into(), json!([path]));
                }
                if let Some(host) = q_get(q, &["host"]) {
                    opts.insert("headers".into(), json!({"Host": [host]}));
                }
                if !opts.is_empty() {
                    proxy.insert("http-opts".into(), Value::Object(opts));
                }
            }
        }
        "ws" | "websocket" | "httpupgrade" => {
            proxy.insert("network".into(), json!("ws"));
            let mut opts = Map::new();
            opts.insert("path".into(), json!(q_get(q, &["path"]).unwrap_or("/")));
            if let Some(host) = q_get(q, &["host"]) {
                opts.insert("headers".into(), json!({"Host": host}));
            }
            if raw_net == "httpupgrade" {
                opts.insert("v2ray-http-upgrade".into(), json!(true));
            }
            proxy.insert("ws-opts".into(), Value::Object(opts));
        }
        "grpc" => {
            proxy.insert("network".into(), json!("grpc"));
            let svc = q_get(q, &["serviceName", "service-name", "service_name"]).unwrap_or("");
            proxy.insert("grpc-opts".into(), json!({"grpc-service-name": svc}));
        }
        "h2" | "http" => {
            proxy.insert("network".into(), json!("h2"));
            let mut opts = Map::new();
            opts.insert("path".into(), json!(q_get(q, &["path"]).unwrap_or("/")));
            if let Some(host) = q_get(q, &["host"]) {
                let hosts: Vec<&str> = host.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
                if !hosts.is_empty() {
                    opts.insert("host".into(), json!(hosts));
                }
            }
            proxy.insert("h2-opts".into(), Value::Object(opts));
        }
        "xhttp" | "splithttp" => {
            proxy.insert("network".into(), json!("xhttp"));
            let mut opts = Map::new();
            opts.insert("path".into(), json!(q_get(q, &["path"]).unwrap_or("/")));
            if let Some(host) = q_get(q, &["host"]) {
                opts.insert("host".into(), json!(host));
            }
            if let Some(mode) = q_get(q, &["mode"]) {
                opts.insert("mode".into(), json!(mode));
            }
            proxy.insert("xhttp-opts".into(), Value::Object(opts));
        }
        _ => {
            // Preserve unknown transport name for Mihomo to interpret/ignore rather than crashing import.
        }
    }
}

/// Apply TLS parameters to the legacy intermediate schema, returning `Ok(true)` if
/// legacy-compatible or `Ok(false)` if Mihomo native envelope is needed.
fn tls_legacy(out: &mut Value, q: &BTreeMap<String, String>, required: bool) -> Parsed<bool> {
    let insecure = q_bool(
        q,
        &["insecure", "allowInsecure", "allow_insecure", "skip-cert-verify"],
    )
    .unwrap_or(false);
    let security = q_get(q, &["security"])
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| if required { "tls".into() } else { "none".into() });

    if security == "none" {
        if required {
            // e.g. trojan with security=none -> fall back to Mihomo envelope or keep tls disabled.
            return Ok(false);
        }
        // Tolerantly ignore leftover sni/fp/alpn/pbk/sid when security=none!
        return Ok(true);
    }
    if !matches!(security.as_str(), "tls" | "reality") {
        return Ok(false);
    }

    let mut t = json!({"enabled": true});
    if insecure {
        t["insecure"] = json!(true);
    }
    if let Some(sni) = q_get(q, &["sni", "peer", "servername"]) {
        if sni.chars().any(char::is_whitespace) {
            return Err(INVALID.into());
        }
        t["server_name"] = json!(sni);
    }
    if let Some(alpn_raw) = q_get(q, &["alpn"]) {
        if let Some(items) = parse_alpn(alpn_raw) {
            t["alpn"] = json!(items);
        }
    }
    if let Some(fp) = q_get(q, &["fp", "fingerprint", "client-fingerprint"]) {
        if LEGACY_UTLS_FPS.contains(&fp) {
            t["utls"] = json!({"enabled": true, "fingerprint": fp});
        } else {
            return Ok(false);
        }
    }
    if security == "reality" {
        let pbk = q_get(q, &["pbk"]).ok_or(INVALID)?;
        let decoded_pbk = general_purpose::URL_SAFE_NO_PAD
            .decode(pbk)
            .or_else(|_| b64(pbk));
        let Ok(pbk_bytes) = decoded_pbk else {
            return Err(INVALID.into());
        };
        if pbk_bytes.len() != 32 {
            return Err(INVALID.into());
        }
        let pbk_norm = general_purpose::URL_SAFE_NO_PAD.encode(&pbk_bytes);
        let sid = q.get("sid").map(String::as_str).unwrap_or("").trim();
        if sid.len() > 16 || sid.len() % 2 != 0 || !sid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(false);
        }
        t["reality"] = json!({"enabled": true, "public_key": pbk_norm, "short_id": sid});
        if t.get("utls").is_none() {
            t["utls"] = json!({"enabled": true, "fingerprint": "chrome"});
        }
    }
    // Note: if security == "tls" and leftover pbk/sid exist, simply ignore them!
    out["tls"] = t;
    Ok(true)
}

/// Apply transport parameters to legacy intermediate schema, returning `Ok(true)` if
/// legacy-compatible or `Ok(false)` if Mihomo native envelope is needed (e.g. `h2`, `xhttp`).
fn transport_legacy(out: &mut Value, q: &BTreeMap<String, String>) -> bool {
    let kind = q_get(q, &["type", "net"])
        .unwrap_or("tcp")
        .to_ascii_lowercase();
    match kind.as_str() {
        "tcp" | "raw" | "none" | "" => {
            if q_get(q, &["headerType"]).is_some_and(|h| h.eq_ignore_ascii_case("http")) {
                return false;
            }
            // Ignore leftover/empty path, host, serviceName!
            true
        }
        "ws" | "websocket" | "httpupgrade" => {
            let norm_kind = if kind == "httpupgrade" {
                "httpupgrade"
            } else {
                "ws"
            };
            let mut t = json!({"type": norm_kind, "path": q_get(q, &["path"]).unwrap_or("/")});
            if let Some(host) = q_get(q, &["host"]) {
                if norm_kind == "httpupgrade" {
                    t["host"] = json!(host);
                } else {
                    t["headers"] = json!({"Host": host});
                }
            }
            out["transport"] = t;
            true
        }
        "grpc" => {
            let svc = q_get(q, &["serviceName", "service-name", "service_name"]).unwrap_or("");
            out["transport"] = json!({"type": "grpc", "service_name": svc});
            true
        }
        _ => false,
    }
}

fn parse_ss_plugin(raw: &str) -> Option<(String, Value)> {
    let mut parts = raw.split(';');
    let raw_name = parts.next()?.trim();
    if raw_name.is_empty() {
        return None;
    }
    let normalized = match raw_name {
        "obfs-local" | "simple-obfs" => "obfs",
        other => other,
    };
    let mut opts = Map::new();
    for item in parts {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        match item.split_once('=') {
            Some((k, v)) => {
                let k = k.trim();
                let v = v.trim();
                let mapped_key = if normalized == "obfs" {
                    match k {
                        "obfs" => "mode",
                        "obfs-host" => "host",
                        "obfs-uri" => "path",
                        other => other,
                    }
                } else {
                    k
                };
                if let Some(b) = parse_bool_str(v) {
                    if matches!(mapped_key, "tls" | "mux" | "skip-cert-verify" | "v2ray-http-upgrade") {
                        opts.insert(mapped_key.into(), json!(b));
                        continue;
                    }
                }
                opts.insert(mapped_key.into(), json!(v));
            }
            None => {
                opts.insert(item.into(), json!(true));
            }
        }
    }
    Some((normalized.to_owned(), Value::Object(opts)))
}

fn ss(input: &str) -> Parsed<Value> {
    let rest = input.strip_prefix("ss://").ok_or(INVALID)?;
    // Support BOTH SIP002 (`ss://BASE64(method:pass)@host:port[?plugin=...][#name]`)
    // AND legacy full-Base64 (`ss://BASE64(method:pass@host:port)[#name]`).
    let (without_frag, _frag) = match rest.split_once('#') {
        Some((before, frag)) => {
            let _ = decode(frag)?;
            (before, Some(frag))
        }
        None => (rest, None),
    };
    let (authority_part, query_part) = match without_frag.split_once('?') {
        Some((a, q)) => (a.trim_end_matches('/'), Some(q)),
        None => (without_frag.trim_end_matches('/'), None),
    };

    let (method, password, host, port, query_map) = if authority_part.contains('@') {
        // SIP002 or plain `method:pass@host:port`
        let url = parse_url_tolerant(input)?;
        let (host, port) = endpoint_host_port(&url, None)?;
        let q = query_tolerant(&url)?;
        let (user_raw, _) = authority_part.rsplit_once('@').ok_or(INVALID)?;
        let raw = decode(user_raw)?;
        let credentials = if raw.contains(':') {
            raw
        } else {
            String::from_utf8(b64(&raw)?).map_err(|_| INVALID)?
        };
        let (m, p) = credentials.split_once(':').ok_or(INVALID)?;
        (m.to_ascii_lowercase(), p.to_owned(), host, port, q)
    } else {
        // Legacy full-Base64: `ss://BASE64(method:pass@host:port[?plugin=...])`
        let decoded_full = String::from_utf8(b64(authority_part)?).map_err(|_| INVALID)?;
        let (creds, host_and_rest) = decoded_full.rsplit_once('@').ok_or(INVALID)?;
        let (m, p) = creds.split_once(':').ok_or(INVALID)?;
        let rebuilt = if let Some(q) = query_part {
            if host_and_rest.contains('?') {
                format!("ss://{host_and_rest}&{q}")
            } else {
                format!("ss://{host_and_rest}?{q}")
            }
        } else {
            format!("ss://{host_and_rest}")
        };
        let url = parse_url_tolerant(&rebuilt)?;
        let (host, port) = endpoint_host_port(&url, None)?;
        let q = query_tolerant(&url)?;
        (m.to_ascii_lowercase(), p.to_owned(), host, port, q)
    };

    if password.is_empty()
        || method.is_empty()
        || password.chars().any(char::is_control)
        || method.chars().any(char::is_control)
    {
        return Err(INVALID.into());
    }

    if !MIHOMO_SS_CIPHERS.contains(&method.as_str()) {
        return Err(UNSUPPORTED.into());
    }

    let plugin = q_get(&query_map, &["plugin"]).and_then(parse_ss_plugin);
    let legacy_cipher = LEGACY_SS_CIPHERS.contains(&method.as_str());
    let has_plugin = plugin.is_some();

    if legacy_cipher && !has_plugin {
        if method.starts_with("2022-") {
            let len = if method == "2022-blake3-aes-128-gcm" {
                16
            } else {
                32
            };
            for key in password.split(':') {
                if b64(key)?.len() != len {
                    return Err(INVALID.into());
                }
            }
        }
        return Ok(json!({
            "type": "shadowsocks",
            "server": host,
            "server_port": port,
            "method": method,
            "password": password,
            "connect_timeout": "10s"
        }));
    }

    let mut proxy = Map::new();
    proxy.insert("name".into(), json!("account-node"));
    proxy.insert("type".into(), json!("ss"));
    proxy.insert("server".into(), json!(host));
    proxy.insert("port".into(), json!(port));
    proxy.insert("cipher".into(), json!(method));
    proxy.insert("password".into(), json!(password));
    proxy.insert("udp".into(), json!(q_bool(&query_map, &["udp"]).unwrap_or(true)));
    if let Some((plugin_name, plugin_opts)) = plugin {
        proxy.insert("plugin".into(), json!(plugin_name));
        if plugin_opts.as_object().is_some_and(|m| !m.is_empty()) {
            proxy.insert("plugin-opts".into(), plugin_opts);
        }
    }
    Ok(mihomo_envelope(proxy))
}

fn vmess(input: &str) -> Parsed<Value> {
    let raw_body = input.strip_prefix("vmess://").ok_or(INVALID)?;
    let (body, _frag) = match raw_body.split_once('#') {
        Some((b, f)) => {
            let _ = decode(f)?;
            (b, Some(f))
        }
        None => (raw_body, None),
    };
    let bytes = b64(body)?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    let obj = value.as_object().ok_or(INVALID)?;

    let field_str = |keys: &[&str], fallback: &str| -> Parsed<String> {
        for key in keys {
            if let Some(v) = obj.get(*key) {
                match v {
                    Value::Null => continue,
                    Value::String(s) => {
                        if s.chars().any(char::is_control) {
                            return Err(INVALID.into());
                        }
                        if !s.is_empty() {
                            return Ok(s.clone());
                        }
                    }
                    Value::Number(n) => return Ok(n.to_string()),
                    Value::Bool(b) => return Ok(b.to_string()),
                    _ => continue,
                }
            }
        }
        Ok(fallback.into())
    };

    let id = field_str(&["id", "uuid"], "")?;
    if id.is_empty() {
        return Err(INVALID.into());
    }
    let host_raw = field_str(&["add", "server"], "")?;
    let host = host_raw.trim_start_matches('[').trim_end_matches(']');
    if !valid_host(host) {
        return Err(INVALID.into());
    }
    let port_str = field_str(&["port"], "")?;
    let port: u16 = port_str.trim().parse().map_err(|_| INVALID)?;
    if port == 0 {
        return Err(INVALID.into());
    }
    let aid_str = field_str(&["aid", "alterId", "alter_id"], "0")?;
    let aid: u64 = aid_str.trim().parse().unwrap_or(0);
    let security = field_str(&["scy", "cipher", "security"], "auto")?;
    let security = if security.is_empty() {
        "auto".to_owned()
    } else {
        security.to_ascii_lowercase()
    };

    let mut q = BTreeMap::new();
    let tls_val = field_str(&["tls"], "")?.to_ascii_lowercase();
    let tls_security = match tls_val.as_str() {
        "tls" | "1" | "true" => "tls",
        "" | "none" | "0" | "false" => "none",
        other => other,
    };
    q.insert("security".into(), tls_security.into());
    let net = field_str(&["net"], "tcp")?.to_ascii_lowercase();
    q.insert("type".into(), if net.is_empty() { "tcp".into() } else { net });
    let header_type = field_str(&["type"], "none")?;
    if !header_type.is_empty() && !header_type.eq_ignore_ascii_case("none") {
        q.insert("headerType".into(), header_type);
    }

    for (from_keys, to) in [
        (&["host"][..], "host"),
        (&["path"][..], "path"),
        (&["sni", "servername"][..], "sni"),
        (&["alpn"][..], "alpn"),
        (&["fp", "fingerprint", "client-fingerprint"][..], "fp"),
        (&["serviceName", "service_name"][..], "serviceName"),
        (
            &["insecure", "allowInsecure", "allow_insecure", "skip-cert-verify"][..],
            "insecure",
        ),
    ] {
        let val = field_str(from_keys, "")?;
        if !val.is_empty() {
            q.insert(to.into(), val);
        }
    }
    // For grpc vmess links, many panels put serviceName inside `path`.
    if q.get("type").map(String::as_str) == Some("grpc") && !q.contains_key("serviceName") {
        if let Some(p) = q.get("path").cloned() {
            q.insert("serviceName".into(), p);
        }
    }

    let legacy_scy = ["auto", "aes-128-gcm", "chacha20-poly1305", "zero", "none"]
        .contains(&security.as_str());
    let can_legacy = is_valid_uuid(&id) && aid == 0 && legacy_scy;

    if can_legacy {
        let mut out = json!({
            "type": "vmess",
            "server": host,
            "server_port": port,
            "uuid": id,
            "security": security,
            "alter_id": 0,
            "connect_timeout": "10s"
        });
        if tls_legacy(&mut out, &q, false)? && transport_legacy(&mut out, &q) {
            return Ok(out);
        }
    }

    let mut proxy = Map::new();
    proxy.insert("name".into(), json!("account-node"));
    proxy.insert("type".into(), json!("vmess"));
    proxy.insert("server".into(), json!(host));
    proxy.insert("port".into(), json!(port));
    proxy.insert("uuid".into(), json!(id));
    proxy.insert("alterId".into(), json!(aid));
    proxy.insert("cipher".into(), json!(security));
    proxy.insert("udp".into(), json!(true));
    apply_tls_mihomo(&mut proxy, &q, "vmess", false)?;
    apply_transport_mihomo(&mut proxy, &q);
    Ok(mihomo_envelope(proxy))
}

fn ssr(input: &str) -> Parsed<Value> {
    let raw_body = input.strip_prefix("ssr://").ok_or(INVALID)?;
    let decoded = String::from_utf8(b64(raw_body)?).map_err(|_| INVALID)?;
    let (main_part, query_part) = match decoded.split_once("/?") {
        Some((m, q)) => (m, Some(q)),
        None => match decoded.split_once('?') {
            Some((m, q)) => (m, Some(q)),
            None => (decoded.as_str(), None),
        },
    };
    let parts: Vec<&str> = main_part.split(':').collect();
    if parts.len() < 6 {
        return Err(INVALID.into());
    }
    // IPv6 host may contain colons before the final 5 colon-separated fields.
    let n = parts.len();
    let host_raw = parts[..n - 5].join(":");
    let host = host_raw.trim_start_matches('[').trim_end_matches(']');
    if !valid_host(host) {
        return Err(INVALID.into());
    }
    let port: u16 = parts[n - 5].parse().map_err(|_| INVALID)?;
    if port == 0 {
        return Err(INVALID.into());
    }
    let protocol = parts[n - 4].trim();
    let method = parts[n - 3].trim();
    let obfs = parts[n - 2].trim();
    let password = String::from_utf8(b64(parts[n - 1])?).map_err(|_| INVALID)?;
    if protocol.is_empty()
        || method.is_empty()
        || obfs.is_empty()
        || password.is_empty()
        || password.chars().any(char::is_control)
    {
        return Err(INVALID.into());
    }

    let mut proxy = Map::new();
    proxy.insert("name".into(), json!("account-node"));
    proxy.insert("type".into(), json!("ssr"));
    proxy.insert("server".into(), json!(host));
    proxy.insert("port".into(), json!(port));
    proxy.insert("cipher".into(), json!(method));
    proxy.insert("password".into(), json!(password));
    proxy.insert("protocol".into(), json!(protocol));
    proxy.insert("obfs".into(), json!(obfs));
    proxy.insert("udp".into(), json!(true));

    if let Some(q) = query_part {
        for pair in q.split('&').filter(|s| !s.is_empty()) {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            if v.is_empty() {
                continue;
            }
            if let Ok(val_bytes) = b64(v) {
                if let Ok(val_str) = String::from_utf8(val_bytes) {
                    if !val_str.is_empty() && !val_str.chars().any(char::is_control) {
                        match k {
                            "obfsparam" => {
                                proxy.insert("obfs-param".into(), json!(val_str));
                            }
                            "protoparam" => {
                                proxy.insert("protocol-param".into(), json!(val_str));
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    Ok(mihomo_envelope(proxy))
}

fn anytls(url: &Url) -> Parsed<Value> {
    let (host, port) = endpoint_host_port(url, Some(443))?;
    let q = query_tolerant(url)?;
    let user = decode(url.username())?;
    let password = match url.password() {
        Some(p) => format!("{user}:{}", decode(p)?),
        None => user,
    };
    if password.is_empty() {
        return Err(INVALID.into());
    }
    let mut proxy = Map::new();
    proxy.insert("name".into(), json!("account-node"));
    proxy.insert("type".into(), json!("anytls"));
    proxy.insert("server".into(), json!(host));
    proxy.insert("port".into(), json!(port));
    proxy.insert("password".into(), json!(password));
    proxy.insert("udp".into(), json!(q_bool(&q, &["udp"]).unwrap_or(true)));
    apply_tls_mihomo(&mut proxy, &q, "anytls", true)?;
    for key in [
        "idle-session-check-interval",
        "idle-session-timeout",
        "min-idle-session",
    ] {
        if let Some(val) = q.get(key).and_then(|v| v.parse::<u64>().ok()) {
            proxy.insert(key.into(), json!(val));
        }
    }
    Ok(mihomo_envelope(proxy))
}

fn hysteria_v1(url: &Url) -> Parsed<Value> {
    let (host, port) = endpoint_host_port(url, Some(443))?;
    let q = query_tolerant(url)?;
    let mut proxy = Map::new();
    proxy.insert("name".into(), json!("account-node"));
    proxy.insert("type".into(), json!("hysteria"));
    proxy.insert("server".into(), json!(host));
    proxy.insert("port".into(), json!(port));

    let auth = q_get(&q, &["auth"])
        .map(str::to_owned)
        .or_else(|| {
            let u = decode(url.username()).ok()?;
            (!u.is_empty()).then_some(u)
        });
    if let Some(auth_str) = auth {
        proxy.insert("auth-str".into(), json!(auth_str));
    }
    let proto = q_get(&q, &["protocol"]).unwrap_or("udp");
    proxy.insert("protocol".into(), json!(proto));
    proxy.insert("up".into(), json!(q_get(&q, &["upmbps", "up"]).unwrap_or("100")));
    proxy.insert("down".into(), json!(q_get(&q, &["downmbps", "down"]).unwrap_or("100")));
    if let Some(obfs) = q_get(&q, &["obfs", "obfsParam", "obfs-password"]) {
        if !obfs.eq_ignore_ascii_case("none") {
            proxy.insert("obfs".into(), json!(obfs));
        }
    }
    if let Some(sni) = q_get(&q, &["peer", "sni"]) {
        proxy.insert("sni".into(), json!(sni));
    }
    if let Some(alpn_raw) = q_get(&q, &["alpn"]) {
        if let Some(items) = parse_alpn(alpn_raw) {
            proxy.insert("alpn".into(), json!(items));
        }
    }
    if q_bool(&q, &["insecure", "allowInsecure", "skip-cert-verify"]).unwrap_or(false) {
        proxy.insert("skip-cert-verify".into(), json!(true));
    }
    if let Some(ports) = q_get(&q, &["mport", "ports"]) {
        proxy.insert("ports".into(), json!(ports));
    }
    Ok(mihomo_envelope(proxy))
}

fn socks_or_http(input: &str) -> Parsed<Value> {
    // Support Shadowrocket/V2Ray Base64 `socks://BASE64(user:pass@host:port)#name` or
    // `socks://BASE64(user:pass)@host:port#name` as well as standard RFC URLs.
    let url = if let Some(rest) = input.strip_prefix("socks://") {
        let (before_frag, frag) = match rest.split_once('#') {
            Some((a, b)) => (a, Some(b)),
            None => (rest, None),
        };
        if !before_frag.contains('@') && !before_frag.contains(':') {
            let decoded = String::from_utf8(b64(before_frag.trim_end_matches('/'))?)
                .map_err(|_| INVALID)?;
            let rebuilt = match frag {
                Some(f) => format!("socks5://{decoded}#{f}"),
                None => format!("socks5://{decoded}"),
            };
            parse_url_tolerant(&rebuilt)?
        } else {
            parse_url_tolerant(input)?
        }
    } else {
        parse_url_tolerant(input)?
    };

    if !matches!(url.path(), "" | "/") {
        return Err(UNSUPPORTED.into());
    }
    let scheme = url.scheme().to_ascii_lowercase();
    let is_socks = matches!(scheme.as_str(), "socks" | "socks5" | "socks5h");
    let default_port = match scheme.as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    let (host, port) = endpoint_host_port(&url, default_port)?;
    let q = query_tolerant(&url)?;

    let mut out = json!({
        "type": if is_socks { "socks" } else { "http" },
        "server": host,
        "server_port": port,
        "connect_timeout": "10s"
    });
    if is_socks {
        out["version"] = json!("5");
    }
    if scheme == "https" {
        let mut tls_obj = json!({"enabled": true});
        if let Some(sni) = q_get(&q, &["sni"]) {
            tls_obj["server_name"] = json!(sni);
        }
        if q_bool(&q, &["insecure", "allowInsecure", "skip-cert-verify"]).unwrap_or(false) {
            tls_obj["insecure"] = json!(true);
        }
        out["tls"] = tls_obj;
    }

    let raw_user = decode(url.username())?;
    if !raw_user.is_empty() || url.password().is_some() {
        if is_socks && url.password().is_none() && !raw_user.contains(':') {
            // Handle `socks://BASE64(user:pass)@host:port`
            if let Ok(decoded_bytes) = b64(&raw_user) {
                if let Ok(decoded_creds) = String::from_utf8(decoded_bytes) {
                    if let Some((u, p)) = decoded_creds.split_once(':') {
                        if !u.chars().any(char::is_control) && !p.chars().any(char::is_control) {
                            out["username"] = json!(u);
                            out["password"] = json!(p);
                            return Ok(out);
                        }
                    }
                }
            }
        }
        out["username"] = json!(raw_user);
        if let Some(p) = url.password() {
            out["password"] = json!(decode(p)?);
        }
    }
    Ok(out)
}

/// Extract display remark/name from any supported share-link tolerantly.
pub(crate) fn extract_link_name(link: &str) -> Option<String> {
    if let Some(raw) = link.strip_prefix("vmess://") {
        let body = raw.split_once('#').map(|(a, _)| a).unwrap_or(raw);
        if let Ok(bytes) = b64(body) {
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                for key in ["ps", "remarks", "name"] {
                    if let Some(s) = val.get(key).and_then(Value::as_str) {
                        let trimmed = s.trim();
                        if !trimmed.is_empty() {
                            return Some(trimmed.to_owned());
                        }
                    }
                }
            }
        }
    }
    if let Some(raw) = link.strip_prefix("ssr://") {
        if let Ok(decoded) = b64(raw).and_then(|b| String::from_utf8(b).map_err(|_| INVALID.into()))
        {
            if let Some((_, q)) = decoded.split_once('?') {
                for pair in q.split('&') {
                    if let Some(("remarks", val)) = pair.split_once('=') {
                        if let Ok(bytes) = b64(val) {
                            if let Ok(text) = String::from_utf8(bytes) {
                                let trimmed = text.trim();
                                if !trimmed.is_empty() {
                                    return Some(trimmed.to_owned());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    link.split_once('#')
        .map(|(_, frag)| decode_percent_tolerant(frag))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Tolerantly parse a proxy share-link into an outbound value; callers must not log the result.
pub fn parse_node_link(input: &str) -> Parsed<Value> {
    if input.len() > 8192 || input.chars().any(char::is_control) {
        return Err(INVALID.into());
    }
    let input = input.trim();
    if input.is_empty() {
        return Err(INVALID.into());
    }
    let lower_prefix = input
        .split_once("://")
        .map(|(s, _)| s.to_ascii_lowercase())
        .ok_or(INVALID)?;

    match lower_prefix.as_str() {
        "vmess" => return vmess(input),
        "ss" => return ss(input),
        "ssr" => return ssr(input),
        "socks" | "socks5" | "socks5h" | "http" | "https" => return socks_or_http(input),
        _ => {}
    }

    let url = parse_url_tolerant(input)?;
    let kind = match lower_prefix.as_str() {
        "hy2" => "hysteria2",
        "hysteria2" => "hysteria2",
        "hysteria" | "hy" => "hysteria",
        "vless" => "vless",
        "trojan" => "trojan",
        "tuic" => "tuic",
        "anytls" => "anytls",
        _ => return Err(UNSUPPORTED.into()),
    };

    match kind {
        "anytls" => return anytls(&url),
        "hysteria" => return hysteria_v1(&url),
        _ => {}
    }

    let default_port = matches!(kind, "hysteria2" | "trojan" | "tuic" | "vless").then_some(443);
    let (host, port) = endpoint_host_port(&url, default_port)?;
    let q = query_tolerant(&url)?;
    let user = decode(url.username())?;
    if user.is_empty() {
        return Err(INVALID.into());
    }

    match kind {
        "vless" | "trojan" => {
            let credential = match url.password() {
                Some(p) if kind == "trojan" => format!("{user}:{}", decode(p)?),
                Some(_) => return Err(INVALID.into()),
                None => user,
            };

            let flow_opt = q_get(&q, &["flow"])
                .filter(|f| !f.eq_ignore_ascii_case("none") && !f.eq_ignore_ascii_case("null"));
            let encryption_opt = q_get(&q, &["encryption"]);

            let legacy_flow_ok = match flow_opt {
                None => true,
                Some("xtls-rprx-vision") => {
                    matches!(q_get(&q, &["type", "net"]).unwrap_or("tcp"), "tcp" | "raw" | "none" | "")
                        && matches!(
                            q_get(&q, &["security"]).unwrap_or(if kind == "trojan" { "tls" } else { "none" }),
                            "tls" | "reality"
                        )
                }
                Some(_) => false,
            };
            let legacy_enc_ok =
                encryption_opt.is_none_or(|e| e.eq_ignore_ascii_case("none") || e.is_empty());
            let can_legacy = (kind == "trojan" || is_valid_uuid(&credential))
                && legacy_flow_ok
                && legacy_enc_ok;

            if can_legacy {
                let mut out = json!({
                    "type": kind,
                    "server": host,
                    "server_port": port,
                    "connect_timeout": "10s"
                });
                if kind == "vless" {
                    out["uuid"] = json!(credential);
                    if let Some(flow) = flow_opt {
                        out["flow"] = json!(flow);
                    }
                } else {
                    out["password"] = json!(credential);
                }
                if tls_legacy(&mut out, &q, kind == "trojan")? && transport_legacy(&mut out, &q) {
                    return Ok(out);
                }
            }

            let mut proxy = Map::new();
            proxy.insert("name".into(), json!("account-node"));
            proxy.insert("type".into(), json!(kind));
            proxy.insert("server".into(), json!(host));
            proxy.insert("port".into(), json!(port));
            if kind == "vless" {
                proxy.insert("uuid".into(), json!(credential));
                if let Some(flow) = flow_opt {
                    proxy.insert("flow".into(), json!(flow));
                }
                if let Some(enc) = encryption_opt {
                    proxy.insert("encryption".into(), json!(enc));
                }
            } else {
                proxy.insert("password".into(), json!(credential));
            }
            proxy.insert("udp".into(), json!(q_bool(&q, &["udp"]).unwrap_or(true)));
            apply_tls_mihomo(&mut proxy, &q, kind, kind == "trojan")?;
            apply_transport_mihomo(&mut proxy, &q);
            Ok(mihomo_envelope(proxy))
        }
        "hysteria2" => {
            let password = match url.password() {
                Some(p) => format!("{user}:{}", decode(p)?),
                None => user,
            };
            let obfs = q_get(&q, &["obfs"]).filter(|o| !o.eq_ignore_ascii_case("none"));
            let obfs_password = q_get(&q, &["obfs-password", "obfs_password"]);
            let ports = q_get(&q, &["mport", "ports"]);
            let up = q_get(&q, &["up", "upmbps"]);
            let down = q_get(&q, &["down", "downmbps"]);
            let pin = q_get(&q, &["pinSHA256", "fingerprint"]);

            let needs_mihomo = ports.is_some()
                || up.is_some()
                || down.is_some()
                || pin.is_some()
                || obfs.is_some_and(|o| o != "salamander");

            if !needs_mihomo {
                let mut out = json!({
                    "type": "hysteria2",
                    "server": host,
                    "server_port": port,
                    "password": password,
                    "connect_timeout": "10s"
                });
                if let Some("salamander") = obfs {
                    if let Some(p) = obfs_password {
                        out["obfs"] = json!({"type": "salamander", "password": p});
                    }
                }
                if tls_legacy(&mut out, &q, true)? {
                    return Ok(out);
                }
            }

            let mut proxy = Map::new();
            proxy.insert("name".into(), json!("account-node"));
            proxy.insert("type".into(), json!("hysteria2"));
            proxy.insert("server".into(), json!(host));
            proxy.insert("port".into(), json!(port));
            proxy.insert("password".into(), json!(password));
            if let Some(ports) = ports {
                proxy.insert("ports".into(), json!(ports));
            }
            if let Some(up) = up {
                proxy.insert("up".into(), json!(up));
            }
            if let Some(down) = down {
                proxy.insert("down".into(), json!(down));
            }
            if let Some(obfs) = obfs {
                proxy.insert("obfs".into(), json!(obfs));
                if let Some(p) = obfs_password {
                    proxy.insert("obfs-password".into(), json!(p));
                }
            }
            if let Some(pin) = pin {
                proxy.insert("fingerprint".into(), json!(pin));
            }
            apply_tls_mihomo(&mut proxy, &q, "hysteria2", true)?;
            Ok(mihomo_envelope(proxy))
        }
        "tuic" => {
            let password = match url.password() {
                Some(p) => decode(p)?,
                None => String::new(),
            };
            let congestion = q_get(&q, &["congestion_control", "congestion-controller", "cc"])
                .unwrap_or("cubic");
            let relay = q_get(&q, &["udp_relay_mode", "udp-relay-mode"]).unwrap_or("native");
            let disable_sni = q_bool(&q, &["disable_sni", "disable-sni"]).unwrap_or(false);
            let reduce_rtt = q_bool(&q, &["reduce_rtt", "reduce-rtt"]).unwrap_or(false);

            let can_legacy = is_valid_uuid(&user)
                && !password.is_empty()
                && ["cubic", "new_reno", "bbr"].contains(&congestion)
                && ["native", "quic"].contains(&relay)
                && !disable_sni
                && !reduce_rtt;

            if can_legacy {
                let mut out = json!({
                    "type": "tuic",
                    "server": host,
                    "server_port": port,
                    "uuid": user,
                    "password": password,
                    "congestion_control": congestion,
                    "udp_relay_mode": relay,
                    "connect_timeout": "10s"
                });
                if tls_legacy(&mut out, &q, true)? {
                    return Ok(out);
                }
            }

            let mut proxy = Map::new();
            proxy.insert("name".into(), json!("account-node"));
            proxy.insert("type".into(), json!("tuic"));
            proxy.insert("server".into(), json!(host));
            proxy.insert("port".into(), json!(port));
            if !password.is_empty() {
                proxy.insert("uuid".into(), json!(user));
                proxy.insert("password".into(), json!(password));
            } else {
                proxy.insert("token".into(), json!(user));
            }
            proxy.insert("congestion-controller".into(), json!(congestion));
            proxy.insert("udp-relay-mode".into(), json!(relay));
            if disable_sni {
                proxy.insert("disable-sni".into(), json!(true));
            }
            if reduce_rtt {
                proxy.insert("reduce-rtt".into(), json!(true));
            }
            apply_tls_mihomo(&mut proxy, &q, "tuic", true)?;
            Ok(mihomo_envelope(proxy))
        }
        _ => Err(UNSUPPORTED.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tolerates_unknown_query_params_duplicates_valueless_flags_and_literal_percent() {
        let pbk = general_purpose::URL_SAFE_NO_PAD.encode([7u8; 32]);
        let link = format!(
            "vless://00000000-0000-4000-8000-000000000001@example.invalid:443\
             ?encryption=none&flow=xtls-rprx-vision&security=reality&sni=old.invalid&sni=new.invalid\
             &fp=chrome&pbk={pbk}&sid=01ab&spx=%2F&headerType=none&mode=auto&authority=foo\
             &fast-open&tfo&udp=1&extra=ignored#HK 50% 0.5x"
        );
        let parsed = parse_node_link(&link).unwrap();
        assert_eq!(parsed["type"], "vless");
        assert_eq!(parsed["tls"]["server_name"], "new.invalid");
        assert_eq!(parsed["tls"]["reality"]["short_id"], "01ab");
        assert_eq!(extract_link_name(&link).as_deref(), Some("HK 50% 0.5x"));
    }

    #[test]
    fn ignores_leftover_cross_transport_and_tls_none_params() {
        let link = "vless://00000000-0000-4000-8000-000000000001@example.invalid:80\
                    ?security=none&sni=leftover.invalid&fp=chrome&type=tcp&path=&host=&serviceName=&flow=null#Plain";
        let parsed = parse_node_link(link).unwrap();
        assert_eq!(parsed["type"], "vless");
        assert!(parsed.get("tls").is_none());
        assert!(parsed.get("transport").is_none());
        assert!(parsed.get("flow").is_none());

        let ws_link = "trojan://secretpass@example.invalid:443?type=ws&path=/ws&host=ws.invalid&serviceName=unused&pbk=ignored#WS";
        let ws = parse_node_link(ws_link).unwrap();
        assert_eq!(ws["type"], "trojan");
        assert_eq!(ws["transport"]["type"], "ws");
        assert_eq!(ws["transport"]["path"], "/ws");
    }

    #[test]
    fn supports_h2_httpupgrade_and_xhttp_transports() {
        let h2_link = "vless://00000000-0000-4000-8000-000000000001@example.invalid:443?security=tls&type=h2&path=/h2&host=cdn.invalid#H2";
        let h2 = parse_node_link(h2_link).unwrap();
        assert_eq!(h2["type"], "mihomo");
        assert_eq!(h2["proxy"]["network"], "h2");
        assert_eq!(h2["proxy"]["h2-opts"]["path"], "/h2");

        let xhttp_link = "vless://00000000-0000-4000-8000-000000000001@example.invalid:443?security=tls&type=xhttp&path=/xh&mode=packet-up#XH";
        let xh = parse_node_link(xhttp_link).unwrap();
        assert_eq!(xh["type"], "mihomo");
        assert_eq!(xh["proxy"]["network"], "xhttp");
        assert_eq!(xh["proxy"]["xhttp-opts"]["mode"], "packet-up");
    }

    #[test]
    fn supports_legacy_full_base64_ss_sip002_plugins_and_broader_ciphers() {
        let legacy_b64 = general_purpose::STANDARD.encode("aes-256-cfb:secret@example.invalid:8388");
        let legacy = parse_node_link(&format!("ss://{legacy_b64}#Legacy 100%")).unwrap();
        assert_eq!(legacy["type"], "mihomo");
        assert_eq!(legacy["proxy"]["type"], "ss");
        assert_eq!(legacy["proxy"]["cipher"], "aes-256-cfb");
        assert_eq!(legacy["proxy"]["port"], 8388);

        let user_b64 = general_purpose::URL_SAFE_NO_PAD.encode("aes-256-gcm:secret");
        let plugin_link = format!(
            "ss://{user_b64}@example.invalid:8388?plugin=obfs-local%3Bobfs%3Dhttp%3Bobfs-host%3Dcdn.invalid#Plugin"
        );
        let with_plugin = parse_node_link(&plugin_link).unwrap();
        assert_eq!(with_plugin["type"], "mihomo");
        assert_eq!(with_plugin["proxy"]["plugin"], "obfs");
        assert_eq!(with_plugin["proxy"]["plugin-opts"]["mode"], "http");
        assert_eq!(with_plugin["proxy"]["plugin-opts"]["host"], "cdn.invalid");
    }

    #[test]
    fn supports_tolerant_vmess_with_extra_keys_nonzero_aid_and_string_port() {
        let payload = json!({
            "v": 2,
            "ps": "VMess 50% Node",
            "add": "example.invalid",
            "port": "443",
            "id": "non-standard-uuid-1234",
            "aid": "64",
            "scy": "auto",
            "net": "ws",
            "type": "http",
            "host": "ws.invalid",
            "path": "/vm",
            "tls": "tls",
            "sni": "ws.invalid",
            "fingerprint": "chrome",
            "allowInsecure": true,
            "customPanelField": "ignored"
        });
        let link = format!(
            "vmess://{}",
            general_purpose::STANDARD.encode(payload.to_string())
        );
        let parsed = parse_node_link(&link).unwrap();
        assert_eq!(parsed["type"], "mihomo");
        assert_eq!(parsed["proxy"]["type"], "vmess");
        assert_eq!(parsed["proxy"]["alterId"], 64);
        assert_eq!(parsed["proxy"]["port"], 443);
        assert_eq!(parsed["proxy"]["skip-cert-verify"], true);
        assert_eq!(parsed["proxy"]["client-fingerprint"], "chrome");
        assert_eq!(extract_link_name(&link).as_deref(), Some("VMess 50% Node"));
    }

    #[test]
    fn supports_anytls_hysteria_hysteria2_mport_ssr_socks_and_http() {
        let any = parse_node_link(
            "anytls://secret@example.invalid:443?sni=any.invalid&insecure=1&alpn=h2,http/1.1&fp=safari#AnyTLS",
        )
        .unwrap();
        assert_eq!(any["type"], "mihomo");
        assert_eq!(any["proxy"]["type"], "anytls");
        assert_eq!(any["proxy"]["sni"], "any.invalid");
        assert_eq!(any["proxy"]["skip-cert-verify"], true);

        let hy2 = parse_node_link(
            "hy2://secret@example.invalid:443?mport=20000-30000&sni=hy2.invalid&insecure=1#Hy2Hop",
        )
        .unwrap();
        assert_eq!(hy2["type"], "mihomo");
        assert_eq!(hy2["proxy"]["type"], "hysteria2");
        assert_eq!(hy2["proxy"]["ports"], "20000-30000");

        let hy1 = parse_node_link(
            "hysteria://example.invalid:443?protocol=udp&auth=tok&peer=hy1.invalid&upmbps=50&downmbps=100&alpn=h3#Hy1",
        )
        .unwrap();
        assert_eq!(hy1["type"], "mihomo");
        assert_eq!(hy1["proxy"]["type"], "hysteria");
        assert_eq!(hy1["proxy"]["auth-str"], "tok");

        let ssr_pass = general_purpose::URL_SAFE_NO_PAD.encode("secret");
        let ssr_rem = general_purpose::URL_SAFE_NO_PAD.encode("SSR Node");
        let ssr_raw = format!(
            "example.invalid:8388:origin:aes-256-cfb:plain:{ssr_pass}/?remarks={ssr_rem}"
        );
        let ssr_link = format!("ssr://{}", general_purpose::URL_SAFE_NO_PAD.encode(ssr_raw));
        let ssr_out = parse_node_link(&ssr_link).unwrap();
        assert_eq!(ssr_out["type"], "mihomo");
        assert_eq!(ssr_out["proxy"]["type"], "ssr");
        assert_eq!(extract_link_name(&ssr_link).as_deref(), Some("SSR Node"));

        let s5 = parse_node_link("socks5://user:pass@example.invalid:1080#S5").unwrap();
        assert_eq!(s5["type"], "socks");
        assert_eq!(s5["version"], "5");
        assert_eq!(s5["server_port"], 1080);

        let http = parse_node_link("https://user:pass@example.invalid:8443#HTTPS").unwrap();
        assert_eq!(http["type"], "http");
        assert_eq!(http["tls"]["enabled"], true);
        assert_eq!(http["server_port"], 8443);
    }
}
