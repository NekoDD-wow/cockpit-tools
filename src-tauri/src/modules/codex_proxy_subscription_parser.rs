//! Bounded, local-only subscription conversion. Never log input, outbounds or parser errors.
//! Format references: https://wiki.metacubex.one/en/config/proxies/ and /proxy-groups/;
//! Clash parameters stay native; only URI/legacy snapshots use the compatibility converter.
use super::codex_proxy_node_parser::{
    decode_percent_tolerant, extract_link_name, parse_node_link,
};
use super::codex_proxy_yaml_preprocess::{self as yaml_pre, MAX_PROFILE_BYTES};
use base64::{engine::general_purpose, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use url::Url;

#[path = "codex_proxy_subscription_diagnostics.rs"]
mod diagnostics;
#[path = "codex_proxy_native_profile.rs"]
pub(crate) mod native;
pub(super) use diagnostics::{group_issues, reachable_nodes, GroupIssue};

const INVALID: &str = "SUBSCRIPTION_INVALID";
const UNSUPPORTED: &str = "PROXY_UNSUPPORTED_OPTION";
pub(super) const MAX_BYTES: usize = MAX_PROFILE_BYTES;
const MAX_ITEMS: usize = 8192;
type Result<T> = std::result::Result<T, String>;

// These types contain secrets and must only be stored through encrypted storage.
// Deliberately no Debug; IPC callers must return their own redacted DTOs.
#[derive(Clone, Serialize, Deserialize)]
pub struct ParsedCatalog {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<native::NativeProfile>,
    pub nodes: Vec<ParsedNode>,
    pub groups: Vec<ParsedGroup>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct ParsedNode {
    pub id: String,
    pub name: String,
    pub protocol: String,
    pub outbound: Option<Value>,
    pub error: Option<String>,
}
/// A dependency is part of a node's connection, not an alternative exit.
pub(crate) fn dialer(node: &ParsedNode) -> Option<&str> {
    node.outbound
        .as_ref()?
        .get("proxy")?
        .get("dialer-proxy")?
        .as_str()
        .filter(|s| !s.is_empty())
}
#[derive(Clone, Serialize, Deserialize)]
pub struct ParsedGroup {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub members: Vec<String>,
    pub url: Option<String>,
    pub interval: Option<u64>,
    pub tolerance: Option<u16>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<Value>,
}

/// Result of tolerant subscription parsing including non-fatal warnings and skipped counts.
pub struct ParseWithWarnings {
    pub catalog: ParsedCatalog,
    pub warnings: Vec<String>,
    pub skipped_count: usize,
}

fn id(kind: &str, value: &str) -> String {
    format!("{:x}", Sha256::digest(format!("{kind}:{value}")))[..24].into()
}
fn b64(s: &str) -> Result<Vec<u8>> {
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

/// Relaxed display name validator: preserves `!`, emojis, `|`, `:`, `%`, and
/// SMP Unicode (e.g. `𝑭𝑰𝑵𝑨𝑳`, `🇭🇰 HK | 50% | !VIP:01`), rejecting only empty
/// strings, control characters, and raw credential patterns. Safely truncates
/// overlong UTF-8 names on a char boundary so binding `short_text` (<= 256 B)
/// always succeeds even after deduplication suffixes like ` (2)`.
fn name(s: &str) -> Result<String> {
    let s = s.trim();
    if s.is_empty()
        || s.chars().any(char::is_control)
        || s.contains("://")
        || s.contains("token=")
        || s.contains("password=")
    {
        return Err(INVALID.into());
    }
    if s.len() <= 240 {
        return Ok(s.into());
    }
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > 240 {
            break;
        }
        end = next;
    }
    let truncated = s[..end].trim();
    if truncated.is_empty() {
        return Err(INVALID.into());
    }
    Ok(truncated.into())
}

fn text<'a>(m: &'a Map<String, Value>, k: &str) -> Result<&'a str> {
    let s = m.get(k).and_then(Value::as_str).ok_or(INVALID)?;
    if s.len() > 8192 || s.chars().any(char::is_control) {
        return Err(INVALID.into());
    }
    Ok(s)
}
fn optional<'a>(m: &'a Map<String, Value>, k: &str) -> Result<Option<&'a str>> {
    match m.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => text(m, k).map(Some),
    }
}
fn flag(m: &Map<String, Value>, k: &str, default: bool) -> Result<bool> {
    match m.get(k) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v.as_bool().ok_or_else(|| INVALID.into()),
    }
}
fn decoded(s: &str) -> Result<String> {
    let s = decode_percent_tolerant(s);
    if s.chars().any(char::is_control) {
        return Err(INVALID.into());
    }
    Ok(s)
}
fn direct(input: &str) -> Result<Value> {
    let normalized = super::codex_account_proxy::normalize_direct_proxy(input)?;
    let u = Url::parse(&normalized).map_err(|_| INVALID)?;
    let mut out = json!({
        "type": if u.scheme().starts_with("socks") { "socks" } else { "http" },
        "server": u.host_str().ok_or(INVALID)?.trim_matches(['[', ']']),
        "server_port": u.port_or_known_default().ok_or(INVALID)?,
        "connect_timeout": "10s"
    });
    if u.scheme().starts_with("socks") {
        out["version"] = json!("5");
    }
    if u.scheme() == "https" {
        out["tls"] = json!({"enabled": true});
    }
    if !u.username().is_empty() {
        out["username"] = json!(decoded(u.username())?);
    }
    if let Some(p) = u.password() {
        out["password"] = json!(decoded(p)?);
    }
    Ok(out)
}
fn native_link_fallback(link: &str, error: String) -> Result<Value> {
    if error != "PROXY_UNSUPPORTED_OPTION" {
        let Some((scheme, body)) = link.split_once("://") else {
            return Err(error);
        };
        let payload = body.split_once('#').map(|(a, _)| a).unwrap_or(body);
        if scheme.eq_ignore_ascii_case("vmess") && !payload.contains('@') && b64(payload).is_err() {
            return Err(error);
        }
    }
    native::links::candidate(link).ok_or(error)
}

fn link_outbound(link: &str) -> Result<Value> {
    if link.split_once("://").is_some_and(|(scheme, _)| {
        ["http", "https", "socks5", "socks5h"]
            .iter()
            .any(|s| scheme.eq_ignore_ascii_case(s))
    }) {
        direct(link).or_else(|_| parse_node_link(link))
    } else {
        parse_node_link(link).or_else(|error| native_link_fallback(link, error))
    }
}
fn outbound_protocol(outbound: &Value) -> &str {
    if outbound["type"] == "mihomo" {
        outbound["proxy"]["type"].as_str().unwrap_or("unsupported")
    } else {
        outbound["type"].as_str().unwrap_or("unsupported")
    }
}
fn link_name(link: &str, index: usize) -> String {
    extract_link_name(link)
        .and_then(|s| name(&s).ok())
        .unwrap_or_else(|| format!("#{}", index + 1))
}

fn strip_line_markup(raw: &str) -> &str {
    let mut value = raw.trim();
    if let Some(rest) = value.strip_prefix("- ") {
        value = rest.trim();
    }
    if let Some(rest) = value.strip_suffix(',') {
        value = rest.trim();
    }
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        if (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')
        {
            value = value[1..value.len() - 1].trim();
        }
    }
    value
}

fn has_uri_scheme(line: &str) -> bool {
    line.split_once("://").is_some_and(|(scheme, _)| {
        !scheme.is_empty()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.')
    })
}

/// Per-line tolerant URI parser: skips comments, blank lines, info banners, and
/// malformed/unsupported individual lines cleanly (collecting non-fatal warnings)
/// instead of failing the entire subscription on a single bad line.
fn links(input: &str) -> Result<ParseWithWarnings> {
    let mut nodes = Vec::new();
    let mut names = HashSet::new();
    let mut warnings = Vec::new();
    let mut skipped_count: usize = 0;

    for (line_idx, raw_line) in input.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
            continue;
        }
        let link = strip_line_markup(trimmed);
        if link.is_empty() || link.starts_with('#') {
            continue;
        }
        if !has_uri_scheme(link) || link.len() > 8192 {
            skipped_count += 1;
            if warnings.len() < 32 {
                warnings.push(format!("LINE_{}_SKIPPED_NON_URI", line_idx + 1));
            }
            continue;
        }
        if nodes.len() >= MAX_ITEMS {
            skipped_count += 1;
            if warnings.len() < 32 {
                warnings.push("SUBSCRIPTION_ITEM_LIMIT_TRUNCATED".into());
            }
            break;
        }
        match link_outbound(link) {
            Ok(outbound) => {
                let base = link_name(link, nodes.len());
                let mut node_name = base.clone();
                let mut suffix = 2usize;
                while super::codex_proxy_catalog_binding::is_builtin_name(&node_name)
                    || !names.insert(node_name.clone())
                {
                    node_name = format!("{base} ({suffix})");
                    suffix += 1;
                }
                let protocol = outbound_protocol(&outbound).to_owned();
                let stable_name = if node_name != format!("#{}", nodes.len() + 1) {
                    node_name.clone()
                } else {
                    link.to_owned()
                };
                nodes.push(ParsedNode {
                    id: id("node", &stable_name),
                    name: node_name,
                    protocol,
                    error: None,
                    outbound: Some(outbound),
                });
            }
            Err(_) => {
                skipped_count += 1;
                if warnings.len() < 32 {
                    warnings.push(format!("LINE_{}_SKIPPED_INVALID_LINK", line_idx + 1));
                }
            }
        }
    }

    if nodes.is_empty() {
        return Err(INVALID.into());
    }

    let mut catalog = ParsedCatalog {
        native: None,
        nodes,
        groups: vec![],
    };
    validate(&mut catalog)?;
    Ok(ParseWithWarnings {
        catalog,
        warnings,
        skipped_count,
    })
}

/// Imports nodes/groups and materialized providers. Global DNS/rules/scripts never execute.
pub fn parse(input: &str) -> Result<ParsedCatalog> {
    parse_with_warnings(input).map(|r| r.catalog)
}

/// Tolerant subscription parser that also returns non-fatal warnings and skipped counts.
pub fn parse_with_warnings(input: &str) -> Result<ParseWithWarnings> {
    if input.len() > MAX_BYTES {
        return Err("SUBSCRIPTION_TOO_LARGE".into());
    }
    let input = input.trim_start_matches('\u{feff}').trim();
    if input.is_empty() {
        return Err(INVALID.into());
    }

    // 1. If the content clearly looks like a YAML/JSON Clash profile, parse via tolerant YAML preprocessor.
    if yaml_pre::looks_like_yaml_profile(input) {
        return parse_yaml_subscription(input);
    }

    // 2. If any non-comment line starts with a URI scheme (or has YAML-list-wrapped URI lines),
    //    parse tolerantly line-by-line (skipping banners/bad lines cleanly).
    let has_any_uri = input
        .lines()
        .map(strip_line_markup)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .any(has_uri_scheme);
    if has_any_uri {
        return links(input);
    }

    // 3. Base64-encoded subscription (standard or URL-safe, optionally line-wrapped).
    if input
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"+/=_-\r\n \t".contains(&b))
    {
        let compact: String = input.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        if let Ok(decoded_bytes) = b64(&compact) {
            if let Ok(decoded_text) = String::from_utf8(decoded_bytes) {
                let decoded_trimmed = decoded_text.trim_start_matches('\u{feff}').trim();
                if yaml_pre::looks_like_yaml_profile(decoded_trimmed) {
                    return parse_yaml_subscription(decoded_trimmed);
                }
                return links(decoded_trimmed);
            }
        }
    }

    // 4. Fallback: attempt YAML parse (e.g. minimal YAML without standard top-level markers).
    parse_yaml_subscription(input)
}

fn parse_yaml_subscription(input: &str) -> Result<ParseWithWarnings> {
    let value = yaml_document(input)?;
    let raw_root = value.as_object().ok_or(INVALID)?;
    // Case-insensitive top-level key lookup
    let mut root = Map::with_capacity(raw_root.len());
    for (k, v) in raw_root {
        root.insert(k.to_ascii_lowercase(), v.clone());
    }

    let empty = Vec::new();
    let proxies = match root.get("proxies") {
        None | Some(Value::Null) => &empty,
        Some(v) => v.as_array().ok_or(INVALID)?,
    };
    let groups = match root.get("proxy-groups") {
        None | Some(Value::Null) => &empty,
        Some(v) => v.as_array().ok_or(INVALID)?,
    };
    if proxies.len() + groups.len() > MAX_ITEMS || proxies.is_empty() {
        return Err(INVALID.into());
    }

    let mut nodes = Vec::new();
    let mut warnings = Vec::new();
    let mut skipped_count: usize = 0;

    for (idx, proxy) in proxies.iter().enumerate() {
        let Some(m) = proxy.as_object() else {
            skipped_count += 1;
            if warnings.len() < 32 {
                warnings.push(format!("PROXY_{}_SKIPPED_NOT_OBJECT", idx + 1));
            }
            continue;
        };
        let raw_name = m
            .get("name")
            .and_then(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .unwrap_or_default();
        let Ok(node_name) = name(&raw_name) else {
            skipped_count += 1;
            if warnings.len() < 32 {
                warnings.push(format!("PROXY_{}_SKIPPED_INVALID_NAME", idx + 1));
            }
            continue;
        };
        let Some(raw_protocol) = m.get("type").and_then(Value::as_str) else {
            skipped_count += 1;
            if warnings.len() < 32 {
                warnings.push(format!("PROXY_{}_SKIPPED_MISSING_TYPE", idx + 1));
            }
            continue;
        };
        let protocol = raw_protocol.trim().to_ascii_lowercase();
        let result = clash_node(m);
        let error = result.as_ref().err().map(|e| safe_node_error(e));
        nodes.push(ParsedNode {
            id: id("node", &node_name),
            name: node_name,
            protocol: if super::codex_proxy_catalog_binding::native_protocol(&protocol) {
                protocol
            } else {
                "unsupported".into()
            },
            error,
            outbound: result.ok(),
        });
    }

    if nodes.is_empty() {
        return Err(INVALID.into());
    }

    // Deduplicate node names BEFORE group resolution only when needed, while preserving
    // original first-occurrence names so groups referencing them stay intact.
    deduplicate_node_names(&mut nodes);

    let node_names: Vec<_> = nodes.iter().map(|n| n.name.clone()).collect();
    let has_providers = root
        .get("proxy-providers")
        .is_some_and(|p| p.as_object().is_none_or(|m| !m.is_empty()));
    let mut parsed_groups = Vec::new();
    for (idx, g) in groups.iter().enumerate() {
        match clash_group(g, &node_names, has_providers) {
            Ok(group) => parsed_groups.push(group),
            Err(_) => {
                skipped_count += 1;
                if warnings.len() < 32 {
                    warnings.push(format!("GROUP_{}_SKIPPED_INVALID", idx + 1));
                }
            }
        }
    }
    let mut catalog = ParsedCatalog {
        native: None,
        nodes,
        groups: parsed_groups,
    };
    validate(&mut catalog)?;
    Ok(ParseWithWarnings {
        catalog,
        warnings,
        skipped_count,
    })
}

pub(crate) fn yaml_document(input: &str) -> Result<Value> {
    if input.len() > MAX_BYTES {
        return Err("SUBSCRIPTION_TOO_LARGE".into());
    }
    yaml_pre::parse_yaml_to_json(input).map_err(|e| {
        if e == "CATALOG_LIMIT" {
            "SUBSCRIPTION_TOO_LARGE".into()
        } else {
            INVALID.into()
        }
    })
}

// Never pass through arbitrary lower-level errors or subscription values to IPC.
fn safe_node_error(error: &str) -> String {
    match error {
        INVALID
        | "PROXY_TLS_INSECURE"
        | "PROXY_TRANSPORT_UNSUPPORTED"
        | "PROXY_ECH_UNSUPPORTED"
        | "SUBSCRIPTION_GROUP_CYCLE"
        | "SUBSCRIPTION_GROUP_MEMBER_MISSING"
        | "SUBSCRIPTION_GROUP_MEMBER_UNSUPPORTED" => error.into(),
        _ => UNSUPPORTED.into(),
    }
}

fn clash_node(m: &Map<String, Value>) -> Result<Value> {
    let mut cleaned = m.clone();
    // Normalize protocol type to lowercase.
    if let Some(kind) = cleaned.get("type").and_then(Value::as_str) {
        let lower = kind.trim().to_ascii_lowercase();
        cleaned.insert("type".into(), Value::String(lower));
    }
    // Coerce numeric string `port` to integer if valid u16.
    if let Some(port_str) = cleaned.get("port").and_then(Value::as_str) {
        if let Ok(port_num) = port_str.trim().parse::<u16>() {
            cleaned.insert("port".into(), json!(port_num));
        }
    }
    // Strip null optional fields frequently emitted by airport panels (e.g. `flow: null`, `up: null`, `down: null`).
    for nullable_key in ["flow", "up", "down", "sni", "servername", "client-fingerprint"] {
        if cleaned.get(nullable_key).is_some_and(Value::is_null) {
            cleaned.remove(nullable_key);
        }
    }

    let mut proxy = Value::Object(cleaned);
    let kind = proxy["type"].as_str().unwrap_or("");
    let alias = match kind {
        "vmess" | "vless" => Some(("sni", "servername")),
        "trojan" => Some(("servername", "sni")),
        _ => None,
    };
    if let Some((from, to)) = alias {
        if let Some(value) = proxy.get(from).cloned() {
            if proxy.get(to).is_none() {
                proxy[to] = value;
            }
        }
    }
    // Preserve subscription aliases; an explicit native field takes precedence.
    // Fill missing native fields for compatibility without rejecting template metadata.
    if let Some(mport) = proxy.get("mport").cloned() {
        if proxy.get("ports").is_none() && !mport.is_null() {
            proxy["ports"] = mport;
        }
    }
    super::codex_proxy_catalog_binding::validate_native_proxy(&proxy)?;
    Ok(json!({"type": "mihomo", "proxy": proxy}))
}

/// Recheck retained definitions against current capabilities. Node-declared TLS
/// exceptions are accepted automatically; missing definitions still need a refresh.
pub(super) fn revalidate_retained_nodes(catalog: &mut ParsedCatalog) {
    if catalog.native.is_some() {
        return;
    }
    for node in &mut catalog.nodes {
        let Some(outbound) = node.outbound.as_ref() else {
            continue;
        };
        let result = if native::valid_reference(outbound) {
            Ok(outbound.clone())
        } else if outbound["type"] == "mihomo" {
            outbound["proxy"]
                .as_object()
                .ok_or_else(|| INVALID.to_owned())
                .and_then(clash_node)
        } else {
            super::codex_proxy_catalog_binding::runtime_parts(outbound.clone()).and_then(
                |(nodes, groups)| {
                    if nodes.len() != 1 || !groups.is_empty() {
                        Err(UNSUPPORTED.into())
                    } else {
                        Ok(outbound.clone())
                    }
                },
            )
        };
        match result {
            Ok(current) => {
                node.error = None;
                if current["type"] == "mihomo" {
                    node.protocol = current["proxy"]["type"]
                        .as_str()
                        .unwrap_or("unsupported")
                        .to_owned();
                }
                node.outbound = Some(current);
            }
            Err(error) => node.error = Some(safe_node_error(&error)),
        }
    }
}

fn clash_group(value: &Value, node_names: &[String], has_providers: bool) -> Result<ParsedGroup> {
    let m = value.as_object().ok_or(INVALID)?;
    let group_name = name(text(m, "name")?)?;
    let kind = text(m, "type")?;
    let mut group = ParsedGroup {
        id: id("group", &group_name),
        name: group_name,
        kind: kind.into(),
        members: vec![],
        url: None,
        interval: None,
        tolerance: None,
        error: None,
        native: None,
    };
    let result = (|| -> Result<()> {
        // Keep members visible even when the strategy/options cannot be faithfully executed.
        if let Some(members) = m.get("proxies") {
            let members = members.as_array().ok_or(INVALID)?;
            if members.len() > MAX_ITEMS {
                return Err(INVALID.into());
            }
            group.members = members
                .iter()
                .map(|m| name(m.as_str().ok_or(INVALID)?))
                .collect::<Result<_>>()?;
        }
        if !matches!(kind, "select" | "url-test" | "fallback" | "load-balance") {
            return Err("SUBSCRIPTION_GROUP_STRATEGY".into());
        }
        if m.contains_key("use") || flag(m, "include-all-providers", false)? {
            return Err("SUBSCRIPTION_PROVIDER_UNSUPPORTED".into());
        }
        super::codex_proxy_catalog_binding::validate_native_group(value, false)
            .map_err(|_| "SUBSCRIPTION_GROUP_OPTIONS")?;
        let include_all = flag(m, "include-all", false)?;
        let include_proxies = flag(m, "include-all-proxies", false)?;
        if include_all && has_providers {
            return Err("SUBSCRIPTION_PROVIDER_UNSUPPORTED".into());
        }
        if include_all || include_proxies {
            let mut all = node_names.to_vec();
            all.sort();
            for name in all {
                if !group.members.contains(&name) {
                    group.members.push(name);
                }
            }
        }
        if group.members.is_empty() {
            return Err(UNSUPPORTED.into());
        }
        flag(m, "hidden", false)?;
        if let Some(raw) = optional(m, "url")? {
            let url = Url::parse(raw).map_err(|_| INVALID)?;
            if !matches!(url.scheme(), "http" | "https")
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
                || url.host_str().is_none()
            {
                return Err(UNSUPPORTED.into());
            }
            group.url = Some(url.into());
        }
        if let Some(interval) = m.get("interval").filter(|v| !v.is_null()) {
            group.interval = Some(
                interval
                    .as_u64()
                    .filter(|v| (0..=86400).contains(v))
                    .ok_or(UNSUPPORTED)?,
            );
        }
        if let Some(tolerance) = m.get("tolerance").filter(|v| !v.is_null()) {
            group.tolerance =
                Some(u16::try_from(tolerance.as_u64().ok_or(INVALID)?).map_err(|_| INVALID)?);
        }
        let mut native = value.clone();
        for key in [
            "include-all",
            "include-all-proxies",
            "include-all-providers",
            "interrupt-exist-connections",
            "enable",
            "filter",
            "exclude-filter",
            "exclude-type",
        ] {
            native.as_object_mut().ok_or(INVALID)?.remove(key);
        }
        native["proxies"] = json!(group.members);
        group.native = Some(native);
        Ok(())
    })();
    group.error = result.err();
    // Avoid displaying arbitrary attacker-supplied protocol text.
    if !["select", "url-test", "fallback", "load-balance", "relay"].contains(&kind) {
        group.kind = "unsupported".into();
    }
    Ok(group)
}

fn deduplicate_node_names(nodes: &mut [ParsedNode]) {
    let mut seen = HashSet::with_capacity(nodes.len());
    for node in nodes.iter_mut() {
        if seen.insert(node.name.clone()) {
            continue;
        }
        let base = node.name.clone();
        let mut suffix = 2usize;
        loop {
            let candidate = format!("{base} ({suffix})");
            if seen.insert(candidate.clone()) {
                node.name = candidate;
                node.id = id("node", &node.name);
                break;
            }
            suffix += 1;
        }
    }
}

fn deduplicate_catalog_names(catalog: &mut ParsedCatalog) {
    let mut seen = HashSet::with_capacity(catalog.nodes.len() + catalog.groups.len());
    for node in &mut catalog.nodes {
        if seen.insert(node.name.clone()) {
            continue;
        }
        let base = node.name.clone();
        let mut suffix = 2usize;
        loop {
            let candidate = format!("{base} ({suffix})");
            if seen.insert(candidate.clone()) {
                node.name = candidate;
                node.id = id("node", &node.name);
                break;
            }
            suffix += 1;
        }
    }
    for group in &mut catalog.groups {
        if seen.insert(group.name.clone()) {
            continue;
        }
        let base = group.name.clone();
        let mut suffix = 2usize;
        loop {
            let candidate = format!("{base} ({suffix})");
            if seen.insert(candidate.clone()) {
                group.name = candidate;
                group.id = id("group", &group.name);
                if let Some(obj) = group.native.as_mut().and_then(Value::as_object_mut) {
                    obj.insert("name".into(), json!(group.name));
                }
                break;
            }
            suffix += 1;
        }
    }
}

pub(super) fn validate(catalog: &mut ParsedCatalog) -> Result<()> {
    if let Some(profile) = &catalog.native {
        return profile.validate();
    }
    // Auto-deduplicate duplicate node/group names (`Name (2)`, `Name (3)`) cleanly
    // instead of failing the entire import with `SUBSCRIPTION_DUPLICATE_NAME`.
    deduplicate_catalog_names(catalog);

    // Availability is derived from the current capabilities.
    // Recompute it for persisted catalogs; keep actual parse/option failures.
    for group in &mut catalog.groups {
        if group
            .error
            .as_deref()
            .is_some_and(diagnostics::derived_group_error)
        {
            group.error = None;
        }
        if super::codex_proxy_catalog_binding::is_builtin_name(&group.name) {
            group.error = Some("SUBSCRIPTION_GROUP_OPTIONS".into());
        }
    }
    for node in &mut catalog.nodes {
        // Keep legacy entries visible instead of invalidating the whole store.
        // A subscription entry cannot shadow an engine built-in.
        if super::codex_proxy_catalog_binding::is_builtin_name(&node.name) {
            node.error = Some(UNSUPPORTED.into());
        }
    }
    diagnostics::validate_dialers(catalog);
    let nodes: HashMap<_, _> = catalog
        .nodes
        .iter()
        .map(|n| (n.name.as_str(), n.error.is_none() && n.outbound.is_some()))
        .collect();
    let groups: HashMap<_, _> = catalog
        .groups
        .iter()
        .enumerate()
        .map(|(i, g)| (g.name.as_str(), i))
        .collect();
    // Least fixed point handles nested selectors with usable exits without
    // letting cycles alone become valid. OR for manual choices; AND for
    // URLTest, which must never silently lose an unsupported candidate.
    let mut available = vec![false; catalog.groups.len()];
    for _ in 0..32 {
        let previous = available.clone();
        for (i, group) in catalog.groups.iter().enumerate() {
            if previous[i] || group.error.is_some() || group.members.is_empty() {
                continue;
            }
            let supported = |member: &String| {
                if super::codex_proxy_catalog_binding::is_builtin_name(member) {
                    return super::codex_proxy_catalog_binding::is_blocking_builtin(member);
                }
                nodes.get(member.as_str()).copied().unwrap_or_else(|| {
                    groups
                        .get(member.as_str())
                        .is_some_and(|index| previous[*index])
                })
            };
            available[i] = if group.kind == "select" {
                group.members.iter().any(supported)
            } else {
                group.members.iter().all(supported)
            };
        }
        if available == previous {
            break;
        }
    }
    let issues = group_issues(catalog);
    let invalid = available
        .iter()
        .enumerate()
        .filter_map(|(i, valid)| (!valid).then_some(i));
    for i in invalid {
        if catalog.groups[i].error.is_none() {
            let reasons = &issues[i];
            let error = if reasons
                .iter()
                .any(|issue| issue.error == "SUBSCRIPTION_GROUP_CYCLE")
            {
                "SUBSCRIPTION_GROUP_CYCLE"
            } else if reasons
                .iter()
                .any(|issue| issue.error == "SUBSCRIPTION_GROUP_MEMBER_MISSING")
            {
                "SUBSCRIPTION_GROUP_MEMBER_MISSING"
            } else if !reasons.is_empty()
                && reasons
                    .iter()
                    .all(|issue| issue.error == "PROXY_TLS_INSECURE")
            {
                "PROXY_TLS_INSECURE"
            } else {
                "SUBSCRIPTION_GROUP_MEMBER_UNSUPPORTED"
            };
            catalog.groups[i].error = Some(error.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_line_tolerant_parsing_skips_banners_and_bad_lines_and_deduplicates_names() {
        let body = "\
# Subscription comment\n\
STATUS: Active 100GB\n\
vless://00000000-0000-4000-8000-000000000001@example.invalid:443?security=tls&sni=a.invalid#🇭🇰 HK | 50% | !VIP:01\n\
vmess://not-valid-base64!!!\n\
anytls://secret@example.invalid:443?sni=b.invalid#🇭🇰 HK | 50% | !VIP:01\n\
";
        let res = parse_with_warnings(body).unwrap();
        assert_eq!(res.catalog.nodes.len(), 2);
        assert_eq!(res.skipped_count, 2);
        assert_eq!(res.warnings.len(), 2);
        assert_eq!(res.catalog.nodes[0].name, "🇭🇰 HK | 50% | !VIP:01");
        assert_eq!(res.catalog.nodes[1].name, "🇭🇰 HK | 50% | !VIP:01 (2)");
        assert_eq!(res.catalog.nodes[1].protocol, "anytls");
    }

    #[test]
    fn yaml_subscription_supports_anchors_merges_bang_names_and_null_fields() {
        let yaml = r#"
# Header comment
BASE_VLESS: &BASE_VLESS { type: vless, server: example.invalid, port: 443, uuid: 00000000-0000-4000-8000-000000000001, flow: null }
proxies:
  - { name: "🇭🇰 !Fast | Node:01 50%", <<: *BASE_VLESS }
  - { name: "🇭🇰 !Fast | Node:01 50%", type: hysteria2, server: example.invalid, port: "443", password: secret, mport: "20000-30000", up: null, down: null }
proxy-groups:
  - name: "𝑭𝑰𝑵𝑨𝑳"
    type: select
    enable: true
    proxies:
      - "🇭🇰 !Fast | Node:01 50%"
      - "🇭🇰 !Fast | Node:01 50% (2)"
"#;
        let catalog = parse(yaml).unwrap();
        assert_eq!(catalog.nodes.len(), 2);
        assert_eq!(catalog.nodes[0].name, "🇭🇰 !Fast | Node:01 50%");
        assert_eq!(catalog.nodes[1].name, "🇭🇰 !Fast | Node:01 50% (2)");
        assert!(catalog.nodes[0].error.is_none());
        assert!(catalog.nodes[1].error.is_none());
        assert_eq!(catalog.groups.len(), 1);
        assert_eq!(catalog.groups[0].name, "𝑭𝑰𝑵𝑨𝑳");
    }
}
