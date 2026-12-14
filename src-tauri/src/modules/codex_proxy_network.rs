//! Source-scoped DNS, IPv6, and Windows FlClash/TUN coexistence settings for Mihomo.
use super::codex_proxy_windows_net::{self, PhysicalNicInfo};
use super::{account, atomic_write};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

const DEFAULT_DNS_SERVER: &str = "https://1.1.1.1/dns-query";
const BYPASS_DEFAULT_NAMESERVERS: [&str; 2] = ["223.5.5.5", "1.1.1.1"];
const BYPASS_DOH_SERVERS: [&str; 2] = [
    "https://223.5.5.5/dns-query",
    "https://1.1.1.1/dns-query",
];
const TUN_MODE_FILE: &str = "codex-proxy-tun-mode.json";
const TUN_MODE_VERSION: u32 = 1;

pub const TUN_BYPASS_AUTO: &str = "auto";
pub const TUN_BYPASS_PHYSICAL_NIC: &str = "physical_nic";
pub const TUN_BYPASS_FOLLOW_SYSTEM: &str = "follow_system";

static GLOBAL_TUN_MODE_CACHE: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredTunMode {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedTunBypass {
    pub bypass_active: bool,
    pub physical_nic_name: Option<String>,
    pub physical_if_index: Option<u32>,
    pub effective_mode: String,
}

pub fn is_valid_tun_bypass_mode(mode: &str) -> bool {
    matches!(
        mode,
        TUN_BYPASS_AUTO | TUN_BYPASS_PHYSICAL_NIC | TUN_BYPASS_FOLLOW_SYSTEM
    )
}

fn tun_mode_path() -> Result<PathBuf, String> {
    Ok(account::get_data_dir()?.join(TUN_MODE_FILE))
}

fn read_tun_mode_from_path(path: &Path) -> String {
    let Ok(content) = fs::read_to_string(path) else {
        return TUN_BYPASS_AUTO.to_string();
    };
    let Ok(stored) = serde_json::from_str::<StoredTunMode>(&content) else {
        return TUN_BYPASS_AUTO.to_string();
    };
    let trimmed = stored.mode.trim();
    if is_valid_tun_bypass_mode(trimmed) {
        trimmed.to_string()
    } else {
        TUN_BYPASS_AUTO.to_string()
    }
}

fn write_tun_mode_to_path(path: &Path, mode: &str) -> Result<String, String> {
    let trimmed = mode.trim();
    if !is_valid_tun_bypass_mode(trimmed) {
        return Err("PROXY_NETWORK_INVALID".into());
    }
    let stored = StoredTunMode {
        version: TUN_MODE_VERSION,
        mode: trimmed.to_string(),
    };
    let content =
        serde_json::to_string_pretty(&stored).map_err(|_| "PROXY_TUN_MODE_SERIALIZE".to_string())?;
    atomic_write::write_string_atomic(path, &content)?;
    Ok(trimmed.to_string())
}

/// Read the persisted global default TUN bypass mode (`"auto"` | `"physical_nic"` | `"follow_system"`).
/// Defaults to `"auto"` when unset or unreadable.
pub fn global_tun_bypass_mode() -> String {
    {
        let cache = GLOBAL_TUN_MODE_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(mode) = cache.as_ref() {
            return mode.clone();
        }
    }

    let mode = tun_mode_path()
        .map(|path| read_tun_mode_from_path(&path))
        .unwrap_or_else(|_| TUN_BYPASS_AUTO.to_string());

    let mut cache = GLOBAL_TUN_MODE_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *cache = Some(mode.clone());
    mode
}

/// Validate and persist the global default TUN bypass mode in `<data_dir>/codex-proxy-tun-mode.json`,
/// and invalidate the Windows network probe cache.
pub fn set_global_tun_bypass_mode(mode: &str) -> Result<String, String> {
    let trimmed = mode.trim();
    if !is_valid_tun_bypass_mode(trimmed) {
        return Err("PROXY_NETWORK_INVALID".into());
    }
    let path = tun_mode_path()?;
    let saved = write_tun_mode_to_path(&path, trimmed)?;
    {
        let mut cache = GLOBAL_TUN_MODE_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *cache = Some(saved.clone());
    }
    codex_proxy_windows_net::invalidate_cache();
    Ok(saved)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkOptions {
    pub doh: bool,
    #[serde(rename = "dnsServers", skip_serializing_if = "Vec::is_empty")]
    pub dns_servers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipv6: Option<bool>,
    /// Optional per-source TUN bypass override (`"auto"` | `"physical_nic"` | `"follow_system"`).
    #[serde(
        rename = "tunBypassMode",
        alias = "tun_bypass_mode",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub tun_bypass_mode: Option<String>,
    /// Read old source and account snapshots, but never persist or apply interface binding.
    #[serde(skip_serializing)]
    pub interface: String,
}

impl NetworkOptions {
    pub fn validate(&self) -> Result<(), String> {
        let n = &self.interface;
        if n.len() > 128
            || n.chars()
                .any(|c| c.is_control() || ['/', '\\', '"', '\''].contains(&c))
            || n.trim() != n
        {
            return Err("PROXY_NETWORK_INVALID".into());
        }
        if let Some(mode) = self.tun_bypass_mode.as_deref() {
            if !is_valid_tun_bypass_mode(mode) {
                return Err("PROXY_NETWORK_INVALID".into());
            }
        }
        if self
            .dns_servers
            .iter()
            .any(|server| !valid_dns_server(server))
        {
            return Err("PROXY_DNS_INVALID".into());
        }
        Ok(())
    }

    pub fn effective_tun_bypass_mode(&self) -> String {
        if let Some(mode) = self.tun_bypass_mode.as_deref() {
            if is_valid_tun_bypass_mode(mode) {
                return mode.to_string();
            }
        }
        global_tun_bypass_mode()
    }

    pub fn resolve_tun_bypass(&self) -> ResolvedTunBypass {
        let mode = self.effective_tun_bypass_mode();
        match mode.as_str() {
            TUN_BYPASS_FOLLOW_SYSTEM => ResolvedTunBypass {
                bypass_active: false,
                physical_nic_name: None,
                physical_if_index: None,
                effective_mode: TUN_BYPASS_FOLLOW_SYSTEM.to_string(),
            },
            TUN_BYPASS_PHYSICAL_NIC => {
                let nic = codex_proxy_windows_net::active_physical_nic(false);
                resolve_tun_bypass_with(TUN_BYPASS_PHYSICAL_NIC, false, nic)
            }
            _ => {
                let tun_active = codex_proxy_windows_net::is_tun_active(false);
                let nic = if tun_active {
                    codex_proxy_windows_net::active_physical_nic(false)
                } else {
                    None
                };
                resolve_tun_bypass_with(TUN_BYPASS_AUTO, tun_active, nic)
            }
        }
    }

    pub fn apply_to_mihomo_config(&self, config: &mut Map<String, Value>, strip_sniffer: bool) {
        let bypass = self.resolve_tun_bypass();
        self.apply_to_mihomo_config_with_bypass(config, strip_sniffer, &bypass);
    }

    fn apply_to_mihomo_config_with_bypass(
        &self,
        config: &mut Map<String, Value>,
        strip_sniffer: bool,
        bypass: &ResolvedTunBypass,
    ) {
        // Never allow embedded Mihomo to open a competing TUN or set fwmarks.
        config.insert("tun".into(), json!({ "enable": false }));
        config.remove("routing-mark");

        if strip_sniffer {
            config.insert("sniffer".into(), json!({ "enable": false }));
        }

        // Sanitize any existing imported DNS block before applying overrides.
        if let Some(dns) = config.get_mut("dns").and_then(Value::as_object_mut) {
            dns.remove("listen");
            dns.remove("fake-ip-range");
            dns.insert("enhanced-mode".into(), json!("normal"));
        }

        let resolved_ipv6 = self
            .ipv6
            .unwrap_or_else(|| config.get("ipv6").and_then(Value::as_bool).unwrap_or(true));

        if bypass.bypass_active {
            if let Some(nic_name) = bypass.physical_nic_name.as_deref() {
                config.insert("interface-name".into(), json!(nic_name));
                config.insert("auto-detect-interface".into(), json!(false));

                // Never allow "system" DNS when bypassing FlClash TUN (port 53 is hijacked for Fake-IP).
                let custom_servers: Vec<&str> = self
                    .dns_servers
                    .iter()
                    .map(String::as_str)
                    .filter(|server| !server.eq_ignore_ascii_case("system"))
                    .collect();
                let nameservers: Vec<&str> = if custom_servers.is_empty() {
                    BYPASS_DOH_SERVERS.to_vec()
                } else {
                    custom_servers
                };
                config.insert(
                    "dns".into(),
                    json!({
                        "enable": true,
                        "enhanced-mode": "normal",
                        "respect-rules": false,
                        "ipv6": resolved_ipv6,
                        "default-nameserver": BYPASS_DEFAULT_NAMESERVERS,
                        "nameserver": nameservers,
                        "proxy-server-nameserver": BYPASS_DOH_SERVERS,
                        "direct-nameserver": BYPASS_DOH_SERVERS,
                        "fallback": [],
                        "fallback-filter": { "geoip": false }
                    }),
                );
            }
        } else {
            // Do not keep stale/imported outbound interface bindings when TUN bypass is inactive.
            config.remove("interface-name");
            if self.doh {
                // No listener, fake-IP, route hijacking or system DNS changes.
                let servers: Vec<&str> = if self.dns_servers.is_empty() {
                    vec![DEFAULT_DNS_SERVER]
                } else {
                    self.dns_servers.iter().map(String::as_str).collect()
                };
                config.insert(
                    "dns".into(),
                    json!({
                        "enable": true,
                        "ipv6": resolved_ipv6,
                        "enhanced-mode": "normal",
                        "respect-rules": false,
                        "default-nameserver": ["system"],
                        "nameserver": servers,
                        "proxy-server-nameserver": servers,
                        "fallback": [],
                        "fallback-filter": { "geoip": false }
                    }),
                );
            }
        }

        if let Some(ipv6) = self.ipv6 {
            config.insert("ipv6".into(), json!(ipv6));
            if let Some(dns) = config.get_mut("dns").and_then(Value::as_object_mut) {
                dns.insert("ipv6".into(), json!(ipv6));
            }
        }
    }

    pub fn apply(&self, config: &mut Value) -> Result<(), String> {
        self.validate()?;
        if let Some(map) = config.as_object_mut() {
            self.apply_to_mihomo_config(map, false);
        }
        Ok(())
    }
}

fn resolve_tun_bypass_with(
    mode: &str,
    tun_active: bool,
    nic: Option<PhysicalNicInfo>,
) -> ResolvedTunBypass {
    let should_bypass = match mode {
        TUN_BYPASS_FOLLOW_SYSTEM => false,
        TUN_BYPASS_PHYSICAL_NIC => nic.is_some(),
        _ => tun_active && nic.is_some(),
    };
    if should_bypass {
        if let Some(nic) = nic {
            return ResolvedTunBypass {
                bypass_active: true,
                physical_nic_name: Some(nic.name),
                physical_if_index: Some(nic.if_index),
                effective_mode: TUN_BYPASS_PHYSICAL_NIC.to_string(),
            };
        }
    }
    ResolvedTunBypass {
        bypass_active: false,
        physical_nic_name: None,
        physical_if_index: None,
        effective_mode: TUN_BYPASS_FOLLOW_SYSTEM.to_string(),
    }
}

pub fn ipv6_default(config: &Value) -> bool {
    // Mihomo defaults its top-level IPv6 setting to true.
    config["ipv6"].as_bool().unwrap_or(true)
}

fn valid_dns_server(server: &str) -> bool {
    if server
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '\\')
    {
        return false;
    }
    if server == "system" || server.parse::<IpAddr>().is_ok() {
        return true;
    }
    let url = if let Some((_, address)) = server.split_once("://") {
        if address.starts_with('/') {
            return false;
        }
        url::Url::parse(server)
    } else {
        url::Url::parse(&format!("udp://{server}"))
    };
    url.is_ok_and(|url| {
        matches!(
            url.scheme(),
            "udp" | "tcp" | "tls" | "http" | "https" | "quic"
        ) && url.host_str().is_some_and(|host| !host.is_empty())
            && url.port() != Some(0)
            && url.username().is_empty()
            && url.password().is_none()
            && (matches!(url.scheme(), "http" | "https") || url.path().is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_nic() -> PhysicalNicInfo {
        PhysicalNicInfo {
            name: "WLAN".to_string(),
            description: "Intel(R) Wi-Fi 6E AX211".to_string(),
            if_index: 12,
            gateway: Some("192.168.1.1".to_string()),
        }
    }

    #[test]
    fn backward_compatible_deserialization_and_camel_case_tun_mode() {
        // Legacy serialized payload without tunBypassMode, with deprecated interface field.
        let legacy: NetworkOptions = serde_json::from_str(
            r#"{"doh":true,"dnsServers":["https://1.1.1.1/dns-query"],"ipv6":false,"interface":"en0"}"#,
        )
        .unwrap();
        assert!(legacy.doh);
        assert_eq!(legacy.dns_servers, vec!["https://1.1.1.1/dns-query"]);
        assert_eq!(legacy.ipv6, Some(false));
        assert_eq!(legacy.interface, "en0");
        assert_eq!(legacy.tun_bypass_mode, None);
        assert!(legacy.validate().is_ok());

        // Serializing must never emit deprecated `interface`, and omits None `tunBypassMode`.
        let serialized = serde_json::to_string(&legacy).unwrap();
        assert!(!serialized.contains("interface"));
        assert!(!serialized.contains("tunBypassMode"));

        // Frontend camelCase `tunBypassMode` and snake_case alias both deserialize cleanly.
        let camel: NetworkOptions =
            serde_json::from_str(r#"{"doh":false,"tunBypassMode":"physical_nic"}"#).unwrap();
        assert_eq!(camel.tun_bypass_mode.as_deref(), Some("physical_nic"));
        assert!(serde_json::to_string(&camel)
            .unwrap()
            .contains(r#""tunBypassMode":"physical_nic""#));

        let snake: NetworkOptions =
            serde_json::from_str(r#"{"doh":false,"tun_bypass_mode":"follow_system"}"#).unwrap();
        assert_eq!(snake.tun_bypass_mode.as_deref(), Some("follow_system"));

        let invalid: NetworkOptions =
            serde_json::from_str(r#"{"doh":false,"tunBypassMode":"bogus"}"#).unwrap();
        assert_eq!(invalid.validate().unwrap_err(), "PROXY_NETWORK_INVALID");
    }

    #[test]
    fn opt_in_dns_and_legacy_interface_does_not_bind_outbound_in_follow_system() {
        let options = NetworkOptions {
            doh: true,
            dns_servers: vec!["https://9.9.9.9/dns-query".into()],
            ipv6: Some(false),
            tun_bypass_mode: Some(TUN_BYPASS_FOLLOW_SYSTEM.into()),
            interface: "en0".into(),
        };
        let mut config = json!({
            "mode": "rule",
            "ipv6": true,
            "interface-name": "legacy-stale-nic",
            "routing-mark": 6666,
            "tun": { "enable": true, "stack": "mixed" },
            "dns": { "enable": true, "listen": "0.0.0.0:1053", "enhanced-mode": "fake-ip", "fake-ip-range": "198.18.0.1/16" }
        });

        options.apply(&mut config).unwrap();
        assert_eq!(config.get("interface-name"), None);
        assert_eq!(config.get("routing-mark"), None);
        assert_eq!(config["tun"], json!({ "enable": false }));
        assert_eq!(config["ipv6"], json!(false));
        assert_eq!(config["dns"]["enable"], json!(true));
        assert_eq!(config["dns"]["enhanced-mode"], json!("normal"));
        assert_eq!(config["dns"].get("listen"), None);
        assert_eq!(config["dns"].get("fake-ip-range"), None);
        assert_eq!(config["dns"]["ipv6"], json!(false));
        assert_eq!(
            config["dns"]["nameserver"],
            json!(["https://9.9.9.9/dns-query"])
        );
    }

    #[test]
    fn resolve_tun_bypass_modes_behave_as_specified() {
        let nic = sample_nic();

        let auto_with_tun = resolve_tun_bypass_with(TUN_BYPASS_AUTO, true, Some(nic.clone()));
        assert!(auto_with_tun.bypass_active);
        assert_eq!(auto_with_tun.physical_nic_name.as_deref(), Some("WLAN"));
        assert_eq!(auto_with_tun.physical_if_index, Some(12));
        assert_eq!(auto_with_tun.effective_mode, "physical_nic");

        let auto_without_tun = resolve_tun_bypass_with(TUN_BYPASS_AUTO, false, Some(nic.clone()));
        assert!(!auto_without_tun.bypass_active);
        assert_eq!(auto_without_tun.effective_mode, "follow_system");

        let forced_nic = resolve_tun_bypass_with(TUN_BYPASS_PHYSICAL_NIC, false, Some(nic.clone()));
        assert!(forced_nic.bypass_active);
        assert_eq!(forced_nic.physical_nic_name.as_deref(), Some("WLAN"));
        assert_eq!(forced_nic.effective_mode, "physical_nic");

        let forced_no_nic = resolve_tun_bypass_with(TUN_BYPASS_PHYSICAL_NIC, true, None);
        assert!(!forced_no_nic.bypass_active);
        assert_eq!(forced_no_nic.effective_mode, "follow_system");

        let follow = resolve_tun_bypass_with(TUN_BYPASS_FOLLOW_SYSTEM, true, Some(nic));
        assert!(!follow.bypass_active);
        assert_eq!(follow.effective_mode, "follow_system");
    }

    #[test]
    fn apply_to_mihomo_config_injects_physical_nic_and_fake_ip_immune_dns_when_bypass_active() {
        let options = NetworkOptions {
            doh: false,
            dns_servers: vec!["system".into()],
            ipv6: Some(false),
            tun_bypass_mode: Some(TUN_BYPASS_PHYSICAL_NIC.into()),
            interface: String::new(),
        };
        let bypass = resolve_tun_bypass_with(TUN_BYPASS_PHYSICAL_NIC, true, Some(sample_nic()));
        let mut config = json!({
            "mode": "rule",
            "routing-mark": 1234,
            "auto-detect-interface": true,
            "tun": { "enable": true },
            "sniffer": { "enable": true, "parse-pure-ip": true },
            "dns": {
                "enable": true,
                "listen": "0.0.0.0:1053",
                "enhanced-mode": "fake-ip",
                "fake-ip-range": "198.18.0.1/16"
            }
        });
        let map = config.as_object_mut().unwrap();
        options.apply_to_mihomo_config_with_bypass(map, true, &bypass);

        assert_eq!(map.get("interface-name"), Some(&json!("WLAN")));
        assert_eq!(map.get("auto-detect-interface"), Some(&json!(false)));
        assert_eq!(map.get("routing-mark"), None);
        assert_eq!(map.get("tun"), Some(&json!({ "enable": false })));
        assert_eq!(map.get("sniffer"), Some(&json!({ "enable": false })));
        assert_eq!(map.get("ipv6"), Some(&json!(false)));

        let dns = map.get("dns").unwrap();
        assert_eq!(dns["enable"], json!(true));
        assert_eq!(dns["enhanced-mode"], json!("normal"));
        assert_eq!(dns["respect-rules"], json!(false));
        assert_eq!(dns["ipv6"], json!(false));
        assert_eq!(dns["default-nameserver"], json!(["223.5.5.5", "1.1.1.1"]));
        // "system" must be filtered out when bypass is active, falling back to IP-literal DoH.
        assert_eq!(
            dns["nameserver"],
            json!(["https://223.5.5.5/dns-query", "https://1.1.1.1/dns-query"])
        );
        assert_eq!(
            dns["proxy-server-nameserver"],
            json!(["https://223.5.5.5/dns-query", "https://1.1.1.1/dns-query"])
        );
        assert_eq!(
            dns["direct-nameserver"],
            json!(["https://223.5.5.5/dns-query", "https://1.1.1.1/dns-query"])
        );
        assert_eq!(dns.get("listen"), None);
        assert_eq!(dns.get("fake-ip-range"), None);
    }

    #[test]
    fn apply_to_mihomo_config_uses_custom_non_system_dns_and_strips_fake_ip_even_without_bypass() {
        let bypass = resolve_tun_bypass_with(TUN_BYPASS_PHYSICAL_NIC, true, Some(sample_nic()));
        let custom_opts = NetworkOptions {
            doh: true,
            dns_servers: vec!["https://9.9.9.9/dns-query".into(), "system".into()],
            ipv6: None,
            tun_bypass_mode: Some(TUN_BYPASS_PHYSICAL_NIC.into()),
            interface: String::new(),
        };
        let mut cfg = json!({ "ipv6": true });
        custom_opts.apply_to_mihomo_config_with_bypass(cfg.as_object_mut().unwrap(), false, &bypass);
        assert_eq!(
            cfg["dns"]["nameserver"],
            json!(["https://9.9.9.9/dns-query"])
        );
        assert_eq!(cfg["dns"]["ipv6"], json!(true));

        // Even with bypass inactive and doh=false, imported fake-ip DNS must be forced to "normal".
        let no_bypass = resolve_tun_bypass_with(TUN_BYPASS_FOLLOW_SYSTEM, true, Some(sample_nic()));
        let plain_opts = NetworkOptions {
            tun_bypass_mode: Some(TUN_BYPASS_FOLLOW_SYSTEM.into()),
            ..Default::default()
        };
        let mut imported = json!({
            "sniffer": { "enable": true },
            "dns": {
                "enable": true,
                "listen": "0.0.0.0:1053",
                "enhanced-mode": "fake-ip",
                "fake-ip-range": "198.18.0.1/16"
            }
        });
        plain_opts.apply_to_mihomo_config_with_bypass(
            imported.as_object_mut().unwrap(),
            false,
            &no_bypass,
        );
        assert_eq!(imported["dns"]["enhanced-mode"], json!("normal"));
        assert_eq!(imported["dns"].get("listen"), None);
        assert_eq!(imported["dns"].get("fake-ip-range"), None);
        assert_eq!(imported["sniffer"], json!({ "enable": true }));
    }

    #[test]
    fn tun_mode_file_roundtrip_and_validation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(TUN_MODE_FILE);
        assert_eq!(read_tun_mode_from_path(&file), "auto");

        assert_eq!(
            write_tun_mode_to_path(&file, "physical_nic").unwrap(),
            "physical_nic"
        );
        assert_eq!(read_tun_mode_from_path(&file), "physical_nic");

        assert_eq!(
            write_tun_mode_to_path(&file, "follow_system").unwrap(),
            "follow_system"
        );
        assert_eq!(read_tun_mode_from_path(&file), "follow_system");

        assert_eq!(
            write_tun_mode_to_path(&file, "invalid").unwrap_err(),
            "PROXY_NETWORK_INVALID"
        );
        assert_eq!(read_tun_mode_from_path(&file), "follow_system");
    }
}
