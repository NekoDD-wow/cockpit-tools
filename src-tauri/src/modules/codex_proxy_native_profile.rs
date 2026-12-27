//! Structured subscriptions execute in the same Mihomo decoder as Clash Verge / FlClash.
//! No host-side protocol, regexp, provider or override-expression translation.
use super::{ParsedCatalog, ParsedGroup, ParsedNode};
use crate::modules::{
    codex_proxy_engine as engine,
    codex_proxy_network::NetworkOptions,
    codex_proxy_yaml_preprocess as yaml_pre,
};
use futures_util::{stream, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[path = "codex_proxy_native_assets.rs"]
mod assets;
#[path = "codex_proxy_native_links.rs"]
pub(crate) mod links;
#[path = "codex_proxy_verge_compat.rs"]
mod verge;

pub(crate) const KIND: &str = "mihomo-profile";
const ERROR: &str = "PROXY_ENGINE_CONFIG_INVALID";
const MAX_CONFIG: usize = super::MAX_BYTES;
const INVENTORY_TIMEOUT: Duration = Duration::from_secs(45);
/// Once at least one proxy-provider succeeds during inventory import, wait at most
/// this long for any remaining slow/hung providers before finalizing with the healthy ones.
const PARTIAL_PROVIDER_GRACE: Duration = Duration::from_secs(20);
/// During runtime/probe startup (when cached providers load immediately from disk),
/// wait only briefly for any uncached/dead sibling providers before proceeding.
const RUNTIME_PARTIAL_PROVIDER_GRACE: Duration = Duration::from_secs(3);

#[derive(Clone, Serialize, Deserialize)]
pub struct NativeProfile {
    #[serde(default)]
    pub snapshot_id: String,
    pub config: Value,
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub resource_directory: String,
    #[serde(default)]
    pub rules_name: String,
    #[serde(default)]
    pub names: BTreeMap<String, String>,
    #[serde(default)]
    pub members: BTreeMap<String, Vec<String>>,
    /// Keep the original definitions for refresh, but a fixed binding must not
    /// silently pick up a previously unavailable provider on its next start.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unavailable_providers: BTreeSet<String>,
}

impl NativeProfile {
    pub fn validate(&self) -> Result<(), String> {
        if !self.config.is_object()
            || self.config.to_string().len() > MAX_CONFIG
            || self.files.len() > 512
            || self.files.iter().any(|(p, id)| {
                !assets::relative(p) || id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit())
            })
        {
            return Err(ERROR.into());
        }
        Ok(())
    }
    pub fn entry(&self) -> String {
        let mut name = "account-node".to_owned();
        while self.names.contains_key(&name)
            || self.config["proxy-providers"].get(&name).is_some()
            || ["proxies", "proxy-groups"].iter().any(|key| {
                self.config[*key]
                    .as_array()
                    .is_some_and(|list| list.iter().any(|v| v["name"] == name))
            })
        {
            name.push('_');
        }
        name
    }
}

/// Deterministic provider cache filename keyed by `sha256(section + ":" + name + ":" + url)`.
/// Eliminates duplicate `path` collisions (e.g. two providers sharing `./providers/shared.yaml`)
/// and remains stable when providers are reordered.
pub(crate) fn provider_cache_path(section: &str, provider_name: &str, url: &str) -> String {
    let prefix = if section == "proxy-providers" {
        "pp"
    } else {
        "rp"
    };
    let digest = format!(
        "{:x}",
        Sha256::digest(format!("{section}:{provider_name}:{url}").as_bytes())
    );
    format!("cockpit-{prefix}-{}.cache", &digest[..16])
}

/// Detect and parse raw bytes (auto-decompressing unlabeled gzip/zlib & stripping BOM)
/// into a native Clash/Mihomo profile document if `proxies` or `proxy-providers` exists.
#[allow(dead_code)]
pub fn document_bytes(bytes: &[u8]) -> Result<Option<Value>, String> {
    let decompressed = yaml_pre::decompress_if_needed(bytes)?;
    let Ok(text) = String::from_utf8(decompressed) else {
        return Ok(None);
    };
    document(&text)
}

/// Parse text (supporting UTF-8 BOM, Base64-encoded YAML, gzip-inside-Base64,
/// REALITY unquoted `short-id`, transitive `<<` merges, non-string YAML map keys,
/// and FlClash relaxed YAML fallback) into a native profile document if it declares
/// `proxies` or `proxy-providers`.
pub fn document(input: &str) -> Result<Option<Value>, String> {
    if input.len() > MAX_CONFIG {
        return Err("CATALOG_LIMIT".into());
    }
    let trimmed = input.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let decoded_str;
    let candidate = if trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"+/=_-\r\n \t".contains(&b))
    {
        let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
        decoded_str = super::b64(&compact).ok().and_then(|bytes| {
            let unpacked = yaml_pre::decompress_if_needed(&bytes).unwrap_or(bytes);
            String::from_utf8(unpacked).ok()
        });
        decoded_str.as_deref().unwrap_or(trimmed)
    } else {
        trimmed
    };

    let parsed = match yaml_pre::parse_yaml_to_json(candidate) {
        Ok(value) => value,
        Err(err) if err == "CATALOG_LIMIT" => return Err(err),
        Err(_) => return Ok(None),
    };
    let Value::Object(mapping) = parsed else {
        return Ok(None);
    };

    let mut object = Map::with_capacity(mapping.len());
    for (key, value) in mapping {
        let lower = key.to_ascii_lowercase();
        if key == lower || !object.contains_key(&lower) {
            object.insert(lower, value);
        }
    }
    let has_proxies = object.get("proxies").is_some_and(|v| !v.is_null());
    let has_providers = object.get("proxy-providers").is_some_and(|v| !v.is_null());
    let has_groups = object.get("proxy-groups").is_some_and(Value::is_array);
    let value = Value::Object(object);
    Ok((has_proxies || has_providers || has_groups).then_some(value))
}

pub fn envelope(
    profile: &NativeProfile,
    target: Value,
    selections: BTreeMap<String, String>,
) -> Value {
    if !profile.snapshot_id.is_empty() {
        return json!({"type":KIND,"tag":"account-node","profileId":profile.snapshot_id,"target":target,"selections":selections});
    }
    json!({"type":KIND, "tag":"account-node", "profile":profile,"target":target,"selections":selections})
}

pub fn valid_reference(value: &Value) -> bool {
    value["type"] == KIND
        && value["profileId"]
            .as_str()
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        && value["target"].is_object()
        && value["selections"].is_object()
}

pub async fn resolve(mut value: Value) -> Result<Value, String> {
    let item = if let Some(items) = value.as_array_mut() {
        if items.len() != 1 {
            return Ok(value);
        }
        &mut items[0]
    } else {
        &mut value
    };
    if item["type"] != KIND || item.get("profileId").is_none() {
        return Ok(value);
    }
    if !valid_reference(item) {
        return Err(ERROR.into());
    }
    let id = item["profileId"].as_str().ok_or(ERROR)?.to_owned();
    let profile: NativeProfile = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || {
            serde_json::from_slice(&assets::get(&id)?).map_err(|_| ERROR.to_owned())
        }),
    )
    .await
    .map_err(|_| "PROXY_ENGINE_TIMEOUT")?
    .map_err(|_| ERROR)??;
    profile.validate()?;
    item["profile"] = serde_json::to_value(profile).map_err(|_| ERROR)?;
    item.as_object_mut().ok_or(ERROR)?.remove("profileId");
    Ok(value)
}

pub fn from_outbound(
    value: &Value,
) -> Result<Option<(NativeProfile, Value, BTreeMap<String, String>)>, String> {
    let value = if let Some(items) = value.as_array() {
        if items.len() != 1 {
            return Ok(None);
        }
        &items[0]
    } else {
        value
    };
    if value["type"] != KIND {
        return Ok(None);
    }
    let mut profile: NativeProfile =
        serde_json::from_value(value["profile"].clone()).map_err(|_| ERROR)?;
    profile.validate()?;
    let target = value["target"].clone();
    if !target.is_object() {
        return Err(ERROR.into());
    }
    if let (Some(raw), Some(display)) = (target["name"].as_str(), target["displayName"].as_str()) {
        // The controller reports the provider's original name. A fixed-node
        // binding has enough context to show its unambiguous catalog label.
        profile.names.insert(raw.to_owned(), display.to_owned());
    }
    let selections = serde_json::from_value(value["selections"].clone()).map_err(|_| ERROR)?;
    Ok(Some((profile, target, selections)))
}

/// Preserve native routing semantics; host owns ingress, process control, and
/// FlClash/TUN coexistence overrides (`NetworkOptions::default()`).
#[allow(dead_code)]
pub fn configuration(
    profile: &NativeProfile,
    target: &Value,
    port: u16,
    username: &str,
    password: &str,
) -> Result<Value, String> {
    configuration_with_network(
        profile,
        target,
        port,
        username,
        password,
        &NetworkOptions::default(),
    )
}

/// Build runtime or inventory Mihomo configuration for a native profile with
/// explicit `NetworkOptions` applied (physical-NIC bypass, IP-literal DoH DNS,
/// `tun.enable=false`, `dns.enhanced-mode: normal`).
pub fn configuration_with_network(
    profile: &NativeProfile,
    target: &Value,
    port: u16,
    username: &str,
    password: &str,
    network: &NetworkOptions,
) -> Result<Value, String> {
    profile.validate()?;
    network.validate()?;
    let mut config = scoped_config(&profile.config, target);
    if !profile.unavailable_providers.is_empty() && target["inventory"] != true {
        if let Some(providers) = config["proxy-providers"].as_object_mut() {
            providers.retain(|name, _| !profile.unavailable_providers.contains(name));
        }
        if let Some(groups) = config["proxy-groups"].as_array_mut() {
            for group in groups {
                if let Some(uses) = group.get_mut("use").and_then(Value::as_array_mut) {
                    uses.retain(|v| {
                        v.as_str()
                            .is_none_or(|s| !profile.unavailable_providers.contains(s))
                    });
                }
            }
        }
    }
    let map = config.as_object_mut().ok_or(ERROR)?;
    for key in [
        "port",
        "socks-port",
        "redir-port",
        "tproxy-port",
        "listeners",
        "tunnels",
        "ss-config",
        "vmess-config",
        "tuic-server",
        "external-controller",
        "external-controller-tls",
        "external-controller-unix",
        "external-controller-pipe",
        "external-ui",
        "external-ui-url",
        "external-ui-name",
        "secret",
        "authentication",
        "skip-auth-prefixes",
        "iptables",
        "global-client-fingerprint",
    ] {
        map.remove(key);
    }
    map.insert("mixed-port".into(), json!(port));
    map.insert("bind-address".into(), json!("127.0.0.1"));
    map.insert("allow-lan".into(), json!(false));
    map.insert("authentication".into(), json!([format!("{username}:{password}")]));
    map.insert("skip-auth-prefixes".into(), json!([]));
    map.insert("tun".into(), json!({"enable": false}));
    map.insert(
        "profile".into(),
        json!({"store-selected": false, "store-fake-ip": false}),
    );
    map.insert("log-level".into(), json!("warning"));
    map.insert("tcp-concurrent".into(), json!(true));
    map.insert("find-process-mode".into(), json!("off"));
    map.insert("geo-auto-update".into(), json!(false));
    if map.get("proxy-groups").is_none_or(Value::is_null) {
        map.insert("proxy-groups".into(), json!([]));
    }
    if let Some(ntp) = map.get_mut("ntp").and_then(Value::as_object_mut) {
        ntp.insert("write-to-system".into(), json!(false));
    }

    if target["inventory"] == true {
        // Inventory mode NEVER retains `rule-providers` or user `rules` so Mihomo
        // fetches ONLY `proxy-providers` and never stalls on 17+ GitHub rulesets.
        map.remove("rule-providers");
        map.remove("sub-rules");
        strip_dns_rule_set_references(map);
        map.insert("mode".into(), json!("rule"));
        map.insert("rules".into(), json!(["MATCH,DIRECT"]));
        network.apply_to_mihomo_config(map, true);
        return Ok(config);
    }

    if target["rules"] != true {
        // Forced-node/group tunnels override `rules` with `MATCH,<entry>` (or `global`),
        // so `rule-providers` are unused and must be stripped along with any `rule-set:`
        // references in `dns`. Also default HTTP proxy-providers without an explicit
        // `proxy:` to `DIRECT` so provider refreshes never deadlock through `account-node`.
        map.remove("rule-providers");
        map.remove("sub-rules");
        strip_dns_rule_set_references(map);
        if let Some(providers) = map.get_mut("proxy-providers").and_then(Value::as_object_mut) {
            for provider in providers.values_mut() {
                if provider["type"] == "http"
                    && provider
                        .get("proxy")
                        .and_then(Value::as_str)
                        .is_none_or(|p| p.trim().is_empty())
                {
                    provider["proxy"] = json!("DIRECT");
                }
            }
        }
        if target["name"] == "GLOBAL" && !target["provider"].is_string() {
            map.insert("mode".into(), json!("global"));
            network.apply_to_mihomo_config(map, true);
            return Ok(config);
        }
        let entry = profile.entry();
        let mut group = json!({"name": entry, "type": "select", "empty-fallback": "REJECT"});
        if let Some(context) = target
            .get("context")
            .and_then(Value::as_str)
            .filter(|s| *s != "GLOBAL")
        {
            // Provider-local duplicate names resolve in the source group's order,
            // exactly as they do when selected inside Clash Verge / FlClash.
            group = map
                .get("proxy-groups")
                .and_then(Value::as_array)
                .and_then(|groups| groups.iter().find(|g| g["name"] == context))
                .cloned()
                .ok_or(ERROR)?;
            let name = target["name"].as_str().ok_or(ERROR)?;
            let members: Vec<Value> = group["proxies"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter(|v| v.as_str() == Some(name))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            group["name"] = json!(entry);
            group["type"] = json!("select");
            group["empty-fallback"] = json!("REJECT");
            group["proxies"] = json!(members);
            group["filter"] = json!(exact_provider_filter(name));
            group["default-selected"] = json!(name);
        } else if let Some(provider) = target.get("provider").and_then(Value::as_str) {
            let name = target["name"].as_str().ok_or(ERROR)?;
            group["use"] = json!([provider]);
            group["filter"] = json!(exact_provider_filter(name));
        } else {
            group["proxies"] = json!([target
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("REJECT")]);
        }
        let mut groups = map
            .get("proxy-groups")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        groups.push(group);
        map.insert("proxy-groups".into(), json!(groups));
        map.insert("rules".into(), json!([format!("MATCH,{entry}")]));
        map.insert("mode".into(), json!("rule"));
        network.apply_to_mihomo_config(map, true);
        return Ok(config);
    }

    network.apply_to_mihomo_config(map, false);
    Ok(config)
}

fn exact_provider_filter(name: &str) -> String {
    // Mihomo splits multiple group filters on a literal backtick before
    // compiling the patterns. A backtick in a node name must stay literal.
    format!("^{}$", regex::escape(name).replace('`', r"\x60"))
}

/// Build a lightweight Mihomo config for pooled high-concurrency batch latency
/// testing: contains ONLY `proxies`, `proxy-providers` (pointing to restored cache
/// files), `proxy-groups`, `rules: ["MATCH,DIRECT"]`, `unified-delay: true`,
/// `external-controller`, `secret`, and `network.apply_to_mihomo_config(&mut map, true)`.
/// ZERO `rule-providers`, ZERO `rules`, ZERO `tun`, ZERO `sniffer`, ZERO ingress ports.
pub fn configuration_for_batch_latency(
    profile: &NativeProfile,
    controller_addr: &str,
    secret: &str,
    network: &NetworkOptions,
) -> Result<String, String> {
    profile.validate()?;
    network.validate()?;
    if controller_addr.trim().is_empty() || secret.trim().is_empty() {
        return Err(ERROR.into());
    }

    let mut map = Map::new();
    map.insert("mode".into(), json!("rule"));
    map.insert("bind-address".into(), json!("127.0.0.1"));
    map.insert("allow-lan".into(), json!(false));
    map.insert("log-level".into(), json!("warning"));
    map.insert("unified-delay".into(), json!(true));
    map.insert("tcp-concurrent".into(), json!(true));
    map.insert("find-process-mode".into(), json!("off"));
    map.insert("geo-auto-update".into(), json!(false));
    map.insert(
        "profile".into(),
        json!({"store-selected": false, "store-fake-ip": false}),
    );
    map.insert("external-controller".into(), json!(controller_addr));
    map.insert("secret".into(), json!(secret));
    map.insert(
        "external-controller-cors".into(),
        json!({
            "allow-origins": ["http://cockpit.invalid"],
            "allow-private-network": false
        }),
    );

    if let Some(ipv6) = profile.config.get("ipv6").and_then(Value::as_bool) {
        map.insert("ipv6".into(), json!(ipv6));
    }
    if let Some(proxies) = profile.config.get("proxies").filter(|v| v.is_array()) {
        map.insert("proxies".into(), proxies.clone());
    } else {
        map.insert("proxies".into(), json!([]));
    }
    if let Some(providers) = profile
        .config
        .get("proxy-providers")
        .and_then(Value::as_object)
    {
        let mut filtered = providers.clone();
        if !profile.unavailable_providers.is_empty() {
            filtered.retain(|name, _| !profile.unavailable_providers.contains(name));
        }
        if !filtered.is_empty() {
            map.insert("proxy-providers".into(), Value::Object(filtered));
        }
    }
    if let Some(groups) = profile.config.get("proxy-groups").and_then(Value::as_array) {
        let mut cloned_groups = groups.clone();
        if !profile.unavailable_providers.is_empty() {
            for group in &mut cloned_groups {
                if let Some(uses) = group.get_mut("use").and_then(Value::as_array_mut) {
                    uses.retain(|v| {
                        v.as_str()
                            .is_none_or(|s| !profile.unavailable_providers.contains(s))
                    });
                }
            }
        }
        map.insert("proxy-groups".into(), Value::Array(cloned_groups));
    } else {
        map.insert("proxy-groups".into(), json!([]));
    }
    map.insert("rules".into(), json!(["MATCH,DIRECT"]));

    network.apply_to_mihomo_config(&mut map, true);
    serde_json::to_string(&Value::Object(map)).map_err(|_| ERROR.to_owned())
}

/// Remove `rule-set:` entries inside `dns` policy/filter sections whenever
/// `rule-providers` are intentionally stripped (inventory or forced-node/group mode).
fn strip_dns_rule_set_references(map: &mut Map<String, Value>) {
    let Some(dns) = map.get_mut("dns").and_then(Value::as_object_mut) else {
        return;
    };
    for policy_key in [
        "nameserver-policy",
        "proxy-server-nameserver-policy",
        "direct-nameserver-policy",
    ] {
        if let Some(policy) = dns.get_mut(policy_key).and_then(Value::as_object_mut) {
            policy.retain(|k, _| !k.to_ascii_lowercase().starts_with("rule-set:"));
        }
    }
    if let Some(filters) = dns.get_mut("fake-ip-filter").and_then(Value::as_array_mut) {
        filters.retain(|item| {
            item.as_str()
                .is_none_or(|s| !s.to_ascii_lowercase().starts_with("rule-set:"))
        });
    }
}

/// Forced-node/group and inventory connections do not evaluate the subscription's
/// routing table. Strip `rules`, `sub-rules`, and ALL `rule-providers` (plus DNS
/// `rule-set:` references) so profiles with 17+ GitHub rulesets never stall on
/// import, single-node probes, or forced-node tunnels.
fn scoped_config(original: &Value, target: &Value) -> Value {
    let mut config = original.clone();
    if target["rules"] == true && target["inventory"] != true {
        return config;
    }
    let map = config
        .as_object_mut()
        .expect("validated native configuration");
    map.remove("rules");
    map.remove("sub-rules");
    map.remove("rule-providers");
    strip_dns_rule_set_references(map);
    config
}

// Windows canonicalization can add a verbatim prefix to the selected root.
// Compare equivalent spellings before looking up the relative snapshot key.
fn resource_path(raw: &str) -> PathBuf {
    let path = raw.replace('\\', "/");
    if let Some(unc) = path.strip_prefix("//?/UNC/") {
        return PathBuf::from(format!("//{unc}"));
    }
    PathBuf::from(path.strip_prefix("//?/").unwrap_or(&path))
}

// The snapshot index uses paths relative to the chosen directory, with '/' as
// its separator. Clash configs commonly spell the same key as ./providers/a.yaml.
fn provider_path(raw: &str, roots: &[PathBuf]) -> Result<String, String> {
    let path = resource_path(raw);
    let relative = if path.is_absolute() {
        roots
            .iter()
            .find_map(|root| path.strip_prefix(root).ok())
            .ok_or("PROXY_PROFILE_DIRECTORY")?
    } else {
        &path
    };
    let mut parts = Vec::new();
    for part in relative.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(s) => {
                parts.push(s.to_str().ok_or("PROXY_PROFILE_RESOURCE")?)
            }
            std::path::Component::ParentDir if parts.pop().is_some() => {}
            _ => return Err("PROXY_PROFILE_RESOURCE".into()),
        }
    }
    Ok(parts.join("/"))
}

#[test]
fn provider_paths_match_the_private_snapshot_and_cannot_escape_it() {
    for raw in [
        "./providers/nodes.yaml",
        r".\providers\nodes.yaml",
        "unused/../providers/nodes.yaml",
    ] {
        assert_eq!(provider_path(raw, &[]).unwrap(), "providers/nodes.yaml");
    }
    assert_eq!(
        resource_path(r"\\?\C:\profiles"),
        resource_path(r"C:\profiles")
    );
    assert_eq!(
        resource_path(r"\\?\UNC\files\share"),
        resource_path(r"\\files\share")
    );
    let root = std::env::temp_dir().join("chosen");
    let file = root.join("providers/nodes.yaml");
    let roots = [root];
    assert_eq!(
        provider_path(file.to_str().unwrap(), &roots).unwrap(),
        "providers/nodes.yaml"
    );
    assert!(provider_path(file.to_str().unwrap(), &[]).is_err());
    assert!(provider_path("../private.yaml", &roots).is_err());
    assert!(provider_path(r".\providers\..\..\private.yaml", &roots).is_err());
}

fn relocate_files(value: &mut Value, roots: &[PathBuf]) -> Result<(), String> {
    match value {
        Value::Object(map) => {
            let kind = map
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            for (key, value) in map {
                if key == "path" && kind == "file" {
                    if let Some(raw) = value.as_str() {
                        *value = json!(provider_path(raw, roots)?);
                    }
                    continue;
                }
                let file_field = !kind.is_empty()
                    && [
                        "certificate",
                        "private-key",
                        "client-cert",
                        "client-key",
                        "ca",
                        "ca-str",
                        "config-path",
                    ]
                    .contains(&key.as_str())
                    && !(key == "private-key" && matches!(kind.as_str(), "wireguard" | "masque"));
                if file_field {
                    if let Some(text) = value.as_str().filter(|s| Path::new(s).is_absolute()) {
                        *value = json!(provider_path(text, roots)?);
                    }
                }
                relocate_files(value, roots)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                relocate_files(item, roots)?;
            }
        }
        _ => {}
    }
    Ok(())
}

async fn prepare(
    config: Value,
    directory: String,
    rules_name: String,
) -> Result<NativeProfile, String> {
    let cancel = assets::CancelOnDrop::new();
    let cancelled = cancel.0.clone();
    tokio::task::spawn_blocking(move || {
        prepare_sync(config, directory, rules_name, &cancelled)
    })
    .await
    .map_err(|_| ERROR)?
}

fn prepare_sync(
    mut config: Value,
    directory: String,
    rules_name: String,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<NativeProfile, String> {
    config = verge::normalize(config);
    let mut roots = Vec::new();
    let directory = if directory.trim().is_empty() {
        None
    } else {
        let canonical = PathBuf::from(&directory)
            .canonicalize()
            .map_err(|_| "PROXY_PROFILE_DIRECTORY")?;
        // Accept the explicitly selected spelling, too (e.g. /var vs /private/var).
        roots.push(resource_path(&directory));
        roots.push(resource_path(
            canonical.to_str().ok_or("PROXY_PROFILE_DIRECTORY")?,
        ));
        Some(canonical)
    };
    let files = directory
        .as_ref()
        .map(|p| assets::capture(p, cancelled))
        .transpose()?
        .unwrap_or_default();
    for section in ["proxy-providers", "rule-providers"] {
        if let Some(providers) = config.get_mut(section).and_then(Value::as_object_mut) {
            for (provider_name, provider) in providers.iter_mut() {
                if provider["type"] == "http" {
                    // Cache writes belong to the private engine, keyed deterministically by
                    // sha256(section:provider_name:url) so duplicate `path` entries never collide
                    // and cache keys remain stable across provider reorders.
                    let url = provider["url"].as_str().unwrap_or("");
                    provider["path"] = json!(provider_cache_path(section, provider_name, url));
                }
            }
        }
    }
    relocate_files(&mut config, &roots)?;
    for section in ["proxy-providers", "rule-providers"] {
        if let Some(entries) = config[section].as_object() {
            for provider in entries.values() {
                if provider["type"] != "file"
                    || provider["payload"]
                        .as_array()
                        .is_some_and(|p| !p.is_empty())
                {
                    continue;
                }
                if directory.is_none() {
                    return Err("PROXY_PROFILE_DIRECTORY".into());
                }
                let path = provider["path"].as_str().ok_or("PROXY_PROFILE_RESOURCE")?;
                if !files.contains_key(path) {
                    return Err("PROXY_PROFILE_RESOURCE".into());
                }
            }
        }
    }
    let profile = NativeProfile {
        snapshot_id: String::new(),
        config,
        files,
        resource_directory: directory
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        rules_name,
        names: BTreeMap::new(),
        members: BTreeMap::new(),
        unavailable_providers: BTreeSet::new(),
    };
    profile.validate()?;
    Ok(profile)
}

pub async fn restore(
    profile: &NativeProfile,
    directory: std::sync::Arc<engine::RuntimeDirectory>,
) -> Result<(), String> {
    assets::restore(profile.files.clone(), directory).await
}

/// Restore only `proxy-providers` cache/file assets (skipping `rule-providers` `.mrs`/`.yaml`
/// ruleset files) for fast, lightweight batch latency engine startup.
#[allow(dead_code)]
pub async fn restore_proxy_providers_only(
    profile: &NativeProfile,
    directory: std::sync::Arc<engine::RuntimeDirectory>,
) -> Result<(), String> {
    let referenced: HashSet<String> = profile
        .config
        .get("proxy-providers")
        .and_then(Value::as_object)
        .map(|providers| {
            providers
                .values()
                .filter_map(|p| p.get("path").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let subset: BTreeMap<String, String> = profile
        .files
        .iter()
        .filter(|(path, _)| referenced.contains(path.as_str()) || path.starts_with("cockpit-pp-"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if subset.is_empty() {
        return Ok(());
    }
    assets::restore(subset, directory).await
}

pub async fn inspect(
    config: Value,
    directory: String,
    rules_name: String,
) -> Result<ParsedCatalog, String> {
    inspect_mode(config, directory, rules_name, false).await
}

pub async fn inspect_mode(
    config: Value,
    directory: String,
    rules_name: String,
    refreshing: bool,
) -> Result<ParsedCatalog, String> {
    let profile = prepare(config, directory, rules_name).await?;
    inspect_profile(profile, refreshing).await
}

async fn inspect_profile(
    profile: NativeProfile,
    refreshing: bool,
) -> Result<ParsedCatalog, String> {
    let binary = engine::engine_path_async().await?;
    let target = json!({"rules": true, "inventory": true});
    let readiness_config = scoped_config(&profile.config, &target);
    let outbound = envelope(&profile, target, BTreeMap::new());
    let tunnel = engine::start_native_inspection(&binary, outbound).await?;
    let result = tokio::time::timeout(INVENTORY_TIMEOUT, async {
        let mut profile = profile;
        let controller = tunnel.controller();
        let stage = if refreshing {
            ProviderStage::Refresh
        } else {
            ProviderStage::Import
        };
        let providers = wait_providers(&tunnel, &readiness_config, stage).await?;
        let proxies = engine::native_request(&controller, "proxies", None).await?;
        profile.unavailable_providers = providers
            .iter()
            .filter(|(_, data)| data["proxies"].as_array().is_some_and(Vec::is_empty))
            .map(|(name, _)| name.clone())
            .collect();
        if !profile.unavailable_providers.is_empty() {
            check_remaining_providers(&profile, &proxies, &providers)?;
        }
        profile.files = assets::snapshot(tunnel.native_directory_lease()).await?;
        // Keep providers native, including their refresh interval and download
        // proxy. Captured files are bootstrap caches, as in Clash Verge / FlClash.
        tokio::task::spawn_blocking(move || catalog(profile, proxies, providers))
            .await
            .map_err(|_| ERROR)?
    })
    .await
    .map_err(|_| "CATALOG_TIMEOUT".to_owned())
    .and_then(|v| v);
    let stopped = tunnel.stop().await;
    result.and_then(|value| stopped.map(|_| value))
}

// /providers/proxies includes one synthetic provider for every group and
// duplicates all its members. Even a small include-all profile can exceed the
// controller response limit. Read just the declared providers, once per name.
pub(crate) async fn proxy_providers(
    controller: &engine::EngineController,
    config: &Value,
) -> Result<BTreeMap<String, Value>, String> {
    let client = engine::build_native_client()?;
    proxy_providers_with_client(&client, controller, config).await
}

async fn proxy_providers_with_client(
    client: &reqwest::Client,
    controller: &engine::EngineController,
    config: &Value,
) -> Result<BTreeMap<String, Value>, String> {
    let Some(providers) = config["proxy-providers"].as_object() else {
        return Ok(BTreeMap::new());
    };
    stream::iter(providers.keys().cloned())
        .map(|name| async move {
            let path = format!("providers/proxies/{}", urlencoding::encode(&name));
            let metadata = engine::native_request_with_client(client, controller, &path, None).await?;
            Ok((name, metadata))
        })
        .buffer_unordered(4)
        .try_collect()
        .await
}

// Without another real node, Mihomo may populate an empty group with
// COMPATIBLE (direct). Never publish such a substitution as a working import.
fn check_remaining_providers(
    profile: &NativeProfile,
    proxies: &Value,
    providers: &BTreeMap<String, Value>,
) -> Result<(), String> {
    let loaded = profile.config["proxies"]
        .as_array()
        .is_some_and(|items| !items.is_empty())
        || providers.len() > profile.unavailable_providers.len();
    if !loaded {
        return Err("CATALOG_DOWNLOAD".into());
    }
    for group in profile.config["proxy-groups"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let affected = group["include-all"] == true
            || group["include-all-providers"] == true
            || group["use"].as_array().is_some_and(|uses| {
                uses.iter()
                    .filter_map(Value::as_str)
                    .any(|name| profile.unavailable_providers.contains(name))
            });
        let name = group["name"].as_str().ok_or(ERROR)?;
        if affected
            && !proxies["proxies"][name]["all"]
                .as_array()
                .is_some_and(|members| {
                    members.iter().filter_map(Value::as_str).any(|member| {
                        !crate::modules::codex_proxy_catalog_binding::is_builtin_name(member)
                    })
                })
        {
            return Err("CATALOG_DOWNLOAD".into());
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ProviderStage {
    Import,
    Refresh,
    Connection,
}

/// Listening sockets precede provider initialization in Mihomo. Both import and
/// account startup wait for native readiness under their caller's deadline.
/// Tolerates partial `proxy-providers` failure during import/connection if at least
/// 1 provider succeeds (or inline `proxies` exist), preventing one dead provider
/// from aborting all nodes; refreshes stay strict so broken updates never overwrite
/// a good snapshot.
pub(crate) async fn wait_providers(
    tunnel: &engine::NodeTunnel,
    config: &Value,
    stage: ProviderStage,
) -> Result<BTreeMap<String, Value>, String> {
    wait_providers_for_target(tunnel, config, None, stage).await
}

pub(crate) async fn wait_providers_for_target(
    tunnel: &engine::NodeTunnel,
    config: &Value,
    target: Option<&Value>,
    stage: ProviderStage,
) -> Result<BTreeMap<String, Value>, String> {
    let has_proxy_providers = config["proxy-providers"]
        .as_object()
        .is_some_and(|entries| !entries.is_empty());
    let has_rule_providers = config["rule-providers"]
        .as_object()
        .is_some_and(|entries| !entries.is_empty());
    if !has_proxy_providers && !has_rule_providers {
        return Ok(BTreeMap::new());
    }

    let is_inventory = stage != ProviderStage::Connection || target.is_none_or(|t| t["inventory"] == true);
    let required_provider = target
        .filter(|t| t["inventory"] != true && t["rules"] != true)
        .and_then(|t| t.get("provider"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let partial_grace = if is_inventory {
        PARTIAL_PROVIDER_GRACE
    } else {
        RUNTIME_PARTIAL_PROVIDER_GRACE
    };

    let has_inline_proxies = config["proxies"]
        .as_array()
        .is_some_and(|items| !items.is_empty());
    let controller = tunnel.controller();
    let client = engine::build_native_client()?;
    let mut first_proxy_success: Option<Instant> = None;

    loop {
        let response = match proxy_providers_with_client(&client, &controller, config).await {
            Ok(value) => value,
            Err(error) => {
                if !tunnel.is_running() || error == "CATALOG_LIMIT" {
                    return Err(error);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };

        let mut proxy_total = 0usize;
        let mut proxy_ready = 0usize;
        let mut proxy_failed = 0usize;
        let mut last_proxy_err: &'static str = "CATALOG_DOWNLOAD";
        let mut required_provider_ready = false;

        if let Some(entries) = config["proxy-providers"].as_object() {
            proxy_total = entries.len();
            for (name, provider) in entries {
                let failed = tunnel.native_provider_failed("proxy", name);
                let payload = provider["payload"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty());
                let entry = response.get(name).unwrap_or(&Value::Null);
                let has_nodes = entry["proxies"]
                    .as_array()
                    .is_some_and(|nodes| !nodes.is_empty());
                let updated = entry["updatedAt"]
                    .as_str()
                    .is_some_and(|time| !time.starts_with("0001-") && !time.is_empty());
                let cache_ok = if provider["type"] == "http" {
                    let path = provider["path"].as_str().ok_or(ERROR)?;
                    tokio::fs::try_exists(tunnel.native_directory().join(path))
                        .await
                        .unwrap_or(false)
                } else {
                    true
                };

                if failed {
                    let err = if provider["type"] == "http" {
                        "CATALOG_DOWNLOAD"
                    } else {
                        "PROXY_PROFILE_RESOURCE"
                    };
                    if required_provider == Some(name.as_str()) {
                        return Err(err.into());
                    }
                    if stage == ProviderStage::Refresh
                        || (provider["type"] != "http" && !payload)
                    {
                        return Err(err.into());
                    }
                    proxy_failed += 1;
                    last_proxy_err = err;
                } else if has_nodes
                    && (updated || !matches!(provider["type"].as_str(), Some("http" | "file")))
                    && cache_ok
                {
                    proxy_ready += 1;
                    if required_provider == Some(name.as_str()) {
                        required_provider_ready = true;
                    }
                }
            }
        }

        if required_provider.is_some() && required_provider_ready && !has_rule_providers {
            return Ok(response);
        }

        if proxy_ready > 0 && first_proxy_success.is_none() {
            first_proxy_success = Some(Instant::now());
        }

        let mut rules_settled = true;
        if has_rule_providers {
            let rule_providers =
                engine::native_request_with_client(&client, &controller, "providers/rules", None)
                    .await?;
            if let Some(entries) = config["rule-providers"].as_object() {
                for (name, provider) in entries {
                    let failed = tunnel.native_provider_failed("rule", name);
                    let payload = provider["payload"]
                        .as_array()
                        .is_some_and(|a| !a.is_empty());
                    if failed && (stage == ProviderStage::Refresh || !payload) {
                        return Err(if provider["type"] == "http" {
                            "CATALOG_DOWNLOAD"
                        } else {
                            "PROXY_PROFILE_RESOURCE"
                        }
                        .into());
                    }
                    if !failed && matches!(provider["type"].as_str(), Some("http" | "file")) {
                        rules_settled &= rule_providers["providers"][name]["updatedAt"]
                            .as_str()
                            .is_some_and(|time| !time.starts_with("0001-") && !time.is_empty());
                    }
                    if provider["type"] == "http" && !failed {
                        let path = provider["path"].as_str().ok_or(ERROR)?;
                        rules_settled &= tokio::fs::try_exists(tunnel.native_directory().join(path))
                            .await
                            .unwrap_or(false);
                    }
                }
            }
        }

        let proxies_all_settled = proxy_ready + proxy_failed >= proxy_total;
        let partial_grace_elapsed = stage != ProviderStage::Refresh
            && first_proxy_success.is_some_and(|since| since.elapsed() >= partial_grace);

        if rules_settled && (proxies_all_settled || (proxy_ready > 0 && partial_grace_elapsed)) {
            if proxy_total > 0 && proxy_ready == 0 && !has_inline_proxies {
                return Err(last_proxy_err.into());
            }
            if proxy_failed > 0 || proxy_ready < proxy_total {
                let incomplete = proxy_total.saturating_sub(proxy_ready);
                crate::modules::logger::log_warn(&format!(
                    "[NativeProfile] partial_proxy_providers_ready: ready={proxy_ready}, total={proxy_total}, incomplete={incomplete}"
                ));
            }
            return Ok(response);
        }

        if !tunnel.is_running() {
            return Err(ERROR.into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn is_builtin_proxy_target(name: &str, metadata: &Value) -> bool {
    matches!(
        name,
        "DIRECT" | "REJECT" | "REJECT-DROP" | "PASS" | "PASS-RULE" | "COMPATIBLE"
    ) || matches!(
        metadata["type"].as_str(),
        Some("Direct" | "Reject" | "RejectDrop" | "Pass" | "Compatible" | "Dns")
    )
}

fn catalog(
    mut profile: NativeProfile,
    proxies: Value,
    providers: BTreeMap<String, Value>,
) -> Result<ParsedCatalog, String> {
    let mut nodes = Vec::new();
    let mut groups = Vec::new();
    let entry = profile.entry();

    // Index original YAML proxy-groups order and `hidden` metadata so the UI shows
    // groups in the author's exact order and distinguishes hidden auto-groups.
    let mut group_order: HashMap<String, usize> = HashMap::new();
    let mut group_hidden: HashMap<String, bool> = HashMap::new();
    if let Some(cfg_groups) = profile.config["proxy-groups"].as_array() {
        for (idx, g) in cfg_groups.iter().enumerate() {
            if let Some(gname) = g["name"].as_str() {
                group_order.entry(gname.to_owned()).or_insert(idx);
                if let Some(h) = g.get("hidden").and_then(Value::as_bool) {
                    group_hidden.insert(gname.to_owned(), h);
                }
            }
        }
    }

    for (name, proxy) in proxies["proxies"].as_object().ok_or(ERROR)? {
        if name == &entry {
            continue;
        }
        let name = label(name)?;
        profile.names.insert(name.clone(), name.clone());
        if let Some(members) = proxy["all"].as_array() {
            let member_list: Vec<String> = members
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            profile.members.insert(name.clone(), member_list.clone());
            let raw_type = proxy["type"].as_str().unwrap_or("");
            let kind = match raw_type {
                "Selector" => "select",
                "URLTest" => "url-test",
                "Fallback" => "fallback",
                "LoadBalance" => "load-balance",
                "Relay" => "relay",
                _ => "native",
            };
            let hidden = proxy
                .get("hidden")
                .and_then(Value::as_bool)
                .or_else(|| group_hidden.get(&name).copied())
                .unwrap_or(false);
            groups.push(ParsedGroup {
                id: super::id("group", &name),
                name: name.clone(),
                kind: kind.into(),
                members: member_list,
                url: proxy["testUrl"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                interval: None,
                tolerance: None,
                error: None,
                native: Some(json!({
                    "default-selected": proxy["now"],
                    "group-type": raw_type,
                    "hidden": hidden
                })),
            });
        } else {
            // Exclude Mihomo built-in pseudo-targets (`DIRECT`, `REJECT`, `REJECT-DROP`,
            // `PASS`, `COMPATIBLE`, `Dns`) from the user's selectable proxy `nodes`.
            if is_builtin_proxy_target(&name, proxy) {
                continue;
            }
            nodes.push(node(&name, name.clone(), None, proxy));
        }
    }

    // Preserve user's configured group order (placing GLOBAL/unlisted groups last).
    groups.sort_by_key(|g| {
        if g.name == "GLOBAL" {
            (2usize, usize::MAX)
        } else if let Some(&idx) = group_order.get(&g.name) {
            (0usize, idx)
        } else {
            (1usize, usize::MAX)
        }
    });

    let mut occupied: HashSet<String> = profile.names.keys().cloned().collect();
    let mut unnamed = BTreeMap::new();
    for (provider, data) in providers {
        let Some(provider_proxies) = data["proxies"].as_array() else {
            continue;
        };
        for (index, proxy) in provider_proxies.iter().enumerate() {
            let raw = proxy["name"].as_str().ok_or(ERROR)?;
            if !raw.is_empty() && is_builtin_proxy_target(raw, proxy) {
                continue;
            }
            let mut display = if raw.is_empty() {
                label(&format!("{provider} · #{}", index + 1))?
            } else {
                label(raw)?
            };
            if !occupied.insert(display.clone()) {
                display = label(&format!("{raw} ({provider})"))?;
                let mut dup_idx = 2usize;
                while !occupied.insert(display.clone()) {
                    display = label(&format!("{raw} ({provider} {dup_idx})"))?;
                    dup_idx += 1;
                }
            }
            if raw.is_empty() {
                unnamed.insert(provider.clone(), display.clone());
            }
            profile
                .names
                .entry(raw.to_owned())
                .or_insert_with(|| display.clone());
            nodes.push(node(
                &display,
                raw.to_owned(),
                Some(provider.clone()),
                proxy,
            ));
        }
    }
    // Some provider link formats have no fragment. The selector API really
    // uses "" for those nodes. Only the picker needs a nonempty display name.
    if !unnamed.is_empty() {
        for group in &mut groups {
            if !group.members.iter().any(String::is_empty) {
                continue;
            }
            let definition = profile.config["proxy-groups"]
                .as_array()
                .and_then(|list| list.iter().find(|entry| entry["name"] == group.name));
            let display = definition
                .and_then(|g| g["use"].as_array())
                .and_then(|names| {
                    names
                        .iter()
                        .filter_map(Value::as_str)
                        .find_map(|key| unnamed.get(key))
                })
                .or_else(|| unnamed.values().next())
                .ok_or(ERROR)?;
            for member in group.members.iter_mut().filter(|name| name.is_empty()) {
                member.clone_from(display);
            }
            if let Some(native) = &mut group.native {
                native["unnamed"] = json!(display);
                if native["default-selected"] == "" {
                    native["default-selected"] = json!(display);
                }
            }
        }
    }

    let mut name = if profile.rules_name.is_empty() {
        "Mihomo".to_owned()
    } else {
        profile.rules_name.clone()
    };
    while nodes.iter().any(|n| n.name == name) || groups.iter().any(|g| g.name == name) {
        name.push_str(" · Mihomo");
    }
    nodes.push(ParsedNode {
        id: super::id("native", "rules"),
        name,
        protocol: "profile".into(),
        outbound: Some(json!({"type": "mihomo-profile-ref", "rules": true})),
        error: None,
    });
    profile.snapshot_id = assets::put(&serde_json::to_vec(&profile).map_err(|_| ERROR)?)?;
    Ok(ParsedCatalog {
        nodes,
        groups,
        native: Some(profile),
    })
}

fn label(value: &str) -> Result<String, String> {
    if value.is_empty() || value.len() > 8192 {
        return Err(ERROR.into());
    }
    Ok(value.to_owned())
}

fn node(label: &str, name: String, provider: Option<String>, metadata: &Value) -> ParsedNode {
    ParsedNode {
        id: super::id("node", label),
        name: label.into(),
        protocol: metadata["type"]
            .as_str()
            .unwrap_or("native")
            .to_ascii_lowercase(),
        outbound: Some(json!({"type": "mihomo-profile-ref", "name": name, "provider": provider})),
        error: None,
    }
}

pub fn binding_target(
    catalog: &ParsedCatalog,
    item_id: &str,
    choices: &BTreeMap<String, String>,
) -> Result<(Value, BTreeMap<String, String>), String> {
    let target = if let Some(node) = catalog.nodes.iter().find(|n| n.id == item_id) {
        let mut target = node.outbound.clone().ok_or(ERROR)?;
        if target["provider"].is_string() && target["name"] != node.name {
            target["displayName"] = json!(node.name);
        }
        target
    } else {
        json!({"name": catalog.groups.iter().find(|g| g.id == item_id).ok_or(ERROR)?.name})
    };
    let mut selections = BTreeMap::new();
    for group in &catalog.groups {
        if group.kind != "select" {
            continue;
        }
        let choice = if let Some(choice) = choices.get(&group.id) {
            if !group.members.contains(choice) {
                return Err("PROXY_RESOURCE_SELECTION_REQUIRED".into());
            }
            Some(choice.as_str())
        } else {
            group
                .native
                .as_ref()
                .and_then(|g| g["default-selected"].as_str())
                .filter(|choice| !choice.trim().is_empty())
        };
        if let Some(choice) = choice {
            let raw = if group
                .native
                .as_ref()
                .is_some_and(|g| g["unnamed"] == choice)
            {
                ""
            } else {
                choice
            };
            selections.insert(group.name.clone(), raw.to_owned());
        }
    }
    Ok((target, selections))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// Build a fully redacted synthetic fixture mirroring the structural complexity
    /// of real multi-provider global configs (0 inline proxies, 7 HTTP providers with
    /// duplicate `path`, 11 anchors, 63 transitive merges, `OT_FILTER` negative
    /// lookahead, SMP Unicode group names, `dns.hosts`, mixed int/string sniffer ports,
    /// `tun.enable: true`, `rule-providers` + `rules`).
    fn synthetic_global_config_yaml() -> String {
        let mut yaml = String::from(
            r#"# Synthetic redacted global profile fixture (zero real URLs or secrets)
mixed-port: 7890
allow-lan: false
mode: rule
log-level: info
ipv6: true
unified-delay: true
tcp-concurrent: true
global-client-fingerprint: chrome

SUBS: &SUBS [Provider_01 ,Provider_02 ,Provider_03 ,Provider_04 ,Provider_05 ,Provider_06 ,Provider_07]
FILTER: &FILTER "(?i)expire|traffic|reset|domain|info"
AI_FILTER: &AI_FILTER "(?i)expire|traffic|reset|HK|CN"
OT_FILTER: &OT_FILTER "^(?i)(?!.*(HK|US|JP|SG|TW|KR|UK|DE)).*$"
HEALTH_CHECK: &HEALTH_CHECK
  { url: https://cp.cloudflare.com/generate_204, interval: 300, timeout: 3000, lazy: true }
AUTO_T: &AUTO_T { <<: *HEALTH_CHECK, type: url-test, tolerance: 80, enable: true, exclude-filter: *FILTER }
FALLBACK_T: &FALLBACK_T { <<: *HEALTH_CHECK, type: fallback, tolerance: 80, enable: true, exclude-filter: *FILTER }
SELECT_T: &SELECT_T { type: select, exclude-filter: *FILTER }
_default_mrs_domain: &_default_mrs_domain { type: http, behavior: domain, format: mrs, interval: 86400 }
_default_mrs_ip: &_default_mrs_ip { type: http, behavior: ipcidr, format: mrs, interval: 86400 }
_default_yaml_classical: &_default_yaml_classical { type: http, behavior: classical, format: yaml, interval: 86400 }

proxy-providers:
  Provider_01: { type: http, url: https://p1.invalid/sub, path: ./providers/p1.yaml, interval: 3600, override: { additional-suffix: " [P1]" } }
  Provider_02: { type: http, url: https://p2.invalid/sub, path: ./providers/p2.yaml, interval: 3600, override: { additional-suffix: " [P2]" } }
  Provider_03: { type: http, url: https://p3.invalid/sub, path: ./providers/p3.yaml, interval: 3600, override: { additional-suffix: " [P3]" } }
  Provider_04: { type: http, url: https://p4.invalid/sub, path: ./providers/p4.yaml, interval: 3600, override: { additional-suffix: " [P4]" } }
  Provider_05: { type: http, url: https://p5.invalid/sub, path: ./providers/shared_01_7.yaml, interval: 3600, override: { additional-suffix: " [P5]" } }
  Provider_06: { type: http, url: https://p6.invalid/sub, path: ./providers/p6.yaml, interval: 3600, override: { additional-suffix: " [P6]" } }
  Provider_07: { type: http, url: https://p7.invalid/sub, path: ./providers/shared_01_7.yaml, interval: 3600, override: { additional-suffix: " [P7]" } }

sniffer:
  enable: true
  parse-pure-ip: true
  sniff:
    HTTP:
      ports: [80, 8080-8880]

tun:
  enable: true
  stack: mixed

dns:
  enable: true
  listen: 0.0.0.0:1053
  enhanced-mode: fake-ip
  fake-ip-range: 198.18.0.1/16
  hosts:
    test.invalid: 127.0.0.1
  nameserver-policy:
    "rule-set:cn_domain":
      - https://223.5.5.5/dns-query

rule-providers:
  cn_domain: { <<: *_default_mrs_domain, url: https://rules.invalid/cn.mrs, path: ./ruleset/cn.mrs }
  telegram: { <<: *_default_mrs_domain, url: https://rules.invalid/tg.mrs, path: ./ruleset/telegram.mrs }
  telegram_ip: { <<: *_default_mrs_ip, url: https://rules.invalid/tg_ip.mrs, path: ./ruleset/telegram.mrs }
  custom_classical: { <<: *_default_yaml_classical, url: https://rules.invalid/custom.yaml, path: ./ruleset/custom.yaml }

proxy-groups:
  - { name: "𝑭𝑰𝑵𝑨𝑳", <<: *SELECT_T, proxies: ["𝑪𝒐𝒓𝒆 𝑷𝒐𝒐𝒍", "𝑨𝑰-𝑶𝒏𝒍𝒚", "DIRECT"], icon: https://icons.invalid/final.png }
  - { name: "𝑪𝒐𝒓𝒆 𝑷𝒐𝒐𝒍", <<: *AUTO_T, use: *SUBS, hidden: true }
  - { name: "𝑨𝑰-𝑶𝒏𝒍𝒚", <<: *FALLBACK_T, use: *SUBS, exclude-filter: *AI_FILTER }
  - { name: "𝑶𝒕𝒉𝒆𝒓𝒔", <<: *AUTO_T, use: *SUBS, filter: *OT_FILTER, hidden: true }
"#,
        );
        // Add 53 more merged groups to reach 63 total `<<` merges (2 template + 4 rule-providers + 4 + 53 = 63).
        for i in 0..53 {
            yaml.push_str(&format!(
                "  - {{ name: \"𝑮𝒓𝒐𝒖𝒑-{i}\", <<: *AUTO_T, use: *SUBS, hidden: true }}\n"
            ));
        }
        yaml.push_str("rules:\n  - RULE-SET,cn_domain,DIRECT\n  - MATCH,𝑭𝑰𝑵𝑨𝑳\n");
        yaml
    }

    #[test]
    fn parses_redacted_global_config_and_hashes_duplicate_provider_paths_deterministically() {
        let yaml = synthetic_global_config_yaml();
        let doc = document(&yaml).unwrap().expect("must detect native profile");
        assert!(doc.get("proxies").is_none());
        assert_eq!(doc["proxy-providers"].as_object().unwrap().len(), 7);
        assert_eq!(doc["proxy-groups"].as_array().unwrap().len(), 57);

        let ai_group = &doc["proxy-groups"][2];
        assert_eq!(ai_group["name"], "𝑨𝑰-𝑶𝒏𝒍𝒚");
        assert_eq!(ai_group["type"], "fallback");
        assert_eq!(ai_group["interval"], 300);
        assert_eq!(ai_group["exclude-filter"], "(?i)expire|traffic|reset|HK|CN");

        let others = &doc["proxy-groups"][3];
        assert_eq!(others["filter"], "^(?i)(?!.*(HK|US|JP|SG|TW|KR|UK|DE)).*$");

        let cancel = AtomicBool::new(false);
        let profile = prepare_sync(doc, String::new(), "PROFILE".into(), &cancel).unwrap();

        // Duplicate `path: ./providers/shared_01_7.yaml` on Provider_05 & Provider_07 must hash
        // to distinct, deterministic `cockpit-pp-<16hex>.cache` paths.
        let p5 = profile.config["proxy-providers"]["Provider_05"]["path"]
            .as_str()
            .unwrap();
        let p7 = profile.config["proxy-providers"]["Provider_07"]["path"]
            .as_str()
            .unwrap();
        assert!(p5.starts_with("cockpit-pp-") && p5.ends_with(".cache"));
        assert!(p7.starts_with("cockpit-pp-") && p7.ends_with(".cache"));
        assert_ne!(p5, p7);
        assert_eq!(
            p5,
            provider_cache_path("proxy-providers", "Provider_05", "https://p5.invalid/sub")
        );

        // Duplicate rule-provider `path: ./ruleset/telegram.mrs` also gets distinct deterministic paths.
        let tg = profile.config["rule-providers"]["telegram"]["path"]
            .as_str()
            .unwrap();
        let tg_ip = profile.config["rule-providers"]["telegram_ip"]["path"]
            .as_str()
            .unwrap();
        assert_ne!(tg, tg_ip);
        assert!(tg.starts_with("cockpit-rp-"));
    }

    #[test]
    fn inventory_and_batch_latency_configs_strip_rule_providers_tun_and_sniffer() {
        let yaml = synthetic_global_config_yaml();
        let doc = document(&yaml).unwrap().unwrap();
        let cancel = AtomicBool::new(false);
        let profile = prepare_sync(doc, String::new(), "PROFILE".into(), &cancel).unwrap();

        let follow_net = NetworkOptions {
            tun_bypass_mode: Some("follow_system".into()),
            ..Default::default()
        };

        // 1. Inventory mode config MUST strip `rule-providers`, `rules`, `tun`, `sniffer`,
        //    and `dns.nameserver-policy` rule-set references!
        let inv = configuration_with_network(
            &profile,
            &json!({"rules": true, "inventory": true}),
            17890,
            "user",
            "pass",
            &follow_net,
        )
        .unwrap();
        assert!(inv.get("rule-providers").is_none());
        assert!(inv.get("global-client-fingerprint").is_none());
        assert_eq!(inv["rules"], json!(["MATCH,DIRECT"]));
        assert_eq!(inv["tun"], json!({"enable": false}));
        assert_eq!(inv["sniffer"], json!({"enable": false}));
        assert_eq!(inv["dns"]["enhanced-mode"], json!("normal"));
        assert!(inv["dns"].get("listen").is_none());
        assert!(inv["dns"]["nameserver-policy"]
            .as_object()
            .unwrap()
            .is_empty());
        assert_eq!(inv["proxy-providers"].as_object().unwrap().len(), 7);

        // 2. Batch latency config MUST have ONLY proxies/proxy-providers/proxy-groups,
        //    MATCH,DIRECT, unified-delay, external-controller, secret, ZERO rule-providers,
        //    ZERO ingress ports, ZERO tun/sniffer!
        let batch_raw = configuration_for_batch_latency(
            &profile,
            "127.0.0.1:49999",
            "secret-token",
            &follow_net,
        )
        .unwrap();
        let batch: Value = serde_json::from_str(&batch_raw).unwrap();
        assert_eq!(batch["external-controller"], "127.0.0.1:49999");
        assert_eq!(batch["secret"], "secret-token");
        assert_eq!(batch["unified-delay"], true);
        assert_eq!(batch["rules"], json!(["MATCH,DIRECT"]));
        assert_eq!(batch["tun"], json!({"enable": false}));
        assert_eq!(batch["sniffer"], json!({"enable": false}));
        assert!(batch.get("rule-providers").is_none());
        assert!(batch.get("global-client-fingerprint").is_none());
        assert!(batch.get("mixed-port").is_none());
        assert!(batch.get("port").is_none());
        assert!(batch.get("socks-port").is_none());
        assert_eq!(batch["proxy-providers"].as_object().unwrap().len(), 7);
        assert_eq!(batch["proxy-groups"].as_array().unwrap().len(), 57);
    }

    #[test]
    fn catalog_excludes_builtins_and_preserves_modern_protocols_and_group_order() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::modules::account::TEST_DATA_DIR_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_test = std::env::var_os("COCKPIT_TOOLS_TEST_DATA_DIR");
        let prev_data = std::env::var_os("COCKPIT_TOOLS_DATA_DIR");
        std::env::set_var("COCKPIT_TOOLS_TEST_DATA_DIR", dir.path());
        std::env::set_var("COCKPIT_TOOLS_DATA_DIR", dir.path());

        let yaml = synthetic_global_config_yaml();
        let doc = document(&yaml).unwrap().unwrap();
        let cancel = AtomicBool::new(false);
        let profile = prepare_sync(doc, String::new(), "GlobalProfile".into(), &cancel).unwrap();

        // Simulate Mihomo `/proxies` and `/providers/proxies` responses containing
        // built-in pseudo-targets plus modern v1.19+ nodes (anytls, vless mlkem768, hy2 mport).
        let proxies_resp = json!({
            "proxies": {
                "DIRECT": { "type": "Direct" },
                "REJECT": { "type": "Reject" },
                "REJECT-DROP": { "type": "RejectDrop" },
                "PASS": { "type": "Pass" },
                "COMPATIBLE": { "type": "Compatible" },
                "GLOBAL": { "type": "Selector", "all": ["DIRECT", "𝑭𝑰𝑵𝑨𝑳"], "now": "𝑭𝑰𝑵𝑨𝑳" },
                "𝑨𝑰-𝑶𝒏𝒍𝒚": { "type": "Fallback", "all": ["🇺🇸 VLESS-MLKEM [P1]"], "now": "🇺🇸 VLESS-MLKEM [P1]" },
                "𝑭𝑰𝑵𝑨𝑳": { "type": "Selector", "all": ["𝑪𝒐𝒓𝒆 𝑷𝒐𝒐𝒍", "𝑨𝑰-𝑶𝒏𝒍𝒚", "DIRECT"], "now": "𝑪𝒐𝒓𝒆 𝑷𝒐𝒐𝒍" },
                "𝑪𝒐𝒓𝒆 𝑷𝒐𝒐𝒍": { "type": "URLTest", "all": ["🇭🇰 AnyTLS [P1]", "🇯🇵 Hy2-Hop [P2]"], "now": "🇭🇰 AnyTLS [P1]", "hidden": true }
            }
        });
        let providers_resp = BTreeMap::from([
            (
                "Provider_01".to_owned(),
                json!({
                    "proxies": [
                        { "name": "🇭🇰 AnyTLS [P1]", "type": "AnyTLS" },
                        { "name": "🇺🇸 VLESS-MLKEM [P1]", "type": "Vless" },
                        { "name": "Shared Node", "type": "Hysteria2" }
                    ]
                }),
            ),
            (
                "Provider_02".to_owned(),
                json!({
                    "proxies": [
                        { "name": "🇯🇵 Hy2-Hop [P2]", "type": "Hysteria2" },
                        { "name": "Shared Node", "type": "AnyTLS" }
                    ]
                }),
            ),
        ]);

        let parsed = catalog(profile, proxies_resp, providers_resp).unwrap();

        // Restore env before assertions so panic cannot poison env.
        match prev_test {
            Some(v) => std::env::set_var("COCKPIT_TOOLS_TEST_DATA_DIR", v),
            None => std::env::remove_var("COCKPIT_TOOLS_TEST_DATA_DIR"),
        }
        match prev_data {
            Some(v) => std::env::set_var("COCKPIT_TOOLS_DATA_DIR", v),
            None => std::env::remove_var("COCKPIT_TOOLS_DATA_DIR"),
        }

        // Built-in pseudo-targets MUST NOT appear in selectable `nodes`.
        for builtin in ["DIRECT", "REJECT", "REJECT-DROP", "PASS", "COMPATIBLE"] {
            assert!(
                !parsed.nodes.iter().any(|n| n.name == builtin),
                "built-in {builtin} must not pollute selectable nodes"
            );
        }

        // Provider nodes + synthetic rules profile node present, with duplicate name deduplicated.
        assert!(parsed.nodes.iter().any(|n| n.name == "🇭🇰 AnyTLS [P1]" && n.protocol == "anytls"));
        assert!(parsed.nodes.iter().any(|n| n.name == "🇺🇸 VLESS-MLKEM [P1]" && n.protocol == "vless"));
        assert!(parsed.nodes.iter().any(|n| n.name == "🇯🇵 Hy2-Hop [P2]" && n.protocol == "hysteria2"));
        assert!(parsed.nodes.iter().any(|n| n.name == "Shared Node"));
        assert!(parsed.nodes.iter().any(|n| n.name == "Shared Node (Provider_02)"));

        // Groups MUST preserve YAML order (`𝑭𝑰𝑵𝑨𝑳`, `𝑪𝒐𝒓𝒆 𝑷𝒐𝒐𝒍`, `𝑨𝑰-𝑶𝒏𝒍𝒚`, `GLOBAL`) and `hidden` metadata!
        let group_names: Vec<&str> = parsed.groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(group_names, vec!["𝑭𝑰𝑵𝑨𝑳", "𝑪𝒐𝒓𝒆 𝑷𝒐𝒐𝒍", "𝑨𝑰-𝑶𝒏𝒍𝒚", "GLOBAL"]);
        assert_eq!(parsed.groups[0].native.as_ref().unwrap()["hidden"], false);
        assert_eq!(parsed.groups[1].native.as_ref().unwrap()["hidden"], true);
    }

    #[test]
    fn parses_modern_provider_yaml_with_anytls_mlkem_hy2_ech_and_null_fields() {
        let provider_yaml = r#"
proxies:
  - name: "🇭🇰 AnyTLS | 50% !VIP"
    type: anytls
    server: any.invalid
    port: 443
    password: secret
    sni: any.invalid
    alpn: [h2, http/1.1]
    client-fingerprint: chrome
    skip-cert-verify: false
    udp: true
  - name: "🇺🇸 VLESS Reality MLKEM"
    type: vless
    server: vless.invalid
    port: 443
    uuid: 00000000-0000-4000-8000-000000000001
    flow: null
    alterId: 0
    cipher: auto
    encryption: none
    tls: true
    servername: sni.invalid
    reality-opts:
      public-key: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA
      short-id: 0123
      support-x25519mlkem768: true
    ech-opts:
      enable: true
      query-server-name: ech.invalid
  - name: "🇯🇵 Hy2 Hop"
    type: hysteria2
    server: hy2.invalid
    port: 443
    ports: "20000-30000"
    mport: "20000-30000"
    up: null
    down: 200
    password: secret
    sni: hy2.invalid
"#;
        let doc = document(provider_yaml).unwrap().unwrap();
        assert_eq!(doc["proxies"][1]["reality-opts"]["short-id"], "0123");
        assert_eq!(
            doc["proxies"][1]["reality-opts"]["support-x25519mlkem768"],
            true
        );
        let cancel = AtomicBool::new(false);
        let profile = prepare_sync(doc, String::new(), "Provider".into(), &cancel).unwrap();
        assert!(profile.config["proxies"][1].get("flow").is_none());
        assert!(profile.config["proxies"][2].get("up").is_none());
        assert_eq!(profile.config["proxies"][2]["ports"], "20000-30000");
    }

    #[test]
    fn forced_node_config_enables_tcp_concurrent_strips_rule_providers_and_sets_direct_provider_proxy() {
        let yaml = synthetic_global_config_yaml();
        let doc = document(&yaml).unwrap().unwrap();
        let cancel = AtomicBool::new(false);
        let profile = prepare_sync(doc, String::new(), "PROFILE".into(), &cancel).unwrap();

        let follow_net = NetworkOptions {
            tun_bypass_mode: Some("follow_system".into()),
            ..Default::default()
        };
        let target = json!({
            "type": "mihomo-profile-ref",
            "name": "🇭🇰 AnyTLS [P1]",
            "provider": "Provider_01"
        });
        let cfg = configuration_with_network(
            &profile,
            &target,
            17891,
            "user",
            "pass",
            &follow_net,
        )
        .unwrap();

        assert_eq!(cfg["tcp-concurrent"], true);
        assert_eq!(cfg["find-process-mode"], "off");
        assert_eq!(cfg["geo-auto-update"], false);
        assert_eq!(cfg["sniffer"], json!({"enable": false}));
        assert_eq!(cfg["tun"], json!({"enable": false}));
        assert!(
            cfg.get("rule-providers").is_none(),
            "forced single-node probe/tunnel must never retain GitHub rule-providers"
        );
        assert!(cfg["dns"]["nameserver-policy"]
            .as_object()
            .unwrap()
            .is_empty());
        assert_eq!(cfg["proxy-providers"]["Provider_01"]["proxy"], "DIRECT");
        assert_eq!(cfg["rules"], json!(["MATCH,account-node"]));
    }

    #[test]
    fn catalog_normalizes_empty_mihomo_selector_test_url_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::modules::account::TEST_DATA_DIR_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_test = std::env::var_os("COCKPIT_TOOLS_TEST_DATA_DIR");
        let prev_data = std::env::var_os("COCKPIT_TOOLS_DATA_DIR");
        std::env::set_var("COCKPIT_TOOLS_TEST_DATA_DIR", dir.path());
        std::env::set_var("COCKPIT_TOOLS_DATA_DIR", dir.path());

        let doc = document("proxies:\n  - { name: n1, type: socks5, server: 127.0.0.1, port: 1080 }\n")
            .unwrap()
            .unwrap();
        let cancel = AtomicBool::new(false);
        let profile = prepare_sync(doc, String::new(), "P".into(), &cancel).unwrap();

        let proxies_resp = json!({
            "proxies": {
                "n1": { "type": "Socks5" },
                "良心云": { "type": "Selector", "all": ["n1"], "now": "n1", "testUrl": "" },
                "Auto": { "type": "URLTest", "all": ["n1"], "now": "n1", "testUrl": "https://cp.cloudflare.com/generate_204" }
            }
        });
        let parsed = catalog(profile, proxies_resp, BTreeMap::new()).unwrap();

        match prev_test {
            Some(v) => std::env::set_var("COCKPIT_TOOLS_TEST_DATA_DIR", v),
            None => std::env::remove_var("COCKPIT_TOOLS_TEST_DATA_DIR"),
        }
        match prev_data {
            Some(v) => std::env::set_var("COCKPIT_TOOLS_DATA_DIR", v),
            None => std::env::remove_var("COCKPIT_TOOLS_DATA_DIR"),
        }

        let sel = parsed.groups.iter().find(|g| g.name == "良心云").unwrap();
        assert_eq!(sel.url, None, "empty testUrl from Mihomo Selector must normalize to None");
        let auto = parsed.groups.iter().find(|g| g.name == "Auto").unwrap();
        assert_eq!(auto.url.as_deref(), Some("https://cp.cloudflare.com/generate_204"));
    }
}
