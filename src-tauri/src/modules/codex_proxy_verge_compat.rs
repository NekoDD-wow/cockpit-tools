//! Clash Verge / FlClash client-side repairs before the native Mihomo decoder.
//! Reference: enhance/mod.rs builtin_hy_alpn, builtin_meta_guard and
//! cleanup_proxy_groups. Provider expressions, `include-all*`, filters,
//! modern Mihomo v1.19+ fields, and host-injected `interface-name` stay intact.
use serde_json::{json, Value};
use std::collections::HashSet;

pub(super) fn normalize(mut config: Value) -> Value {
    if let Some(map) = config.as_object_mut() {
        let old = std::mem::take(map);
        // Normalize known Clash top-level keys to lowercase while preserving
        // unknown custom anchor keys (e.g. `SUBS`, `AUTO_T`, `_default_*`) and
        // host-injected `interface-name` without clobbering existing lowercase keys.
        for (key, value) in old {
            let lower = key.to_ascii_lowercase();
            if key == lower || !map.contains_key(&lower) {
                map.insert(lower, value);
            }
        }
        // Removed in Mihomo v1.19+; leaving it emits a startup error log on every run.
        map.remove("global-client-fingerprint");
    }
    if config["mode"] == "script" {
        config["mode"] = json!("rule");
    }

    // Normalize inline proxies for Mihomo v1.19+ compatibility.
    if let Some(proxies) = config.get_mut("proxies").and_then(Value::as_array_mut) {
        for proxy in proxies {
            let Some(obj) = proxy.as_object_mut() else {
                continue;
            };
            if let Some(kind) = obj.get("type").and_then(Value::as_str) {
                let lower = kind.trim().to_ascii_lowercase();
                obj.insert("type".into(), json!(lower));
            }
            if let Some(port_str) = obj.get("port").and_then(Value::as_str) {
                if let Ok(port_num) = port_str.trim().parse::<u16>() {
                    obj.insert("port".into(), json!(port_num));
                }
            }
            // Strip null optional fields frequently emitted by airport panels
            // (e.g. `flow: null` on VLESS, `up: null`/`down: null` on Hysteria2).
            for nullable in ["flow", "up", "down"] {
                if obj.get(nullable).is_some_and(Value::is_null) {
                    obj.remove(nullable);
                }
            }
            let kind = obj
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if kind == "hysteria" {
                if let Some(alpn) = obj.get("alpn").and_then(Value::as_str).map(str::to_owned) {
                    obj.insert("alpn".into(), json!([alpn]));
                }
            }
            if kind == "hysteria2" {
                if obj.get("ports").is_none() {
                    if let Some(mport) = obj.get("mport").filter(|v| !v.is_null()).cloned() {
                        obj.insert("ports".into(), mport);
                    }
                }
            }
        }
    }

    // Normalize mixed int/string `sniffer.sniff.*.ports` (e.g. `[80, "8080-8880"]` -> `["80", "8080-8880"]`).
    if let Some(sniff) = config
        .get_mut("sniffer")
        .and_then(|s| s.get_mut("sniff"))
        .and_then(Value::as_object_mut)
    {
        for proto in sniff.values_mut() {
            if let Some(ports) = proto.get_mut("ports").and_then(Value::as_array_mut) {
                for port in ports.iter_mut() {
                    if let Some(n) = port.as_u64() {
                        *port = json!(n.to_string());
                    }
                }
            }
        }
    }

    let providers: HashSet<String> = config["proxy-providers"]
        .as_object()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    let mut allowed = providers.clone();
    allowed.extend(
        ["DIRECT", "REJECT", "REJECT-DROP", "PASS", "PASS-RULE", "COMPATIBLE"].map(str::to_owned),
    );
    for section in ["proxies", "proxy-groups"] {
        if let Some(items) = config[section].as_array() {
            allowed.extend(
                items
                    .iter()
                    .filter_map(|item| item["name"].as_str().or_else(|| item.as_str()))
                    .map(str::to_owned),
            );
        }
    }

    if let Some(groups) = config.get_mut("proxy-groups").and_then(Value::as_array_mut) {
        for group in groups {
            let mut provider_members = false;
            if let Some(uses) = group.get_mut("use").and_then(Value::as_array_mut) {
                uses.retain(|value| value.as_str().is_some_and(|name| providers.contains(name)));
                provider_members = !uses.is_empty();
            }
            // Preserve `include-all`, `include-all-proxies`, `include-all-providers`,
            // `use`, `filter`, `exclude-filter`, `exclude-type`, `enable`, `tolerance`!
            // Groups using any `include-all*` flag may pull nodes dynamically from
            // providers or inline proxies and must NEVER have their members stripped.
            let include_all = group["include-all"].as_bool().unwrap_or(false)
                || group["include-all-proxies"].as_bool().unwrap_or(false)
                || group["include-all-providers"].as_bool().unwrap_or(false);
            let dynamic_members = provider_members || include_all;
            if let Some(members) = group.get_mut("proxies").and_then(Value::as_array_mut) {
                if !dynamic_members {
                    members.retain(|value| {
                        value
                            .as_str()
                            .is_none_or(|name| allowed.contains(name))
                    });
                }
            }
        }
    }
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_include_all_filters_modern_fields_and_interface_name() {
        let input = json!({
            "interface-name": "Ethernet",
            "global-client-fingerprint": "chrome",
            "SUBS": ["Provider_01"],
            "proxy-providers": {
                "Provider_01": { "type": "http", "url": "https://p1.invalid/sub" }
            },
            "proxies": [
                {
                    "name": "vless-mlkem",
                    "type": "vless",
                    "server": "example.invalid",
                    "port": "443",
                    "uuid": "00000000-0000-4000-8000-000000000001",
                    "flow": null,
                    "alterId": 0,
                    "cipher": "auto",
                    "encryption": "none",
                    "reality-opts": { "public-key": "abc", "short-id": "0123", "support-x25519mlkem768": true },
                    "ech-opts": { "enable": true, "query-server-name": "ech.invalid" }
                },
                {
                    "name": "hy2-hop",
                    "type": "hysteria2",
                    "server": "example.invalid",
                    "port": 443,
                    "password": "secret",
                    "mport": "20000-30000",
                    "up": null,
                    "down": 100
                },
                {
                    "name": "anytls-1",
                    "type": "anytls",
                    "server": "example.invalid",
                    "port": 443,
                    "password": "secret"
                }
            ],
            "sniffer": {
                "enable": true,
                "sniff": {
                    "HTTP": { "ports": [80, "8080-8880"] }
                }
            },
            "dns": {
                "enable": true,
                "hosts": { "example.invalid": "127.0.0.1" }
            },
            "proxy-groups": [
                {
                    "name": "AllGroup",
                    "type": "select",
                    "include-all": true,
                    "filter": "(?i)HK|US",
                    "exclude-filter": "^(?i)(?!.*(HK|US)).*$",
                    "exclude-type": "http",
                    "enable": true,
                    "tolerance": 80,
                    "proxies": ["ProviderNodeA", "DIRECT"]
                },
                {
                    "name": "ProviderAllGroup",
                    "type": "url-test",
                    "include-all-providers": true,
                    "proxies": ["ProviderNodeB"]
                }
            ]
        });

        let out = normalize(input);
        assert_eq!(out["interface-name"], "Ethernet");
        assert!(out.get("global-client-fingerprint").is_none());
        assert_eq!(out["proxies"][0]["port"], 443);
        assert!(out["proxies"][0].get("flow").is_none());
        assert_eq!(
            out["proxies"][0]["reality-opts"]["support-x25519mlkem768"],
            true
        );
        assert_eq!(out["proxies"][1]["ports"], "20000-30000");
        assert!(out["proxies"][1].get("up").is_none());
        assert_eq!(out["proxies"][1]["down"], 100);
        assert_eq!(out["proxies"][2]["type"], "anytls");
        assert_eq!(
            out["sniffer"]["sniff"]["HTTP"]["ports"],
            json!(["80", "8080-8880"])
        );
        // `include-all` and `include-all-providers` groups must retain ALL members and filter keys!
        assert_eq!(
            out["proxy-groups"][0]["proxies"],
            json!(["ProviderNodeA", "DIRECT"])
        );
        assert_eq!(out["proxy-groups"][0]["include-all"], true);
        assert_eq!(out["proxy-groups"][0]["filter"], "(?i)HK|US");
        assert_eq!(
            out["proxy-groups"][0]["exclude-filter"],
            "^(?i)(?!.*(HK|US)).*$"
        );
        assert_eq!(out["proxy-groups"][0]["exclude-type"], "http");
        assert_eq!(
            out["proxy-groups"][1]["proxies"],
            json!(["ProviderNodeB"])
        );
    }
}
