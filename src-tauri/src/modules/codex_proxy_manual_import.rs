//! Local credential-format recognition and tolerant file/paste preview.
//! Never returns raw input or parser errors.
use super::codex_proxy_subscription_parser::{self as parser, ParsedCatalog, ParsedNode};
use super::codex_proxy_yaml_preprocess::{self as yaml_pre, MAX_PROFILE_BYTES};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
/// Persist only in the encrypted source. Refresh must request the same format.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubscriptionRequest {
    pub user_agent: String,
    pub direct: bool,
    pub proxy: String,
}
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ImportOptions {
    pub subscription: SubscriptionRequest,
    pub resource_directory: String,
    pub rules_name: String,
    pub protocol: String,
    pub fallback_name: String,
    pub format: String,
    pub skip_invalid: bool,
    pub skip_duplicates: bool,
}
impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            subscription: Default::default(),
            resource_directory: String::new(),
            rules_name: "PROFILE".into(),
            fallback_name: "Proxy list".into(),
            protocol: "socks5".into(),
            format: "auto".into(),
            skip_invalid: false,
            skip_duplicates: true,
        }
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewRow {
    pub line: usize,
    pub name: Option<String>,
    pub protocol: Option<String>,
    pub server: Option<String>,
    pub port: Option<u64>,
    /// A share link that still needs the native converter has unknown auth.
    pub authenticated: Option<bool>,
    pub duplicate: bool,
    pub error: Option<String>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportPreview {
    pub native_profile: bool,
    pub pending_providers: usize,
    pub structured: bool,
    pub rows: Vec<PreviewRow>,
    pub valid: usize,
    pub invalid: usize,
    pub duplicates: usize,
}
/// Local file import preview report compatible with `ImportPreview` plus file
/// name suggestion and non-fatal parser warnings/skipped counts.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewReport {
    #[serde(flatten)]
    pub preview: ImportPreview,
    pub suggested_name: Option<String>,
    pub warnings: Vec<String>,
    pub skipped_count: usize,
}
pub struct Prepared {
    pub catalog: ParsedCatalog,
    pub preview: ImportPreview,
}
pub fn fingerprint(node: &ParsedNode) -> Option<String> {
    let outbound = node.outbound.as_ref()?;
    if let Some(id) = outbound["shareId"].as_str() {
        return Some(id.to_owned());
    }
    Some(format!(
        "{:x}",
        Sha256::digest(outbound.to_string().as_bytes())
    ))
}
fn encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}
fn endpoint(value: &str, protocol: &str) -> Option<String> {
    let (host, port) = value.rsplit_once(':')?;
    if host.is_empty()
        || port.is_empty()
        || !port.bytes().all(|c| c.is_ascii_digit())
        || port.parse::<u16>().ok()? == 0
        || host
            .chars()
            .any(|c| c.is_whitespace() || ['@', '/', '?', '#', '\\'].contains(&c))
        || (host.contains(':') && !(host.starts_with('[') && host.ends_with(']')))
    {
        return None;
    }
    let u = url::Url::parse(&format!("{protocol}://{value}")).ok()?;
    if u.host_str().is_none() || !u.username().is_empty() || u.password().is_some() {
        return None;
    }
    Some(format!("{host}:{port}"))
}
fn with_auth(host: &str, auth: &str, protocol: &str) -> Option<String> {
    let host = endpoint(host, protocol)?;
    let (user, password) = auth.split_once(':')?;
    if user.is_empty() {
        return None;
    }
    Some(format!(
        "{protocol}://{}:{}@{host}",
        encode(user),
        encode(password)
    ))
}

/// Strip YAML `- ` list prefix, trailing commas, and matching surrounding quotes
/// while keeping share-links whole (preserving spaces inside `#remark`).
fn strip_pasted_markup(raw: &str) -> String {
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
    value.to_owned()
}

pub fn normalize_line(input: &str, options: &ImportOptions) -> Result<String, String> {
    let cleaned = strip_pasted_markup(input);
    let input = cleaned.as_str();
    if input.is_empty() || input.len() > 8192 || input.chars().any(char::is_control) {
        return Err("IMPORT_INVALID".into());
    }
    if input.contains("://") {
        // Keep share-links whole so spaces in `#remark` are preserved (FlClash pattern).
        return Ok(input.into());
    }
    if !["http", "https", "socks5", "socks5h"].contains(&options.protocol.as_str())
        || !["auto", "host_auth", "auth_at_host", "host_at_auth"].contains(&options.format.as_str())
    {
        return Err("IMPORT_INVALID".into());
    }
    let protocol = &options.protocol;
    let mut candidates = HashSet::new();
    if options.format == "auto" {
        if let Some(host) = endpoint(input, protocol) {
            candidates.insert(format!("{protocol}://{host}"));
        }
    }
    if ["auto", "host_auth"].contains(&options.format.as_str()) {
        let offset = if input.starts_with('[') {
            input.find(']').map(|n| n + 1).unwrap_or(input.len())
        } else {
            0
        };
        if let Some(first) = input[offset..].find(':').map(|n| n + offset) {
            if let Some(second) = input[first + 1..].find(':').map(|n| first + 1 + n) {
                if let Some(url) = with_auth(&input[..second], &input[second + 1..], protocol) {
                    candidates.insert(url);
                }
            }
        }
    }
    for (index, _) in input.match_indices('@') {
        if ["auto", "auth_at_host"].contains(&options.format.as_str()) {
            if let Some(url) = with_auth(&input[index + 1..], &input[..index], protocol) {
                candidates.insert(url);
            }
        }
        if ["auto", "host_at_auth"].contains(&options.format.as_str()) {
            if let Some(url) = with_auth(&input[..index], &input[index + 1..], protocol) {
                candidates.insert(url);
            }
        }
    }
    match candidates.len() {
        1 => Ok(candidates.into_iter().next().unwrap()),
        0 => Err("IMPORT_INVALID".into()),
        _ => Err("IMPORT_AMBIGUOUS".into()),
    }
}
fn display_name(node: &ParsedNode, index: usize) -> String {
    if !node
        .name
        .strip_prefix('#')
        .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
    {
        return node.name.chars().take(80).collect();
    }
    let Some(out) = node.outbound.as_ref() else {
        return format!("Proxy {}", index + 1);
    };
    if parser::native::links::pending(node) {
        return format!("{} #{}", node.protocol.to_uppercase(), index + 1);
    }
    let out = out.get("proxy").unwrap_or(out);
    let host = out["server"].as_str().unwrap_or("");
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.into()
    };
    format!(
        "{} · {}:{}",
        match node.protocol.as_str() {
            "socks" if out["version"] == "5" => "SOCKS5".to_string(),
            "http" if out["tls"]["enabled"] == true => "HTTPS".to_string(),
            _ => node.protocol.to_uppercase(),
        },
        host,
        out.get("server_port")
            .or_else(|| out.get("port"))
            .unwrap_or(&serde_json::Value::Null)
    )
    .chars()
    .take(80)
    .collect()
}

fn looks_like_base64_blob(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && !trimmed.contains(':')
        && !trimmed.contains('@')
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=_-\r\n \t".contains(&b))
}

fn prepare_structured(
    trimmed: &str,
    options: &ImportOptions,
    existing: &HashSet<String>,
) -> Option<(Prepared, Vec<String>, usize)> {
    let parsed = parser::parse_with_warnings(trimmed).ok()?;
    let mut catalog = parsed.catalog;
    let mut seen = existing.clone();
    let mut rows = Vec::new();
    let grouped = !catalog.groups.is_empty()
        || catalog.nodes.iter().any(|n| parser::dialer(n).is_some());
    let mut retained = Vec::new();
    let mut names = HashSet::new();
    for (index, mut node) in catalog.nodes.into_iter().enumerate() {
        if !grouped {
            let base = display_name(&node, index);
            let mut name = base.clone();
            let mut count = 2;
            while !names.insert(name.clone()) {
                name = format!("{base} ({count})");
                count += 1;
            }
            node.name = name;
        }
        let duplicate = !grouped && fingerprint(&node).is_some_and(|id| !seen.insert(id));
        rows.push(preview_row(index + 1, &node, duplicate));
        if grouped || !duplicate || !options.skip_duplicates {
            retained.push(node);
        }
    }
    catalog.nodes = retained;
    let duplicates = rows.iter().filter(|r| r.duplicate).count();
    let invalid = rows.iter().filter(|r| r.error.is_some()).count();
    let valid = rows.len().saturating_sub(invalid + duplicates);
    Some((
        Prepared {
            preview: ImportPreview {
                native_profile: false,
                pending_providers: 0,
                structured: true,
                rows,
                valid,
                invalid,
                duplicates,
            },
            catalog,
        },
        parsed.warnings,
        parsed.skipped_count,
    ))
}

pub fn prepare(
    input: &str,
    options: &ImportOptions,
    existing: &HashSet<String>,
) -> Result<Prepared, String> {
    if input.len() > MAX_PROFILE_BYTES {
        return Err("CATALOG_LIMIT".into());
    }
    let trimmed = input.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err("IMPORT_INVALID".into());
    }
    // Structured formats (Clash YAML with leading comments/anchors, JSON, Base64 subscriptions)
    // preserve group references and tolerant YAML/Base64 parsing behavior.
    if yaml_pre::looks_like_yaml_profile(trimmed)
        || trimmed.starts_with('{')
        || looks_like_base64_blob(trimmed)
    {
        if let Some((prepared, _, _)) = prepare_structured(trimmed, options, existing) {
            return Ok(prepared);
        }
    }

    let mut nodes = Vec::new();
    let mut rows = Vec::new();
    let mut seen = existing.clone();
    let mut names = HashSet::new();
    let (mut valid, mut invalid, mut duplicates) = (0, 0, 0);
    for (index, raw_line) in input.trim_start_matches('\u{feff}').lines().enumerate() {
        let trimmed_line = raw_line.trim();
        if trimmed_line.is_empty() || trimmed_line.starts_with('#') {
            continue;
        }
        if rows.len() >= 8192 {
            return Err("CATALOG_LIMIT".into());
        }
        let parsed = normalize_line(trimmed_line, options)
            .and_then(|url| parser::parse(&url))
            .and_then(|mut c| {
                let mut n = c.nodes.pop().ok_or("IMPORT_INVALID")?;
                if n.error.is_some() {
                    return Err("IMPORT_INVALID".into());
                }
                n.name = display_name(&n, index);
                n.id = fingerprint(&n).ok_or("IMPORT_INVALID")?;
                Ok(n)
            });
        match parsed {
            Ok(mut node) => {
                let duplicate = !seen.insert(node.id.clone());
                if duplicate {
                    duplicates += 1;
                } else {
                    valid += 1;
                }
                let base = node.name.clone();
                let mut suffix = 2;
                while !names.insert(node.name.clone()) {
                    node.name = format!("{base} ({suffix})");
                    suffix += 1;
                }
                rows.push(preview_row(index + 1, &node, duplicate));
                if !duplicate || !options.skip_duplicates {
                    if duplicate {
                        node.id = format!("{:x}", Sha256::digest(format!("{}:{index}", node.id)));
                    }
                    nodes.push(node);
                }
            }
            Err(error) => {
                invalid += 1;
                rows.push(PreviewRow {
                    line: index + 1,
                    name: None,
                    protocol: None,
                    server: None,
                    port: None,
                    authenticated: None,
                    duplicate: false,
                    error: Some(if error == "IMPORT_AMBIGUOUS" {
                        error
                    } else {
                        "IMPORT_INVALID".into()
                    }),
                });
            }
        }
    }
    if rows.is_empty() {
        return Err("IMPORT_INVALID".into());
    }
    Ok(Prepared {
        catalog: ParsedCatalog {
            native: None,
            nodes,
            groups: vec![],
        },
        preview: ImportPreview {
            native_profile: false,
            pending_providers: 0,
            structured: false,
            rows,
            valid,
            invalid,
            duplicates,
        },
    })
}

fn suggest_name_from_file(file_name: Option<&str>) -> Option<String> {
    let raw = file_name?.trim();
    if raw.is_empty() {
        return None;
    }
    let stem_base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
    let lower = stem_base.to_ascii_lowercase();
    let stripped = if lower.ends_with(".yaml.gz") {
        &stem_base[..stem_base.len() - 8]
    } else if lower.ends_with(".yml.gz") {
        &stem_base[..stem_base.len() - 7]
    } else if lower.ends_with(".yaml") || lower.ends_with(".conf") || lower.ends_with(".json") {
        &stem_base[..stem_base.len() - 5]
    } else if lower.ends_with(".yml") || lower.ends_with(".txt") {
        &stem_base[..stem_base.len() - 4]
    } else if lower.ends_with(".gz") {
        &stem_base[..stem_base.len() - 3]
    } else {
        stem_base
    };
    let candidate: String = stripped.trim().chars().take(80).collect();
    if candidate.is_empty()
        || candidate.len() > 256
        || candidate.chars().any(char::is_control)
        || candidate.contains("://")
    {
        return None;
    }
    Some(candidate)
}

/// Preview raw local file bytes (up to 16 MiB, auto-decompressing gzip/zlib and
/// stripping BOM) without launching Mihomo, ready for `codex_proxy_catalog_preview_file`.
pub fn preview_file_bytes(
    bytes: &[u8],
    file_name: Option<&str>,
) -> Result<PreviewReport, String> {
    preview_file_bytes_with_options(bytes, file_name, &ImportOptions::default(), &HashSet::new())
}

/// Preview raw local file bytes with caller-supplied import options and existing node fingerprints.
pub fn preview_file_bytes_with_options(
    bytes: &[u8],
    file_name: Option<&str>,
    options: &ImportOptions,
    existing: &HashSet<String>,
) -> Result<PreviewReport, String> {
    let decompressed = yaml_pre::decompress_if_needed(bytes)?;
    let text = String::from_utf8(decompressed).map_err(|_| "CATALOG_FORMAT".to_string())?;
    let suggested_name = suggest_name_from_file(file_name);

    // Check native Clash/Mihomo profile first (supports 0 inline proxies + N HTTP proxy-providers).
    if let Some(doc) = parser::native::document(&text)? {
        let pending_providers = doc
            .get("proxy-providers")
            .and_then(|v| v.as_object())
            .map(|m| m.len())
            .unwrap_or(0);
        let inline_proxies = doc
            .get("proxies")
            .and_then(|v| v.as_array())
            .map(|a| a.as_slice())
            .unwrap_or(&[]);
        let mut rows = Vec::with_capacity(inline_proxies.len().min(512));
        for (idx, item) in inline_proxies.iter().take(512).enumerate() {
            let server = item.get("server").and_then(|v| v.as_str()).map(str::to_owned);
            let port = item.get("port").and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            });
            rows.push(PreviewRow {
                line: idx + 1,
                name: item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(|s| s.chars().take(80).collect()),
                protocol: item
                    .get("type")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_ascii_uppercase()),
                server,
                port,
                authenticated: Some(
                    item.get("username").is_some()
                        || item.get("password").is_some()
                        || item.get("uuid").is_some(),
                ),
                duplicate: false,
                error: None,
            });
        }
        return Ok(PreviewReport {
            preview: ImportPreview {
                native_profile: true,
                pending_providers,
                structured: true,
                valid: inline_proxies.len(),
                invalid: 0,
                duplicates: 0,
                rows,
            },
            suggested_name,
            warnings: vec![],
            skipped_count: 0,
        });
    }

    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if yaml_pre::looks_like_yaml_profile(trimmed)
        || trimmed.starts_with('{')
        || looks_like_base64_blob(trimmed)
    {
        if let Some((mut prepared, warnings, skipped_count)) =
            prepare_structured(trimmed, options, existing)
        {
            prepared.preview.native_profile = prepared
                .catalog
                .nodes
                .iter()
                .any(parser::native::links::pending);
            return Ok(PreviewReport {
                preview: prepared.preview,
                suggested_name,
                warnings,
                skipped_count,
            });
        }
    }

    let mut prepared = prepare(&text, options, existing)?;
    prepared.preview.native_profile = prepared
        .catalog
        .nodes
        .iter()
        .any(parser::native::links::pending);
    let skipped_count = prepared.preview.invalid;
    let warnings = if skipped_count > 0 {
        vec![format!("SKIPPED_{skipped_count}_INVALID_ROWS")]
    } else {
        vec![]
    };
    Ok(PreviewReport {
        preview: prepared.preview,
        suggested_name,
        warnings,
        skipped_count,
    })
}

fn preview_row(line: usize, node: &ParsedNode, duplicate: bool) -> PreviewRow {
    let out = node.outbound.as_ref().map(|o| o.get("proxy").unwrap_or(o));
    PreviewRow {
        line,
        name: Some(node.name.clone()),
        protocol: Some(node.protocol.to_uppercase()),
        server: out.and_then(|o| o["server"].as_str()).map(str::to_owned),
        port: out
            .and_then(|o| o.get("server_port").or_else(|| o.get("port")))
            .and_then(serde_json::Value::as_u64),
        authenticated: out
            .filter(|_| !parser::native::links::pending(node))
            .map(|o| {
                o.get("username").is_some() || o.get("password").is_some() || o.get("uuid").is_some()
            }),
        duplicate,
        error: node.error.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    #[test]
    fn strips_yaml_dash_quotes_and_trailing_commas_while_preserving_share_link_spaces() {
        let opts = ImportOptions::default();
        let line = "  - \"vless://00000000-0000-4000-8000-000000000001@example.invalid:443?security=tls#HK 50% 0.5x\",  ";
        let normalized = normalize_line(line, &opts).unwrap();
        assert_eq!(
            normalized,
            "vless://00000000-0000-4000-8000-000000000001@example.invalid:443?security=tls#HK 50% 0.5x"
        );

        let prepared = prepare(line, &opts, &HashSet::new()).unwrap();
        assert_eq!(prepared.preview.valid, 1);
        assert_eq!(prepared.catalog.nodes[0].name, "HK 50% 0.5x");
    }

    #[test]
    fn preview_file_bytes_handles_gzipped_native_profile_with_zero_inline_proxies() {
        let yaml = r#"# Leading comment
SUBS: &SUBS [Provider_01, Provider_02]
proxy-providers:
  Provider_01: { type: http, url: https://p1.invalid/sub, path: ./providers/shared.yaml }
  Provider_02: { type: http, url: https://p2.invalid/sub, path: ./providers/shared.yaml }
proxy-groups:
  - { name: "𝑭𝑰𝑵𝑨𝑳", type: select, use: *SUBS }
"#;
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(yaml.as_bytes()).unwrap();
        let bytes = gz.finish().unwrap();

        let report = preview_file_bytes(&bytes, Some("E:\\Downloads\\全局配置.yaml")).unwrap();
        assert!(report.preview.native_profile);
        assert_eq!(report.preview.pending_providers, 2);
        assert_eq!(report.preview.valid, 0);
        assert_eq!(report.suggested_name.as_deref(), Some("全局配置"));
    }
}
