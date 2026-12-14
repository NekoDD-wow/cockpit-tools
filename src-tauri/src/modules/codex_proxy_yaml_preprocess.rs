//! FlClash-grade YAML preprocessing, transparent gzip/zlib decompression,
//! REALITY `short-id` preservation, recursive/transitive `<<` merge expansion,
//! non-string key JSON conversion, and relaxed YAML fallback.
//!
//! Never log raw profile content, credentials, or upstream URLs.
use flate2::read::{GzDecoder, ZlibDecoder};
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};
use serde_yaml::{Mapping as YamlMapping, Value as YamlValue};
use std::borrow::Cow;
use std::collections::HashSet;
use std::io::Read;

/// Maximum profile payload size (16 MiB), matching the upgraded catalog/import cap.
pub const MAX_PROFILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_YAML_DEPTH: usize = 64;
const MAX_YAML_NODES: usize = 1_000_000;

/// Detect and decompress unlabeled gzip (`0x1f 0x8b`) or zlib (`0x78` + valid
/// RFC 1950 header) payloads, strip a leading UTF-8 BOM (`\u{FEFF}`), and guard
/// against empty/whitespace-only or oversized payloads.
pub fn decompress_if_needed(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.is_empty() {
        return Err("PROFILE_EMPTY".into());
    }
    if bytes.len() > MAX_PROFILE_BYTES {
        return Err("CATALOG_LIMIT".into());
    }

    let mut out = if is_gzip_magic(bytes) {
        decompress_bounded(GzDecoder::new(bytes))?
    } else if is_valid_zlib_header(bytes) {
        match decompress_bounded(ZlibDecoder::new(bytes)) {
            Ok(decompressed) => decompressed,
            Err(err) if err == "CATALOG_LIMIT" => return Err(err),
            Err(_) => {
                // Guard against the rare case of plain UTF-8 text starting with 'x' (0x78)
                // followed by a byte whose checksum happens to be divisible by 31 (e.g. `x^`).
                if std::str::from_utf8(bytes).is_ok() {
                    bytes.to_vec()
                } else {
                    return Err("CATALOG_FORMAT".into());
                }
            }
        }
    } else {
        bytes.to_vec()
    };

    // Strip leading UTF-8 BOM (EF BB BF), including after decompression.
    if out.starts_with(&[0xEF, 0xBB, 0xBF]) {
        out.drain(0..3);
    }

    if out.is_empty() {
        return Err("PROFILE_EMPTY".into());
    }
    if let Ok(text) = std::str::from_utf8(&out) {
        if text.trim().is_empty() {
            return Err("PROFILE_EMPTY".into());
        }
    } else if out.iter().all(|b| b.is_ascii_whitespace()) {
        return Err("PROFILE_EMPTY".into());
    }

    Ok(out)
}

fn is_gzip_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b
}

fn is_valid_zlib_header(bytes: &[u8]) -> bool {
    if bytes.len() < 2 {
        return false;
    }
    let cmf = bytes[0];
    let flg = bytes[1];
    // Standard deflate (CM=8) with up to 32 KiB window (CINFO<=7), specifically 0x78
    // (the overwhelmingly common zlib magic), valid FCHECK checksum, and no preset dict.
    cmf == 0x78 && (flg & 0x20) == 0 && ((u16::from(cmf) << 8) | u16::from(flg)) % 31 == 0
}

fn decompress_bounded(reader: impl Read) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let limit = (MAX_PROFILE_BYTES as u64) + 1;
    reader
        .take(limit)
        .read_to_end(&mut out)
        .map_err(|_| "CATALOG_FORMAT".to_string())?;
    if out.len() > MAX_PROFILE_BYTES {
        return Err("CATALOG_LIMIT".into());
    }
    Ok(out)
}

/// Parse a YAML profile or fragment into `serde_json::Value`:
/// - Preserves unquoted REALITY `short-id` scalars as strings before YAML parsing.
/// - Expands YAML `<<` merge keys recursively/transitively with explicit-key-wins precedence.
/// - Converts non-string YAML map keys to strings and tolerates null/non-finite floats.
/// - Falls back to a FlClash-style relaxed YAML rewrite if strict parsing fails.
pub fn parse_yaml_to_json(raw: &str) -> Result<JsonValue, String> {
    if raw.len() > MAX_PROFILE_BYTES {
        return Err("CATALOG_LIMIT".into());
    }
    let trimmed = raw.trim_start_matches('\u{FEFF}');
    if trimmed.trim().is_empty() {
        return Err("PROFILE_EMPTY".into());
    }

    let strict_input = quote_unquoted_short_ids(trimmed);
    match parse_yaml_strict(&strict_input) {
        Ok(value) if value.is_object() || value.is_array() => Ok(value),
        strict_result => {
            let relaxed = relax_yaml(trimmed);
            if relaxed != trimmed {
                let relaxed_with_sid = quote_unquoted_short_ids(&relaxed);
                if let Ok(value) = parse_yaml_strict(&relaxed_with_sid) {
                    if value.is_object() || value.is_array() {
                        return Ok(value);
                    }
                }
            }
            strict_result
        }
    }
}

fn parse_yaml_strict(input: &str) -> Result<JsonValue, String> {
    let mut yaml: YamlValue =
        serde_yaml::from_str(input).map_err(|_| "PROXY_ENGINE_CONFIG_INVALID".to_string())?;
    let mut merge_budget = MAX_YAML_NODES;
    expand_merges(&mut yaml, 0, &mut merge_budget)?;
    let mut json_budget = MAX_YAML_NODES;
    yaml_to_json(yaml, 0, &mut json_budget)
}

/// Returns true if `raw` looks like a Clash/Mihomo YAML profile (including files
/// with leading comments, custom top-level anchor keys such as `SUBS:`/`AUTO_T:`,
/// `proxies:`, `proxy-providers:`, `proxy-groups:`, case-insensitive).
pub fn looks_like_yaml_profile(raw: &str) -> bool {
    let trimmed = raw.trim_start_matches('\u{FEFF}').trim();
    if trimmed.is_empty() {
        return false;
    }

    // First meaningful line check: share-link lists are not YAML profiles.
    if let Some(first) = trimmed
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
    {
        if is_share_link_line(first) {
            return false;
        }
    }

    // JSON object form (valid YAML 1.2) containing profile keys.
    if trimmed.starts_with('{') {
        let lower = trimmed.to_ascii_lowercase();
        return lower.contains("\"proxies\"")
            || lower.contains("\"proxy-providers\"")
            || lower.contains("\"proxy-groups\"");
    }

    let mut has_profile_key = false;
    let mut has_yaml_kv = false;
    for raw_line in trimmed.lines() {
        let stripped_indent = raw_line.trim_start_matches([' ', '\t', '\u{00A0}', '\u{3000}']);
        if stripped_indent.is_empty() || stripped_indent.starts_with('#') {
            continue;
        }
        // Only inspect top-level (zero-indent) keys for strong profile markers.
        let is_top_level = raw_line.len() == stripped_indent.len();
        if !is_top_level {
            continue;
        }
        if let Some(key) = extract_yaml_key(stripped_indent) {
            let lower = key.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "proxies" | "proxy-providers" | "proxy-groups"
            ) {
                return true;
            }
            if matches!(
                lower.as_str(),
                "mixed-port"
                    | "port"
                    | "socks-port"
                    | "redir-port"
                    | "tproxy-port"
                    | "allow-lan"
                    | "mode"
                    | "rule-providers"
                    | "rules"
                    | "dns"
                    | "tun"
                    | "sniffer"
                    | "geodata-mode"
            ) {
                has_profile_key = true;
            }
            has_yaml_kv = true;
        }
    }

    has_profile_key && has_yaml_kv
}

fn is_share_link_line(line: &str) -> bool {
    let Some((scheme, _)) = line.split_once("://") else {
        return false;
    };
    !scheme.is_empty()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.')
}

fn extract_yaml_key(line: &str) -> Option<&str> {
    if line.starts_with('-') || line.starts_with('[') || line.starts_with('{') {
        return None;
    }
    let colon_idx = line.find([':', '：'])?;
    let key = line[..colon_idx].trim();
    let key = key
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| key.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(key);
    if key.is_empty() || key.contains(char::is_whitespace) {
        return None;
    }
    // Reject URLs like `https://...` treated as `https` + `:`
    let rest = &line[colon_idx..];
    if rest.starts_with("://") {
        return None;
    }
    Some(key)
}

/// Preserve unquoted REALITY `short-id` scalars as quoted YAML strings before
/// `serde_yaml` parses them (preventing `0123` -> octal `83`, `00` -> `0`,
/// `1234e5` -> float `123400000.0`, `0x12` -> `18`, etc.).
fn quote_unquoted_short_ids(input: &str) -> Cow<'_, str> {
    if !input.contains("short-id") {
        return Cow::Borrowed(input);
    }

    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 64);
    let mut i = 0;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut in_comment = false;
    let mut changed = false;

    while i < len {
        let b = bytes[i];

        if in_comment {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            if ch == '\n' {
                in_comment = false;
            }
            i += ch.len_utf8();
            continue;
        }

        if let Some(q) = quote {
            // Preserve UTF-8 multi-byte characters cleanly by copying slices or chars.
            let ch = input[i..].chars().next().unwrap();
            let ch_len = ch.len_utf8();
            out.push(ch);
            if escaped {
                escaped = false;
            } else if q == b'"' && b == b'\\' {
                escaped = true;
            } else if b == q {
                if q == b'\'' && i + 1 < len && bytes[i + 1] == b'\'' {
                    out.push('\'');
                    i += 1;
                } else {
                    quote = None;
                }
            }
            i += ch_len;
            continue;
        }

        // Check for comment start outside strings.
        if b == b'#'
            && (i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b'\n')
        {
            in_comment = true;
            out.push('#');
            i += 1;
            continue;
        }

        // Check for `short-id` key (unquoted, single-quoted, or double-quoted)
        // at a valid key boundary.
        let at_boundary = i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t' | b'\n' | b'\r' | b'{' | b',' | b'-'
            );
        if at_boundary {
            if let Some((key_end, _)) = match_short_id_key(input, i) {
                // Skip optional spaces before ':'
                let mut colon = key_end;
                while colon < len && matches!(bytes[colon], b' ' | b'\t') {
                    colon += 1;
                }
                if colon < len && bytes[colon] == b':' {
                    let after_colon = colon + 1;
                    // YAML mapping indicator requires whitespace or EOL after ':'.
                    if after_colon == len
                        || matches!(bytes[after_colon], b' ' | b'\t' | b'\r' | b'\n')
                    {
                        // Skip horizontal whitespace after ':'
                        let mut val_start = after_colon;
                        while val_start < len && matches!(bytes[val_start], b' ' | b'\t') {
                            val_start += 1;
                        }
                        if val_start < len && bytes[val_start] == b'[' {
                            // Inline sequence: `short-id: [0123, 1234e5]`
                            if let Some(close_rel) = input[val_start..].find(']') {
                                let seq_end = val_start + close_rel + 1;
                                let inner = &input[val_start + 1..val_start + close_rel];
                                if !inner.contains('\n') {
                                    out.push_str(&input[i..val_start]);
                                    out.push('[');
                                    let mut first = true;
                                    for item in inner.split(',') {
                                        if !first {
                                            out.push(',');
                                        }
                                        first = false;
                                        let trimmed_item = item.trim();
                                        if should_quote_short_id_scalar(trimmed_item) {
                                            out.push(' ');
                                            push_double_quoted(&mut out, trimmed_item);
                                            changed = true;
                                        } else {
                                            out.push_str(item);
                                        }
                                    }
                                    out.push(']');
                                    i = seq_end;
                                    continue;
                                }
                            }
                        } else if val_start < len
                            && !matches!(
                                bytes[val_start],
                                b'"' | b'\'' | b'\r' | b'\n' | b'#' | b'{' | b'[' | b'|' | b'>'
                                    | b'*' | b'&' | b',' | b'}' | b']'
                            )
                        {
                            // Scan unquoted scalar until flow delimiter, comment, or newline.
                            let val_end = scan_unquoted_scalar_end(input, val_start);
                            let raw_scalar = &input[val_start..val_end];
                            let trimmed_scalar = raw_scalar.trim_end_matches([' ', '\t']);
                            let trailing_ws = &raw_scalar[trimmed_scalar.len()..];
                            if should_quote_short_id_scalar(trimmed_scalar) {
                                out.push_str(&input[i..val_start]);
                                push_double_quoted(&mut out, trimmed_scalar);
                                out.push_str(trailing_ws);
                                changed = true;
                                i = val_end;
                                continue;
                            }
                        }
                    }
                }
            }
        }

        if matches!(b, b'"' | b'\'')
            && (i == 0
                || matches!(
                    bytes[i - 1],
                    b' ' | b'\t' | b'\n' | b'\r' | b'{' | b'[' | b',' | b':' | b'-'
                ))
        {
            quote = Some(b);
            out.push(b as char);
            i += 1;
            continue;
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(input)
    }
}

fn match_short_id_key(input: &str, pos: usize) -> Option<(usize, usize)> {
    let slice = &input[pos..];
    for candidate in ["short-id", "\"short-id\"", "'short-id'"] {
        if slice.starts_with(candidate) {
            return Some((pos + candidate.len(), candidate.len()));
        }
    }
    None
}

fn scan_unquoted_scalar_end(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = start;
    while i < len {
        match bytes[i] {
            b'\r' | b'\n' | b',' | b'}' | b']' => break,
            b'#' if i > start && bytes[i - 1].is_ascii_whitespace() => break,
            _ => i += 1,
        }
    }
    i
}

fn should_quote_short_id_scalar(scalar: &str) -> bool {
    if scalar.is_empty() {
        return false;
    }
    if scalar.eq_ignore_ascii_case("null") || scalar == "~" {
        return false;
    }
    if (scalar.starts_with('"') && scalar.ends_with('"'))
        || (scalar.starts_with('\'') && scalar.ends_with('\''))
    {
        return false;
    }
    // Quote any unquoted REALITY short-id scalar so leading zeros, octal, hex,
    // scientific notation (`1234e5`), or underscores never coerce to int/float.
    !scalar.starts_with('!')
}

fn push_double_quoted(out: &mut String, scalar: &str) {
    out.push('"');
    for ch in scalar.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out.push('"');
}

/// Recursively expand YAML `<<` merge keys across all nested mappings and sequences.
/// - Handles arbitrary N-level transitive merges (e.g. `HEALTH_CHECK` -> `AUTO_T` -> `proxy-groups`).
/// - Guarantees **explicit-key-wins** precedence regardless of whether `<<` appears before or after explicit keys.
/// - For sequence merges `<<: [*a, *b]`, earlier mappings take precedence over later ones (YAML 1.1).
fn expand_merges(value: &mut YamlValue, depth: usize, budget: &mut usize) -> Result<(), String> {
    if depth > MAX_YAML_DEPTH || *budget == 0 {
        return Err("PROXY_ENGINE_CONFIG_INVALID".into());
    }
    *budget -= 1;

    match value {
        YamlValue::Sequence(items) => {
            for item in items.iter_mut() {
                expand_merges(item, depth + 1, budget)?;
            }
        }
        YamlValue::Tagged(tagged) => {
            expand_merges(&mut tagged.value, depth + 1, budget)?;
        }
        YamlValue::Mapping(map) => {
            // First expand all child values recursively so any transitive `<<` inside
            // merged targets is already resolved before we merge its entries here.
            for (_, v) in map.iter_mut() {
                expand_merges(v, depth + 1, budget)?;
            }

            let merge_key = YamlValue::String("<<".into());
            if !map.contains_key(&merge_key) {
                return Ok(());
            }

            // Collect explicit (non-`<<`) keys first so explicit keys ALWAYS win.
            let mut explicit_keys: HashSet<String> = HashSet::new();
            for (k, _) in map.iter() {
                if k != &merge_key {
                    explicit_keys.insert(yaml_key_fingerprint(k));
                }
            }

            let old = std::mem::take(map);
            let mut merged = YamlMapping::with_capacity(old.len());
            let mut inserted_from_merge: HashSet<String> = HashSet::new();

            for (k, v) in old {
                if k == merge_key {
                    match v {
                        YamlValue::Mapping(src) => {
                            insert_merge_entries(
                                src,
                                &explicit_keys,
                                &mut inserted_from_merge,
                                &mut merged,
                                budget,
                            )?;
                        }
                        YamlValue::Sequence(srcs) => {
                            for item in srcs {
                                match item {
                                    YamlValue::Mapping(src) => {
                                        insert_merge_entries(
                                            src,
                                            &explicit_keys,
                                            &mut inserted_from_merge,
                                            &mut merged,
                                            budget,
                                        )?;
                                    }
                                    YamlValue::Null => {}
                                    _ => return Err("PROXY_ENGINE_CONFIG_INVALID".into()),
                                }
                            }
                        }
                        YamlValue::Null => {}
                        _ => return Err("PROXY_ENGINE_CONFIG_INVALID".into()),
                    }
                } else {
                    merged.insert(k, v);
                }
            }
            *map = merged;
        }
        _ => {}
    }
    Ok(())
}

fn insert_merge_entries(
    src: YamlMapping,
    explicit_keys: &HashSet<String>,
    inserted_from_merge: &mut HashSet<String>,
    target: &mut YamlMapping,
    budget: &mut usize,
) -> Result<(), String> {
    for (mk, mv) in src {
        if *budget == 0 {
            return Err("PROXY_ENGINE_CONFIG_INVALID".into());
        }
        *budget -= 1;
        let fp = yaml_key_fingerprint(&mk);
        if explicit_keys.contains(&fp) || !inserted_from_merge.insert(fp) {
            continue;
        }
        target.insert(mk, mv);
    }
    Ok(())
}

fn yaml_key_fingerprint(key: &YamlValue) -> String {
    yaml_key_to_string(key)
}

fn yaml_key_to_string(key: &YamlValue) -> String {
    match key {
        YamlValue::String(s) => s.clone(),
        YamlValue::Bool(b) => b.to_string(),
        YamlValue::Number(n) => n.to_string(),
        YamlValue::Null => "null".into(),
        YamlValue::Tagged(tagged) => yaml_key_to_string(&tagged.value),
        other => serde_yaml::to_string(other)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default(),
    }
}

/// Convert `serde_yaml::Value` to `serde_json::Value` without ever failing on
/// non-string YAML map keys (int/bool/float/null) or non-finite floats.
fn yaml_to_json(value: YamlValue, depth: usize, budget: &mut usize) -> Result<JsonValue, String> {
    if depth > MAX_YAML_DEPTH || *budget == 0 {
        return Err("PROXY_ENGINE_CONFIG_INVALID".into());
    }
    *budget -= 1;

    match value {
        YamlValue::Null => Ok(JsonValue::Null),
        YamlValue::Bool(b) => Ok(JsonValue::Bool(b)),
        YamlValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(JsonValue::Number(JsonNumber::from(i)))
            } else if let Some(u) = n.as_u64() {
                Ok(JsonValue::Number(JsonNumber::from(u)))
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    Ok(JsonNumber::from_f64(f)
                        .map(JsonValue::Number)
                        .unwrap_or(JsonValue::Null))
                } else {
                    Ok(JsonValue::Null)
                }
            } else {
                Ok(JsonValue::Null)
            }
        }
        YamlValue::String(s) => Ok(JsonValue::String(s)),
        YamlValue::Sequence(items) => {
            let mut arr = Vec::with_capacity(items.len());
            for item in items {
                arr.push(yaml_to_json(item, depth + 1, budget)?);
            }
            Ok(JsonValue::Array(arr))
        }
        YamlValue::Mapping(mapping) => {
            let mut obj = JsonMap::with_capacity(mapping.len());
            for (k, v) in mapping {
                let key = yaml_key_to_string(&k);
                let val = yaml_to_json(v, depth + 1, budget)?;
                obj.insert(key, val);
            }
            Ok(JsonValue::Object(obj))
        }
        YamlValue::Tagged(tagged) => yaml_to_json(tagged.value, depth + 1, budget),
    }
}

/// FlClash-inspired relaxed YAML normalizer used ONLY as a fallback when strict
/// YAML parsing fails.
/// - Normalizes CRLF & UTF-8 BOM.
/// - Replaces leading tabs with 2 spaces, NBSP (`\u{00A0}`) with 1 space, and
///   full-width spaces (`\u{3000}`) with 2 spaces.
/// - Fixes missing space after list `-` (`-foo` -> `- foo`).
/// - Normalizes full-width colons (`：`) and commas (`，`) outside string literals/comments.
/// - Quotes unquoted `http://` / `https://` URLs inside flow mappings `{...}` / sequences `[...]`.
pub fn relax_yaml(raw: &str) -> String {
    let normalized = raw
        .trim_start_matches('\u{FEFF}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    let mut out = String::with_capacity(normalized.len() + 64);
    let mut flow_depth: usize = 0;

    for (line_idx, raw_line) in normalized.split('\n').enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        let mut line = normalize_leading_whitespace(raw_line);
        line = fix_missing_list_dash_space(&line);
        line = normalize_line_punctuation_and_flow_urls(&line, &mut flow_depth);
        out.push_str(&line);
    }

    out
}

fn normalize_leading_whitespace(line: &str) -> String {
    let mut indent = String::new();
    let mut byte_idx = 0;
    for ch in line.chars() {
        match ch {
            ' ' => {
                indent.push(' ');
                byte_idx += ch.len_utf8();
            }
            '\u{00A0}' => {
                indent.push(' ');
                byte_idx += ch.len_utf8();
            }
            '\t' | '\u{3000}' => {
                indent.push_str("  ");
                byte_idx += ch.len_utf8();
            }
            _ => break,
        }
    }
    if byte_idx == 0 {
        line.to_owned()
    } else {
        let mut result = indent;
        result.push_str(&line[byte_idx..]);
        result
    }
}

fn fix_missing_list_dash_space(line: &str) -> String {
    let trimmed_start = line.trim_start_matches(' ');
    let indent_len = line.len() - trimmed_start.len();
    if let Some(rest) = trimmed_start.strip_prefix('-') {
        if let Some(first) = rest.chars().next() {
            // Do not alter `---` document markers, `- ` valid lists, or negative numbers `-1`.
            if !first.is_whitespace() && first != '-' && !first.is_ascii_digit() {
                let mut fixed = String::with_capacity(line.len() + 1);
                fixed.push_str(&line[..indent_len]);
                fixed.push_str("- ");
                fixed.push_str(rest);
                return fixed;
            }
        }
    }
    line.to_owned()
}

fn normalize_line_punctuation_and_flow_urls(line: &str, flow_depth: &mut usize) -> String {
    let mut out = String::with_capacity(line.len() + 16);
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let n = chars.len();
    let mut idx = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut in_comment = false;

    while idx < n {
        let (byte_pos, ch) = chars[idx];
        let prev = if idx > 0 { Some(chars[idx - 1].1) } else { None };

        if in_comment {
            out.push(ch);
            idx += 1;
            continue;
        }

        if let Some(q) = quote {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if q == '"' && ch == '\\' {
                escaped = true;
            } else if ch == q {
                if q == '\'' && idx + 1 < n && chars[idx + 1].1 == '\'' {
                    out.push('\'');
                    idx += 1;
                } else {
                    quote = None;
                }
            }
            idx += 1;
            continue;
        }

        if ch == '#' && prev.is_none_or(|p| p.is_whitespace()) {
            in_comment = true;
            out.push('#');
            idx += 1;
            continue;
        }

        if matches!(ch, '"' | '\'')
            && prev.is_none_or(|p| {
                p.is_whitespace() || matches!(p, '{' | '[' | ',' | '，' | ':' | '：' | '-')
            })
        {
            quote = Some(ch);
            out.push(ch);
            idx += 1;
            continue;
        }

        match ch {
            '\u{00A0}' | '\u{3000}' => {
                out.push(' ');
                idx += 1;
            }
            '：' => {
                out.push(':');
                // Ensure space after normalized colon if a value follows directly on the line
                // (unless it's immediately followed by whitespace or EOL).
                if idx + 1 < n && !chars[idx + 1].1.is_whitespace() {
                    out.push(' ');
                }
                idx += 1;
            }
            '，' => {
                out.push(',');
                idx += 1;
            }
            '{' | '[' => {
                *flow_depth += 1;
                out.push(ch);
                idx += 1;
            }
            '}' | ']' => {
                *flow_depth = flow_depth.saturating_sub(1);
                out.push(ch);
                idx += 1;
            }
            _ => {
                // Inside flow collections `{...}` / `[...]`, quote unquoted `http://` / `https://`
                // URLs so colons/queries/commas inside URLs never confuse strict YAML flow parsing.
                if *flow_depth > 0
                    && prev.is_none_or(|p| {
                        p.is_whitespace() || matches!(p, ':' | '：' | ',' | '，' | '[' | '{')
                    })
                {
                    let tail = &line[byte_pos..];
                    if tail.starts_with("http://") || tail.starts_with("https://") {
                        let mut end_idx = idx;
                        while end_idx < n {
                            let c = chars[end_idx].1;
                            if matches!(c, ',' | '，' | '}' | ']')
                                || (c == '#'
                                    && end_idx > idx
                                    && chars[end_idx - 1].1.is_whitespace())
                            {
                                break;
                            }
                            end_idx += 1;
                        }
                        let end_byte = if end_idx < n {
                            chars[end_idx].0
                        } else {
                            line.len()
                        };
                        let raw_url = &line[byte_pos..end_byte];
                        let trimmed_url = raw_url.trim_end();
                        let trailing = &raw_url[trimmed_url.len()..];
                        push_double_quoted(&mut out, trimmed_url);
                        out.push_str(trailing);
                        idx = end_idx;
                        continue;
                    }
                }
                out.push(ch);
                idx += 1;
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::{GzEncoder, ZlibEncoder};
    use flate2::Compression;
    use std::io::Write;

    #[test]
    fn decompresses_unlabeled_gzip_zlib_and_strips_bom() {
        let yaml = "\u{FEFF}proxies:\n  - name: demo\n    type: ss\n";
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(yaml.as_bytes()).unwrap();
        let gz_bytes = gz.finish().unwrap();
        let out_gz = decompress_if_needed(&gz_bytes).unwrap();
        assert_eq!(std::str::from_utf8(&out_gz).unwrap(), "proxies:\n  - name: demo\n    type: ss\n");

        let mut zl = ZlibEncoder::new(Vec::new(), Compression::default());
        zl.write_all(yaml.as_bytes()).unwrap();
        let zl_bytes = zl.finish().unwrap();
        let out_zl = decompress_if_needed(&zl_bytes).unwrap();
        assert_eq!(std::str::from_utf8(&out_zl).unwrap(), "proxies:\n  - name: demo\n    type: ss\n");

        let plain_bom = decompress_if_needed(yaml.as_bytes()).unwrap();
        assert!(!plain_bom.starts_with(&[0xEF, 0xBB, 0xBF]));
    }

    #[test]
    fn guards_empty_and_whitespace_payloads_and_plain_text_starting_with_x() {
        assert!(decompress_if_needed(b"").is_err());
        assert!(decompress_if_needed(b"\xEF\xBB\xBF   \r\n\t ").is_err());
        // `x^` has bytes 0x78 0x5E which passes zlib FCHECK % 31 == 0; plain UTF-8 text must survive.
        let text = b"x^plain-text-line";
        let out = decompress_if_needed(text).unwrap();
        assert_eq!(out, text);
    }

    #[test]
    fn preserves_unquoted_reality_short_id_in_block_and_flow_mappings() {
        let yaml = r#"
proxies:
  - name: reality-octal
    type: vless
    server: example.invalid
    port: 443
    uuid: 00000000-0000-4000-8000-000000000001
    reality-opts:
      public-key: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA
      short-id: 0123
  - { name: reality-sci, type: vless, server: example.invalid, port: 443, reality-opts: { public-key: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA, short-id: 1234e5, support-x25519mlkem768: true } }
  - name: reality-zeros
    type: vless
    server: example.invalid
    port: 443
    reality-opts:
      public-key: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA
      short-id: 00000000 # trailing comment
"#;
        let json = parse_yaml_to_json(yaml).unwrap();
        assert_eq!(json["proxies"][0]["reality-opts"]["short-id"], "0123");
        assert_eq!(json["proxies"][1]["reality-opts"]["short-id"], "1234e5");
        assert_eq!(
            json["proxies"][1]["reality-opts"]["support-x25519mlkem768"],
            true
        );
        assert_eq!(json["proxies"][2]["reality-opts"]["short-id"], "00000000");
    }

    #[test]
    fn expands_multi_level_transitive_merges_with_explicit_key_wins_and_smp_unicode() {
        // Synthetic redacted fixture modeled after multi-anchor/63-merge real configs.
        let mut yaml = String::from(
            r#"# Leading comment before custom anchors
mixed-port: 7890
SUBS: &SUBS [Provider_01 ,Provider_02 ,Provider_03]
FILTER: &FILTER "(?i)expire|traffic|reset"
AI_FILTER: &AI_FILTER "(?i)expire|traffic|HK|CN"
OT_FILTER: &OT_FILTER "^(?i)(?!.*(HK|US|JP|SG|TW)).*$"
HEALTH_CHECK: &HEALTH_CHECK
  { url: https://cp.cloudflare.com/generate_204, interval: 300, timeout: 3000, lazy: true }
AUTO_T: &AUTO_T { <<: *HEALTH_CHECK, type: url-test, tolerance: 80, enable: true, exclude-filter: *FILTER }
FALLBACK_T: &FALLBACK_T { <<: *HEALTH_CHECK, type: fallback, enable: true, exclude-filter: *FILTER }
SELECT_T: &SELECT_T { type: select, exclude-filter: *FILTER }
proxy-providers:
  Provider_01: { type: http, url: https://provider1.invalid/sub, path: ./providers/shared.yaml, interval: 3600 }
  Provider_02: { type: http, url: https://provider2.invalid/sub, path: ./providers/shared.yaml, interval: 3600 }
  Provider_03: { type: http, url: https://provider3.invalid/sub, path: ./providers/p3.yaml, interval: 3600 }
sniffer:
  enable: true
  sniff:
    HTTP:
      ports: [80, 8080-8880]
proxy-groups:
  - { name: "𝑭𝑰𝑵𝑨𝑳", <<: *SELECT_T, proxies: ["𝑨𝑰-𝑶𝒏𝒍𝒚", "𝑪𝒐𝒓𝒆 𝑷𝒐𝒐𝒍"], icon: https://icons.invalid/final.png }
  - { name: "𝑨𝑰-𝑶𝒏𝒍𝒚", <<: *FALLBACK_T, use: *SUBS, exclude-filter: *AI_FILTER, icon: https://icons.invalid/ai.png }
  - { name: "𝑪𝒐𝒓𝒆 𝑷𝒐𝒐𝒍", exclude-filter: *OT_FILTER, <<: *AUTO_T, use: *SUBS }
"#,
        );
        // Add 60 more merged groups (total 63 `<<` merges including AUTO_T/FALLBACK_T)
        for i in 0..58 {
            yaml.push_str(&format!(
                "  - {{ name: \"𝑮𝒓𝒐𝒖𝒑-{i}\", <<: *AUTO_T, use: *SUBS, icon: https://icons.invalid/g{i}.png }}\n"
            ));
        }

        assert!(looks_like_yaml_profile(&yaml));
        let json = parse_yaml_to_json(&yaml).unwrap();
        let groups = json["proxy-groups"].as_array().unwrap();
        assert_eq!(groups.len(), 61);

        // Verify 2-level transitive merge (HEALTH_CHECK -> FALLBACK_T -> 𝑨𝑰-𝑶𝒏𝒍𝒚)
        // AND explicit key overriding merged key (`exclude-filter: *AI_FILTER` wins over `*FILTER`).
        let ai = &groups[1];
        assert_eq!(ai["name"], "𝑨𝑰-𝑶𝒏𝒍𝒚");
        assert_eq!(ai["type"], "fallback");
        assert_eq!(ai["url"], "https://cp.cloudflare.com/generate_204");
        assert_eq!(ai["interval"], 300);
        assert_eq!(ai["timeout"], 3000);
        assert_eq!(ai["exclude-filter"], "(?i)expire|traffic|HK|CN");
        assert!(ai.get("<<").is_none());

        // Verify explicit key placed BEFORE `<<` still wins over transitive merge!
        let core = &groups[2];
        assert_eq!(core["name"], "𝑪𝒐𝒓𝒆 𝑷𝒐𝒐𝒍");
        assert_eq!(core["type"], "url-test");
        assert_eq!(core["tolerance"], 80);
        assert_eq!(core["interval"], 300);
        assert_eq!(core["exclude-filter"], "^(?i)(?!.*(HK|US|JP|SG|TW)).*$");
    }

    #[test]
    fn stringifies_non_string_yaml_map_keys_and_tolerates_non_finite_floats() {
        let yaml = r#"
proxies:
  - name: demo
    type: vless
    server: example.invalid
    port: 443
    uuid: 00000000-0000-4000-8000-000000000001
    extra-map:
      80: http
      true: enabled
      null: empty
      nan-val: .nan
      inf-val: .inf
"#;
        let json = parse_yaml_to_json(yaml).unwrap();
        let extra = &json["proxies"][0]["extra-map"];
        assert_eq!(extra["80"], "http");
        assert_eq!(extra["true"], "enabled");
        assert_eq!(extra["null"], "empty");
        assert!(extra["nan-val"].is_null());
        assert!(extra["inf-val"].is_null());
    }

    #[test]
    fn relaxed_yaml_recovers_tabs_nbsp_fullwidth_and_missing_dash_space() {
        let quirky = "\u{FEFF}proxies：\r\n\t-name： \"HK\u{00A0}01\"\r\n\u{3000}\u{3000}type： ss\r\n\t\tserver： example.invalid\r\n\t\tport： 8388\r\n\t\tcipher： aes-256-gcm\r\n\t\tpassword： secret\r\nproxy-groups：\r\n  - { name： \"Auto\"， type： select， icon： https://icons.invalid/a.png?k=1&b=2， proxies： [\"HK\u{00A0}01\"] }\r\n";
        assert!(looks_like_yaml_profile(quirky));
        let json = parse_yaml_to_json(quirky).unwrap();
        assert_eq!(json["proxies"][0]["type"], "ss");
        assert_eq!(json["proxies"][0]["port"], 8388);
        assert_eq!(json["proxy-groups"][0]["name"], "Auto");
        assert_eq!(
            json["proxy-groups"][0]["icon"],
            "https://icons.invalid/a.png?k=1&b=2"
        );
    }

    #[test]
    fn looks_like_yaml_profile_distinguishes_share_links_from_yaml() {
        assert!(!looks_like_yaml_profile(
            "vless://00000000-0000-4000-8000-000000000001@example.invalid:443#Node"
        ));
        assert!(looks_like_yaml_profile(
            "# comment\nSUBS: &SUBS [A]\nproxy-providers:\n  A: { type: http, url: https://a.invalid }\n"
        ));
        assert!(looks_like_yaml_profile("PROXIES:\n  - name: A\n"));
    }
}
