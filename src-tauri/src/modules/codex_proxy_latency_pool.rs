//! Pooled warm Mihomo latency engine and FlClash-style bounded batch speedtest core.
//!
//! One lightweight controller-only Mihomo instance is kept warm per
//! `(source_id, revision, network_fingerprint)` with idle TTL eviction (90s),
//! serving both 100–400+ node batch speedtests and sub-second single-node re-tests.
use super::{
    codex_proxy_catalog as catalog,
    codex_proxy_catalog_binding as binding,
    codex_proxy_engine as engine,
    codex_proxy_engine::{build_delay_client, query_delay_pooled, DelayOutcome, NodeTunnel},
    codex_proxy_network::NetworkOptions,
    codex_proxy_probe::LatencyResult,
    codex_proxy_subscription_parser::{native as native_profile, ParsedCatalog, ParsedNode},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock, Mutex,
    },
    time::{Duration, Instant},
};
use tauri::Emitter;
use tokio::sync::{mpsc, Notify, Semaphore};

pub const LATENCY_PROGRESS_EVENT: &str = "codex-proxy-latency-progress";

const DEFAULT_TEST_URL: &str = "http://www.gstatic.com/generate_204";
const DEFAULT_CONCURRENCY: usize = 24;
const MIN_CONCURRENCY: usize = 4;
const MAX_CONCURRENCY: usize = 32;
const DEFAULT_TIMEOUT_MS: u64 = 5_000;
const MIN_TIMEOUT_MS: u64 = 1_000;
const MAX_TIMEOUT_MS: u64 = 15_000;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(25);
const IDLE_TTL: Duration = Duration::from_secs(90);
const REAPER_INTERVAL: Duration = Duration::from_secs(15);
const MAX_WARM_ENGINES: usize = 4;
const FLUSH_INTERVAL: Duration = Duration::from_millis(200);
const FLUSH_BATCH_SIZE: usize = 8;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchLatencyRequest {
    pub source_id: String,
    pub batch_id: String,
    #[serde(default)]
    pub node_ids: Option<Vec<String>>,
    #[serde(default)]
    pub group_name: Option<String>,
    #[serde(default)]
    pub test_url: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub concurrency: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NodeLatencyResult {
    pub node_id: String,
    pub status: String,
    pub latency_ms: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencyProgressEvent {
    pub batch_id: String,
    pub source_id: String,
    pub completed: usize,
    pub total: usize,
    pub done: bool,
    pub cancelled: bool,
    pub results: Vec<NodeLatencyResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchLatencySummary {
    pub batch_id: String,
    pub source_id: String,
    pub total: usize,
    pub completed: usize,
    pub ok_count: usize,
    pub timeout_count: usize,
    pub failed_count: usize,
    pub cancelled: bool,
    pub results: Vec<NodeLatencyResult>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PoolKey {
    source_id: String,
    revision: String,
    network_fingerprint: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NodeDelayTarget {
    tag: String,
    provider: Option<String>,
}

struct WarmLatencyEngine {
    tunnel: NodeTunnel,
    /// Maps catalog `node.id` -> Mihomo proxy target (inline tag or provider-backed `(provider, name)`).
    node_tags: HashMap<String, NodeDelayTarget>,
    last_used: Mutex<Instant>,
}

impl WarmLatencyEngine {
    fn touch(&self) {
        if let Ok(mut last) = self.last_used.lock() {
            *last = Instant::now();
        }
    }

    fn idle_elapsed(&self) -> Duration {
        self.last_used
            .lock()
            .map(|last| last.elapsed())
            .unwrap_or(Duration::ZERO)
    }
}

#[derive(Clone)]
struct BatchCancelToken {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl BatchCancelToken {
    fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

struct BatchRegistration {
    batch_id: String,
    token: BatchCancelToken,
}

impl BatchRegistration {
    fn register(batch_id: &str) -> Result<Self, String> {
        let mut active = ACTIVE_BATCHES
            .lock()
            .map_err(|_| "PROXY_PROBE_FAILED".to_string())?;
        if active.contains_key(batch_id) {
            return Err("CATALOG_BUSY".into());
        }
        let token = BatchCancelToken::new();
        active.insert(batch_id.to_owned(), token.clone());
        Ok(Self {
            batch_id: batch_id.to_owned(),
            token,
        })
    }
}

impl Drop for BatchRegistration {
    fn drop(&mut self) {
        if let Ok(mut active) = ACTIVE_BATCHES.lock() {
            active.remove(&self.batch_id);
        }
    }
}

static POOL: LazyLock<Mutex<HashMap<PoolKey, Arc<WarmLatencyEngine>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static START_LOCKS: LazyLock<Mutex<HashMap<PoolKey, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static ACTIVE_BATCHES: LazyLock<Mutex<HashMap<String, BatchCancelToken>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static REAPER_STARTED: AtomicBool = AtomicBool::new(false);
static SHARED_POOL_CLIENT: LazyLock<Option<reqwest::Client>> =
    LazyLock::new(|| build_delay_client().ok());

fn ensure_reaper_started() {
    if REAPER_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            loop {
                tokio::time::sleep(REAPER_INTERVAL).await;
                evict_stale_engines();
            }
        });
    } else {
        REAPER_STARTED.store(false, Ordering::Release);
    }
}

fn evict_stale_engines() {
    let mut dropped = Vec::new();
    if let Ok(mut pool) = POOL.lock() {
        let stale_keys: Vec<PoolKey> = pool
            .iter()
            .filter_map(|(key, entry)| {
                let dead = !entry.tunnel.is_running();
                let idle = Arc::strong_count(entry) == 1 && entry.idle_elapsed() >= IDLE_TTL;
                (dead || idle).then(|| key.clone())
            })
            .collect();
        for key in stale_keys {
            if let Some(entry) = pool.remove(&key) {
                dropped.push(entry);
            }
        }
    }
    if let Ok(mut locks) = START_LOCKS.lock() {
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
    drop(dropped);
}

fn start_lock_for(key: &PoolKey) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = START_LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    locks
        .entry(key.clone())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Remove any warm latency engines belonging to a specific source (called on refresh,
/// remove, network update, strategy edit, or insecure toggle).
pub fn invalidate_source(source_id: &str) {
    let mut dropped = Vec::new();
    if let Ok(mut pool) = POOL.lock() {
        let keys: Vec<PoolKey> = pool
            .keys()
            .filter(|key| key.source_id == source_id)
            .cloned()
            .collect();
        for key in keys {
            if let Some(entry) = pool.remove(&key) {
                dropped.push(entry);
            }
        }
    }
    drop(dropped);
}

/// Clear all warm latency engines (called on global TUN bypass mode change).
pub fn invalidate_all() {
    let drained: Vec<Arc<WarmLatencyEngine>> = POOL
        .lock()
        .map(|mut pool| pool.drain().map(|(_, entry)| entry).collect())
        .unwrap_or_default();
    drop(drained);
}

/// Cancel all active batches and synchronously request stop on all pooled engines at app exit.
pub fn shutdown_all() {
    if let Ok(active) = ACTIVE_BATCHES.lock() {
        for token in active.values() {
            token.cancel();
        }
    }
    let drained: Vec<Arc<WarmLatencyEngine>> = POOL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .drain()
        .map(|(_, entry)| entry)
        .collect();
    for entry in &drained {
        entry.tunnel.request_kill_sync();
    }
    drop(drained);
}

/// Signal an active batch speedtest to stop immediately.
pub fn cancel_batch(batch_id: &str) -> bool {
    let Ok(active) = ACTIVE_BATCHES.lock() else {
        return false;
    };
    if let Some(token) = active.get(batch_id) {
        token.cancel();
        true
    } else {
        false
    }
}

fn network_fingerprint(network: &NetworkOptions) -> String {
    let resolved = network.resolve_tun_bypass();
    serde_json::to_string(&json!({
        "doh": network.doh,
        "dnsServers": network.dns_servers,
        "ipv6": network.ipv6,
        "configuredMode": network.effective_tun_bypass_mode(),
        "effectiveMode": resolved.effective_mode,
        "bypassActive": resolved.bypass_active,
        "nic": resolved.physical_nic_name,
    }))
    .unwrap_or_default()
}

fn build_native_readiness_config(profile: &native_profile::NativeProfile) -> Value {
    let mut map = serde_json::Map::new();
    if let Some(proxies) = profile.config.get("proxies") {
        map.insert("proxies".into(), proxies.clone());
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
    Value::Object(map)
}

fn collect_native_node_tags(catalog: &ParsedCatalog) -> HashMap<String, NodeDelayTarget> {
    let mut tags = HashMap::new();
    for node in &catalog.nodes {
        if node.error.is_some() {
            continue;
        }
        let Some(outbound) = node.outbound.as_ref() else {
            continue;
        };
        if outbound.get("rules").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if outbound["type"] == "mihomo-profile-ref" {
            if let Some(raw_name) = outbound["name"].as_str().filter(|s| !s.is_empty()) {
                let provider = outbound
                    .get("provider")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                tags.insert(
                    node.id.clone(),
                    NodeDelayTarget {
                        tag: raw_name.to_owned(),
                        provider,
                    },
                );
            }
        }
    }
    tags
}

fn convert_non_native_proxies(
    catalog: &ParsedCatalog,
) -> (Vec<Value>, HashMap<String, NodeDelayTarget>) {
    // Pass 1: assign deterministic ASCII tags for all valid non-native nodes.
    let mut name_to_tag: HashMap<String, String> = HashMap::new();
    let mut staged: Vec<(&ParsedNode, String)> = Vec::new();
    for (idx, node) in catalog.nodes.iter().enumerate() {
        if node.error.is_some() {
            continue;
        }
        let Some(outbound) = node.outbound.as_ref() else {
            continue;
        };
        if outbound["type"] == native_profile::KIND {
            continue;
        }
        let tag = format!("n-{idx}");
        name_to_tag
            .entry(node.name.clone())
            .or_insert_with(|| tag.clone());
        staged.push((node, tag));
    }

    // Pass 2: convert each outbound into a Mihomo proxy JSON object with resolved dialer-proxy tags.
    let mut converted: Vec<(String, String, Value, Option<String>)> = Vec::new();
    for (node, tag) in staged {
        let Some(outbound) = node.outbound.as_ref() else {
            continue;
        };
        if outbound["type"] == "mihomo" {
            let mut proxy = outbound["proxy"].clone();
            if binding::validate_native_proxy(&proxy).is_err() {
                continue;
            }
            let dialer_tag = match proxy
                .get("dialer-proxy")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && *s != "DIRECT")
            {
                Some(dep_name) => match name_to_tag.get(dep_name) {
                    Some(dep_tag) if dep_tag != &tag => {
                        proxy["dialer-proxy"] = json!(dep_tag);
                        Some(dep_tag.clone())
                    }
                    _ => continue,
                },
                None => None,
            };
            proxy["name"] = json!(tag);
            converted.push((node.id.clone(), tag, proxy, dialer_tag));
        } else {
            let mut single = outbound.clone();
            single["tag"] = json!("account-node");
            let Ok((mut proxies, _)) = binding::runtime_parts(single) else {
                continue;
            };
            let Some(mut proxy) = proxies.pop() else {
                continue;
            };
            proxy["name"] = json!(tag);
            converted.push((node.id.clone(), tag, proxy, None));
        }
    }

    // Pass 3: drop any proxy participating in a broken or cyclic dialer-proxy chain.
    let dialer_graph: HashMap<String, Option<String>> = converted
        .iter()
        .map(|(_, tag, _, dialer)| (tag.clone(), dialer.clone()))
        .collect();
    let valid_chain = |start: &str| -> bool {
        let mut current = start;
        let mut seen = HashSet::new();
        for _ in 0..=16 {
            if !seen.insert(current) {
                return false;
            }
            match dialer_graph.get(current) {
                Some(Some(next)) => {
                    if !dialer_graph.contains_key(next) {
                        return false;
                    }
                    current = next.as_str();
                }
                Some(None) => return true,
                None => return false,
            }
        }
        false
    };

    let mut proxies = Vec::with_capacity(converted.len());
    let mut node_tags = HashMap::with_capacity(converted.len());
    for (node_id, tag, proxy, _) in converted {
        if valid_chain(&tag) {
            node_tags.insert(
                node_id,
                NodeDelayTarget {
                    tag,
                    provider: None,
                },
            );
            proxies.push(proxy);
        }
    }
    (proxies, node_tags)
}

async fn start_warm_engine(
    catalog: &ParsedCatalog,
    network: &NetworkOptions,
) -> Result<Arc<WarmLatencyEngine>, String> {
    network.validate()?;
    let (tunnel, node_tags) = if let Some(profile) = catalog.native.as_ref() {
        let node_tags = collect_native_node_tags(catalog);
        let restore_profile = profile.clone();
        let readiness_cfg = build_native_readiness_config(profile);
        let safe_paths = (!profile.resource_directory.is_empty())
            .then(|| profile.resource_directory.clone());
        let profile_clone = profile.clone();
        let network_clone = network.clone();
        let tunnel = engine::start_controller_engine(STARTUP_TIMEOUT, move |addr, secret| {
            let yaml_or_json = native_profile::configuration_for_batch_latency(
                &profile_clone,
                addr,
                secret,
                &network_clone,
            )?;
            Ok(engine::ControllerEngineSpec {
                config_bytes: yaml_or_json.into_bytes(),
                readiness_providers: Some(readiness_cfg),
                native_restore_profile: Some(restore_profile),
                safe_paths,
            })
        })
        .await?;
        (tunnel, node_tags)
    } else {
        let (proxies, node_tags) = convert_non_native_proxies(catalog);
        if proxies.is_empty() {
            return Err("CATALOG_INVALID".into());
        }
        let network_clone = network.clone();
        let tunnel = engine::start_controller_engine(STARTUP_TIMEOUT, move |addr, secret| {
            let mut map = serde_json::Map::new();
            map.insert("mode".into(), json!("rule"));
            map.insert("log-level".into(), json!("warning"));
            map.insert("ipv6".into(), json!(true));
            map.insert("unified-delay".into(), json!(true));
            map.insert("tcp-concurrent".into(), json!(true));
            map.insert("find-process-mode".into(), json!("off"));
            map.insert("geo-auto-update".into(), json!(false));
            map.insert(
                "profile".into(),
                json!({"store-selected": false, "store-fake-ip": false}),
            );
            map.insert("external-controller".into(), json!(addr));
            map.insert("secret".into(), json!(secret));
            map.insert(
                "external-controller-cors".into(),
                json!({
                    "allow-origins": ["http://cockpit.invalid"],
                    "allow-private-network": false
                }),
            );
            map.insert("proxies".into(), Value::Array(proxies));
            map.insert("proxy-groups".into(), json!([]));
            map.insert("rules".into(), json!(["MATCH,DIRECT"]));
            network_clone.apply_to_mihomo_config(&mut map, true);
            let bytes =
                serde_json::to_vec(&Value::Object(map)).map_err(|_| "PROXY_ENGINE_START_FAILED")?;
            Ok(engine::ControllerEngineSpec {
                config_bytes: bytes,
                readiness_providers: None,
                native_restore_profile: None,
                safe_paths: None,
            })
        })
        .await?;
        (tunnel, node_tags)
    };

    Ok(Arc::new(WarmLatencyEngine {
        tunnel,
        node_tags,
        last_used: Mutex::new(Instant::now()),
    }))
}

async fn acquire_warm_engine(
    source_id: &str,
    revision: &str,
    catalog: &ParsedCatalog,
    network: &NetworkOptions,
) -> Result<Arc<WarmLatencyEngine>, String> {
    let key = PoolKey {
        source_id: source_id.to_owned(),
        revision: revision.to_owned(),
        network_fingerprint: network_fingerprint(network),
    };

    // Fast path: check existing live warm engine.
    if let Some(existing) = lookup_live_engine(&key) {
        existing.touch();
        return Ok(existing);
    }

    // Single-flight startup per pool key so concurrent clicks never spawn duplicate Mihomo instances.
    let key_lock = start_lock_for(&key);
    let _guard = key_lock.lock().await;

    if let Some(existing) = lookup_live_engine(&key) {
        existing.touch();
        return Ok(existing);
    }

    let created = start_warm_engine(catalog, network).await?;
    ensure_reaper_started();

    let mut evicted = Vec::new();
    if let Ok(mut pool) = POOL.lock() {
        // Retire any older revision / stale fingerprint for this same source.
        let old_keys: Vec<PoolKey> = pool
            .keys()
            .filter(|k| k.source_id == source_id && **k != key)
            .cloned()
            .collect();
        for old_key in old_keys {
            if let Some(old) = pool.remove(&old_key) {
                evicted.push(old);
            }
        }
        // Keep warm pool bounded by evicting the oldest idle engine when at capacity.
        while pool.len() >= MAX_WARM_ENGINES {
            let victim = pool
                .iter()
                .filter(|(_, entry)| Arc::strong_count(entry) == 1)
                .max_by_key(|(_, entry)| entry.idle_elapsed())
                .map(|(k, _)| k.clone());
            let Some(victim_key) = victim else {
                break;
            };
            if let Some(old) = pool.remove(&victim_key) {
                evicted.push(old);
            }
        }
        pool.insert(key, created.clone());
    }
    drop(evicted);

    created.touch();
    Ok(created)
}

fn lookup_live_engine(key: &PoolKey) -> Option<Arc<WarmLatencyEngine>> {
    let mut pool = POOL.lock().ok()?;
    let entry = pool.get(key)?.clone();
    if entry.tunnel.is_running() {
        Some(entry)
    } else {
        pool.remove(key);
        None
    }
}

fn delay_client() -> Result<reqwest::Client, String> {
    if let Some(client) = SHARED_POOL_CLIENT.as_ref() {
        return Ok(client.clone());
    }
    build_delay_client()
}

/// Fast single-node latency test routed through the warm pooled Mihomo engine.
pub(crate) async fn measure_single_node(
    source_id: &str,
    revision: &str,
    catalog: &ParsedCatalog,
    network: &NetworkOptions,
    node_id: &str,
    test_url: &str,
    timeout: Duration,
) -> Result<LatencyResult, String> {
    let test_url = engine::validate_delay_url(test_url)?;
    let node = catalog
        .nodes
        .iter()
        .find(|n| n.id == node_id && n.error.is_none() && n.outbound.is_some())
        .ok_or_else(|| "CATALOG_INVALID".to_string())?;

    // Strategy sources whose member was copied from a NativeProfile carry an embedded
    // `mihomo-profile` reference and cannot live in a flat `proxies:` array.
    let is_embedded_native_member = catalog.native.is_none()
        && node
            .outbound
            .as_ref()
            .is_some_and(|out| out["type"] == native_profile::KIND);
    if is_embedded_native_member {
        let encoded = binding::with_network(
            &binding::encode(source_id, "Strategy", node_id, catalog, &BTreeMap::new())?,
            network.clone(),
        )?;
        return super::codex_proxy_probe::latency_resource_direct(encoded, test_url).await;
    }

    let warm = acquire_warm_engine(source_id, revision, catalog, network).await?;
    let target = warm
        .node_tags
        .get(node_id)
        .cloned()
        .ok_or_else(|| "CATALOG_INVALID".to_string())?;
    let controller = warm.tunnel.controller();
    let client = delay_client()?;
    let outcome = query_delay_pooled(
        &client,
        &controller.endpoint,
        &controller.secret,
        target.provider.as_deref(),
        &target.tag,
        &test_url,
        timeout,
    )
    .await;
    warm.touch();
    match outcome {
        DelayOutcome::Ok(latency_ms) => Ok(LatencyResult {
            latency_ms,
            checked_at: chrono::Utc::now().timestamp_millis(),
        }),
        DelayOutcome::Timeout => Err("PROXY_PROBE_TIMEOUT".into()),
        DelayOutcome::Failed(code) => {
            // Do not read a stale error latched by another node on the shared warm engine;
            // only fall back to process failure classification if the engine itself exited.
            if warm.tunnel.is_running() {
                Err(code)
            } else {
                Err(warm.tunnel.failure(code))
            }
        }
    }
}

/// Try serving a `cockpit-proxy://` single-node latency check via the warm catalog pool.
/// Returns `Ok(Some(result))` if handled by the pool, `Ok(None)` if caller should fall back.
#[allow(dead_code)]
pub(crate) async fn try_measure_binding_via_pool(
    input: &str,
    test_url: &str,
) -> Result<Option<LatencyResult>, String> {
    if !input.starts_with(binding::PREFIX) {
        return Ok(None);
    }
    let decoded = match binding::decode(input) {
        Ok(b) => b,
        Err(_) => return Ok(None),
    };
    let Some((revision, cat, net)) = catalog::load_source_for_latency(&decoded.source_id).await? else {
        return Ok(None);
    };
    let Some(node) = cat.nodes.iter().find(|n| n.id == decoded.item_id) else {
        return Ok(None);
    };
    if node.error.is_some() || node.outbound.is_none() {
        return Ok(None);
    }
    if node
        .outbound
        .as_ref()
        .is_some_and(|out| out.get("rules").and_then(Value::as_bool) == Some(true))
    {
        return Ok(None);
    }
    let result = measure_single_node(
        &decoded.source_id,
        &revision,
        &cat,
        &net,
        &decoded.item_id,
        test_url,
        Duration::from_secs(8),
    )
    .await?;
    Ok(Some(result))
}

#[derive(Clone)]
struct TargetSpec {
    node_id: String,
    target: Option<NodeDelayTarget>,
    unsupported_reason: Option<String>,
}

fn non_empty_group_url(group: &super::codex_proxy_subscription_parser::ParsedGroup) -> Option<String> {
    group
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
}

fn resolve_target_node_ids(
    catalog: &ParsedCatalog,
    node_ids: Option<&[String]>,
    group_name: Option<&str>,
) -> Result<(Vec<String>, Option<String>), String> {
    if let Some(ids) = node_ids.filter(|ids| !ids.is_empty()) {
        let mut dedup = Vec::with_capacity(ids.len());
        let mut seen = HashSet::with_capacity(ids.len());
        for id in ids {
            if seen.insert(id.clone()) {
                dedup.push(id.clone());
            }
        }
        let group_url = group_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|group_key| {
                catalog
                    .groups
                    .iter()
                    .find(|g| g.name == group_key || g.id == group_key)
            })
            .and_then(non_empty_group_url);
        return Ok((dedup, group_url));
    }

    if let Some(group_key) = group_name.map(str::trim).filter(|s| !s.is_empty()) {
        let group = catalog
            .groups
            .iter()
            .find(|g| g.name == group_key || g.id == group_key)
            .ok_or_else(|| "CATALOG_NOT_FOUND".to_string())?;
        let groups_by_name: HashMap<&str, &super::codex_proxy_subscription_parser::ParsedGroup> =
            catalog
                .groups
                .iter()
                .map(|g| (g.name.as_str(), g))
                .collect();
        let nodes_by_name: HashMap<&str, &ParsedNode> = catalog
            .nodes
            .iter()
            .map(|n| (n.name.as_str(), n))
            .collect();

        let mut visited_groups = HashSet::new();
        let mut seen_nodes = BTreeSet::new();
        let mut ordered = Vec::new();
        let mut queue = std::collections::VecDeque::new();
        queue.push_back(group);

        while let Some(current) = queue.pop_front() {
            if !visited_groups.insert(current.name.as_str()) {
                continue;
            }
            for member in &current.members {
                if let Some(node) = nodes_by_name.get(member.as_str()) {
                    if seen_nodes.insert(node.id.clone()) {
                        ordered.push(node.id.clone());
                    }
                } else if let Some(child_group) = groups_by_name.get(member.as_str()) {
                    queue.push_back(child_group);
                }
            }
        }
        return Ok((ordered, non_empty_group_url(group)));
    }

    // All leaf nodes in source (skipping the synthetic native-profile rules node).
    let ids = catalog
        .nodes
        .iter()
        .filter(|node| {
            !node
                .outbound
                .as_ref()
                .is_some_and(|out| out.get("rules").and_then(Value::as_bool) == Some(true))
        })
        .map(|node| node.id.clone())
        .collect();
    Ok((ids, None))
}

/// High-concurrency pooled batch latency runner with FlClash two-budget timeout isolation,
/// bounded concurrency, instant cancellation, and progressive Tauri event streaming.
pub async fn run_batch_latency(
    app: tauri::AppHandle,
    request: BatchLatencyRequest,
) -> Result<BatchLatencySummary, String> {
    let batch_id = request.batch_id.trim();
    if batch_id.is_empty() || batch_id.len() > 128 || batch_id.chars().any(char::is_control) {
        return Err("CATALOG_INVALID".into());
    }
    let source_id = request.source_id.trim().to_owned();
    if source_id.is_empty() {
        return Err("CATALOG_INVALID".into());
    }

    let registration = BatchRegistration::register(batch_id)?;
    let token = registration.token.clone();

    let (revision, cat, network) = catalog::load_source_for_latency(&source_id)
        .await?
        .ok_or_else(|| "CATALOG_NOT_FOUND".to_string())?;

    let (target_ids, group_test_url) = resolve_target_node_ids(
        &cat,
        request.node_ids.as_deref(),
        request.group_name.as_deref(),
    )?;

    let test_url = if let Some(explicit) = request
        .test_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        engine::validate_delay_url(explicit)?
    } else if let Some(group_url) = group_test_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|url| engine::validate_delay_url(url).ok())
    {
        group_url
    } else {
        engine::validate_delay_url(DEFAULT_TEST_URL)?
    };
    let timeout_ms = request
        .timeout_ms
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
    let concurrency = request
        .concurrency
        .unwrap_or(DEFAULT_CONCURRENCY)
        .clamp(MIN_CONCURRENCY, MAX_CONCURRENCY);

    let emit_progress = {
        let app = app.clone();
        move |event: LatencyProgressEvent| {
            let _ = app.emit(LATENCY_PROGRESS_EVENT, &event);
        }
    };

    if target_ids.is_empty() {
        let final_event = LatencyProgressEvent {
            batch_id: batch_id.to_owned(),
            source_id: source_id.clone(),
            completed: 0,
            total: 0,
            done: true,
            cancelled: false,
            results: Vec::new(),
        };
        emit_progress(final_event);
        return Ok(BatchLatencySummary {
            batch_id: batch_id.to_owned(),
            source_id,
            total: 0,
            completed: 0,
            ok_count: 0,
            timeout_count: 0,
            failed_count: 0,
            cancelled: false,
            results: Vec::new(),
        });
    }

    // Check if there are any supported nodes to test at all before starting Mihomo.
    let nodes_by_id: HashMap<&str, &ParsedNode> =
        cat.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let any_testable = target_ids.iter().any(|id| {
        nodes_by_id.get(id.as_str()).is_some_and(|n| {
            n.error.is_none()
                && n.outbound.is_some()
                && !n
                    .outbound
                    .as_ref()
                    .is_some_and(|out| out.get("rules").and_then(Value::as_bool) == Some(true))
        })
    });

    if !any_testable {
        let results: Vec<NodeLatencyResult> = target_ids
            .iter()
            .map(|id| {
                let err = nodes_by_id
                    .get(id.as_str())
                    .and_then(|n| n.error.clone())
                    .or_else(|| Some("PROXY_UNSUPPORTED_OPTION".into()));
                NodeLatencyResult {
                    node_id: id.clone(),
                    status: "unsupported".into(),
                    latency_ms: None,
                    error: err,
                }
            })
            .collect();
        let total = results.len();
        emit_progress(LatencyProgressEvent {
            batch_id: batch_id.to_owned(),
            source_id: source_id.clone(),
            completed: total,
            total,
            done: true,
            cancelled: false,
            results: results.clone(),
        });
        return Ok(BatchLatencySummary {
            batch_id: batch_id.to_owned(),
            source_id,
            total,
            completed: total,
            ok_count: 0,
            timeout_count: 0,
            failed_count: 0,
            cancelled: false,
            results,
        });
    }

    // Acquire or warm up the single pooled Mihomo instance (cancellable during startup!).
    let warm = tokio::select! {
        biased;
        _ = token.cancelled() => {
            let results: Vec<NodeLatencyResult> = target_ids
                .iter()
                .map(|id| NodeLatencyResult {
                    node_id: id.clone(),
                    status: "cancelled".into(),
                    latency_ms: None,
                    error: Some("PROXY_PROBE_CANCELLED".into()),
                })
                .collect();
            let total = results.len();
            emit_progress(LatencyProgressEvent {
                batch_id: batch_id.to_owned(),
                source_id: source_id.clone(),
                completed: 0,
                total,
                done: true,
                cancelled: true,
                results: results.clone(),
            });
            return Ok(BatchLatencySummary {
                batch_id: batch_id.to_owned(),
                source_id,
                total,
                completed: 0,
                ok_count: 0,
                timeout_count: 0,
                failed_count: 0,
                cancelled: true,
                results,
            });
        }
        engine_res = acquire_warm_engine(&source_id, &revision, &cat, &network) => engine_res?,
    };

    let targets: Vec<TargetSpec> = target_ids
        .into_iter()
        .map(|node_id| match warm.node_tags.get(&node_id) {
            Some(target) => TargetSpec {
                node_id,
                target: Some(target.clone()),
                unsupported_reason: None,
            },
            None => {
                let reason = nodes_by_id
                    .get(node_id.as_str())
                    .and_then(|n| n.error.clone())
                    .or_else(|| Some("PROXY_UNSUPPORTED_OPTION".into()));
                TargetSpec {
                    node_id,
                    target: None,
                    unsupported_reason: reason,
                }
            }
        })
        .collect();

    let controller = warm.tunnel.controller();
    let client = delay_client()?;
    let summary = execute_batch_queries(
        batch_id.to_owned(),
        source_id,
        targets,
        controller.endpoint,
        controller.secret,
        test_url,
        Duration::from_millis(timeout_ms),
        concurrency,
        client,
        token,
        emit_progress,
    )
    .await;
    warm.touch();
    Ok(summary)
}

/// Core FlClash two-budget bounded concurrency engine.
/// Factored over `(endpoint, secret, client, token, on_progress)` so unit tests can drive
/// 150+ concurrent nodes against a localhost mock Mihomo HTTP server deterministically.
#[allow(clippy::too_many_arguments)]
async fn execute_batch_queries<F>(
    batch_id: String,
    source_id: String,
    targets: Vec<TargetSpec>,
    endpoint: String,
    secret: String,
    test_url: String,
    per_node_timeout: Duration,
    concurrency: usize,
    client: reqwest::Client,
    token: BatchCancelToken,
    on_progress: F,
) -> BatchLatencySummary
where
    F: Fn(LatencyProgressEvent) + Send + Sync,
{
    let total = targets.len();
    let order_index: HashMap<String, usize> = targets
        .iter()
        .enumerate()
        .map(|(idx, t)| (t.node_id.clone(), idx))
        .collect();

    let mut all_results: Vec<NodeLatencyResult> = Vec::with_capacity(total);
    let mut pending_flush: Vec<NodeLatencyResult> = Vec::new();
    let mut completed_non_cancelled = 0usize;

    let semaphore = Arc::new(Semaphore::new(concurrency.clamp(1, MAX_CONCURRENCY)));
    let (tx, mut rx) = mpsc::unbounded_channel::<NodeLatencyResult>();
    let mut handles = Vec::new();

    for target in targets {
        let Some(delay_target) = target.target else {
            let res = NodeLatencyResult {
                node_id: target.node_id,
                status: "unsupported".into(),
                latency_ms: None,
                error: target.unsupported_reason,
            };
            completed_non_cancelled += 1;
            all_results.push(res.clone());
            pending_flush.push(res);
            continue;
        };

        let semaphore = semaphore.clone();
        let tx = tx.clone();
        let client = client.clone();
        let endpoint = endpoint.clone();
        let secret = secret.clone();
        let test_url = test_url.clone();
        let token = token.clone();
        let node_id = target.node_id;

        handles.push(tokio::spawn(async move {
            // Budget 1 (Queue Wait): Acquire a concurrency slot BEFORE starting the node timeout.
            // Queued nodes #25..#300 NEVER lose their probe budget waiting in the queue!
            let _permit = tokio::select! {
                biased;
                _ = token.cancelled() => {
                    let _ = tx.send(NodeLatencyResult {
                        node_id,
                        status: "cancelled".into(),
                        latency_ms: None,
                        error: Some("PROXY_PROBE_CANCELLED".into()),
                    });
                    return;
                }
                acquired = semaphore.acquire_owned() => match acquired {
                    Ok(permit) => permit,
                    Err(_) => return,
                }
            };

            if token.is_cancelled() {
                let _ = tx.send(NodeLatencyResult {
                    node_id,
                    status: "cancelled".into(),
                    latency_ms: None,
                    error: Some("PROXY_PROBE_CANCELLED".into()),
                });
                return;
            }

            // Budget 2 (Per-Node Execution): Timeout starts strictly AFTER acquiring permit.
            let outcome = tokio::select! {
                biased;
                _ = token.cancelled() => {
                    let _ = tx.send(NodeLatencyResult {
                        node_id,
                        status: "cancelled".into(),
                        latency_ms: None,
                        error: Some("PROXY_PROBE_CANCELLED".into()),
                    });
                    return;
                }
                outcome = query_delay_pooled(
                    &client,
                    &endpoint,
                    &secret,
                    delay_target.provider.as_deref(),
                    &delay_target.tag,
                    &test_url,
                    per_node_timeout,
                ) => outcome,
            };

            let result = match outcome {
                DelayOutcome::Ok(ms) => NodeLatencyResult {
                    node_id,
                    status: "ok".into(),
                    latency_ms: Some(ms),
                    error: None,
                },
                DelayOutcome::Timeout => NodeLatencyResult {
                    node_id,
                    status: "timeout".into(),
                    latency_ms: None,
                    error: Some("PROXY_PROBE_TIMEOUT".into()),
                },
                DelayOutcome::Failed(code) => NodeLatencyResult {
                    node_id,
                    status: "failed".into(),
                    latency_ms: None,
                    error: Some(code),
                },
            };
            let _ = tx.send(result);
        }));
    }
    drop(tx);

    // Flush unsupported entries immediately if they already reached threshold.
    if pending_flush.len() >= FLUSH_BATCH_SIZE {
        on_progress(LatencyProgressEvent {
            batch_id: batch_id.clone(),
            source_id: source_id.clone(),
            completed: completed_non_cancelled,
            total,
            done: false,
            cancelled: token.is_cancelled(),
            results: std::mem::take(&mut pending_flush),
        });
    }

    let mut flush_timer = tokio::time::interval(FLUSH_INTERVAL);
    flush_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate first tick so timer fires 200ms later.
    flush_timer.tick().await;

    loop {
        tokio::select! {
            maybe_res = rx.recv() => {
                match maybe_res {
                    Some(res) => {
                        if res.status != "cancelled" {
                            completed_non_cancelled += 1;
                        }
                        all_results.push(res.clone());
                        pending_flush.push(res);
                        if pending_flush.len() >= FLUSH_BATCH_SIZE {
                            on_progress(LatencyProgressEvent {
                                batch_id: batch_id.clone(),
                                source_id: source_id.clone(),
                                completed: completed_non_cancelled,
                                total,
                                done: false,
                                cancelled: token.is_cancelled(),
                                results: std::mem::take(&mut pending_flush),
                            });
                        }
                    }
                    None => break,
                }
            }
            _ = flush_timer.tick() => {
                if !pending_flush.is_empty() {
                    on_progress(LatencyProgressEvent {
                        batch_id: batch_id.clone(),
                        source_id: source_id.clone(),
                        completed: completed_non_cancelled,
                        total,
                        done: false,
                        cancelled: token.is_cancelled(),
                        results: std::mem::take(&mut pending_flush),
                    });
                }
            }
        }
    }

    for handle in handles {
        let _ = handle.await;
    }

    let cancelled = token.is_cancelled();
    on_progress(LatencyProgressEvent {
        batch_id: batch_id.clone(),
        source_id: source_id.clone(),
        completed: completed_non_cancelled,
        total,
        done: true,
        cancelled,
        results: std::mem::take(&mut pending_flush),
    });

    // Restore original target ordering in the returned summary for deterministic consumers.
    all_results.sort_by_key(|res| order_index.get(&res.node_id).copied().unwrap_or(usize::MAX));

    let ok_count = all_results.iter().filter(|r| r.status == "ok").count();
    let timeout_count = all_results.iter().filter(|r| r.status == "timeout").count();
    let failed_count = all_results.iter().filter(|r| r.status == "failed").count();

    BatchLatencySummary {
        batch_id,
        source_id,
        total,
        completed: completed_non_cancelled,
        ok_count,
        timeout_count,
        failed_count,
        cancelled,
        results: all_results,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Path as AxumPath, Query, State},
        http::{HeaderMap, StatusCode},
        routing::get,
        Json, Router,
    };
    use std::sync::atomic::AtomicUsize;

    #[derive(Clone)]
    struct MockMihomoState {
        expected_secret: String,
        in_flight: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
        ok_delay_ms: u64,
        hang_ms: u64,
    }

    async fn mock_delay_handler(
        AxumPath(tag): AxumPath<String>,
        Query(_params): Query<HashMap<String, String>>,
        headers: HeaderMap,
        State(state): State<MockMihomoState>,
    ) -> (StatusCode, Json<Value>) {
        let auth = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        if auth != Some(&format!("Bearer {}", state.expected_secret)) {
            return (StatusCode::UNAUTHORIZED, Json(json!({"message": "unauthorized"})));
        }

        let current = state.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        state.max_in_flight.fetch_max(current, Ordering::SeqCst);

        struct Guard(Arc<AtomicUsize>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _guard = Guard(state.in_flight.clone());

        if tag.starts_with("fast-ok-") {
            tokio::time::sleep(Duration::from_millis(state.ok_delay_ms)).await;
            let idx: u64 = tag
                .trim_start_matches("fast-ok-")
                .parse()
                .unwrap_or(1);
            (StatusCode::OK, Json(json!({"delay": 20 + (idx % 200)})))
        } else if tag.starts_with("tls-fail-") {
            tokio::time::sleep(Duration::from_millis(5)).await;
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"message": "An error occurred in the delay test: x509: certificate signed by unknown authority"})),
            )
        } else if tag.starts_with("dns-fail-") {
            tokio::time::sleep(Duration::from_millis(5)).await;
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"message": "dial tcp: lookup bad.invalid: no such host"})),
            )
        } else if tag.starts_with("timeout-504-") {
            tokio::time::sleep(Duration::from_millis(10)).await;
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({"message": "Timeout"})),
            )
        } else if tag.starts_with("hang-") {
            tokio::time::sleep(Duration::from_millis(state.hang_ms)).await;
            (StatusCode::OK, Json(json!({"delay": 999})))
        } else {
            (StatusCode::NOT_FOUND, Json(json!({"message": "proxy not found"})))
        }
    }

    async fn mock_provider_delay_handler(
        AxumPath((provider, tag)): AxumPath<(String, String)>,
        Query(_params): Query<HashMap<String, String>>,
        headers: HeaderMap,
        State(state): State<MockMihomoState>,
    ) -> (StatusCode, Json<Value>) {
        let auth = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        if auth != Some(&format!("Bearer {}", state.expected_secret)) {
            return (StatusCode::UNAUTHORIZED, Json(json!({"message": "unauthorized"})));
        }

        let current = state.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        state.max_in_flight.fetch_max(current, Ordering::SeqCst);

        struct Guard(Arc<AtomicUsize>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _guard = Guard(state.in_flight.clone());

        tokio::time::sleep(Duration::from_millis(10)).await;
        match (provider.as_str(), tag.as_str()) {
            ("Airport_01", "🇭🇰 HK 01") => (StatusCode::OK, Json(json!({"delay": 42}))),
            ("Airport_02", "🇭🇰 HK 01") => (StatusCode::OK, Json(json!({"delay": 188}))),
            ("Airport_02", "tls-broken") => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"message": "tls: bad certificate"})),
            ),
            ("Airport_02", "slow-timeout") => (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({"message": "Timeout"})),
            ),
            _ => (StatusCode::NOT_FOUND, Json(json!({"message": "Resource not found"}))),
        }
    }

    async fn spawn_mock_mihomo(state: MockMihomoState) -> String {
        let app = Router::new()
            .route("/proxies/{tag}/delay", get(mock_delay_handler))
            .route(
                "/providers/proxies/{provider}/{tag}/healthcheck",
                get(mock_provider_delay_handler),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    fn inline_target(node_id: String, tag: String) -> TargetSpec {
        TargetSpec {
            node_id,
            target: Some(NodeDelayTarget {
                tag,
                provider: None,
            }),
            unsupported_reason: None,
        }
    }

    #[tokio::test]
    async fn batch_latency_160_nodes_two_budget_concurrency_and_streaming() {
        // 160 nodes with concurrency=8 and 60ms server latency -> ~1.2s total wall-clock,
        // intentionally EXCEEDING per_node_timeout (400ms)!
        // With two-budget isolation, EVERY queued ok node keeps its full 400ms budget
        // after acquiring a semaphore slot and succeeds without false timeout!
        let secret = "test-secret-160".to_string();
        let state = MockMihomoState {
            expected_secret: secret.clone(),
            in_flight: Arc::new(AtomicUsize::new(0)),
            max_in_flight: Arc::new(AtomicUsize::new(0)),
            ok_delay_ms: 55,
            hang_ms: 3_000,
        };
        let endpoint = spawn_mock_mihomo(state.clone()).await;

        let mut targets = Vec::new();
        for i in 0..140 {
            targets.push(inline_target(format!("node-ok-{i}"), format!("fast-ok-{i}")));
        }
        for i in 0..6 {
            targets.push(inline_target(format!("node-tls-{i}"), format!("tls-fail-{i}")));
        }
        for i in 0..4 {
            targets.push(inline_target(format!("node-dns-{i}"), format!("dns-fail-{i}")));
        }
        for i in 0..5 {
            targets.push(inline_target(
                format!("node-to504-{i}"),
                format!("timeout-504-{i}"),
            ));
        }
        for i in 0..3 {
            targets.push(inline_target(format!("node-hang-{i}"), format!("hang-{i}")));
        }
        for i in 0..2 {
            targets.push(TargetSpec {
                node_id: format!("node-unsup-{i}"),
                target: None,
                unsupported_reason: Some("PROXY_UNSUPPORTED_OPTION".into()),
            });
        }
        assert_eq!(targets.len(), 160);

        let events: Arc<Mutex<Vec<LatencyProgressEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_sink = events.clone();
        let started = Instant::now();
        let summary = execute_batch_queries(
            "batch-160".into(),
            "src-1".into(),
            targets,
            endpoint,
            secret,
            DEFAULT_TEST_URL.into(),
            Duration::from_millis(400),
            8,
            build_delay_client().expect("delay client"),
            BatchCancelToken::new(),
            move |ev| {
                events_sink.lock().unwrap().push(ev);
            },
        )
        .await;
        let elapsed = started.elapsed();

        assert!(
            elapsed >= Duration::from_millis(600),
            "batch wall clock ({elapsed:?}) should exceed per-node timeout (400ms) to exercise two-budget isolation"
        );
        assert!(
            state.max_in_flight.load(Ordering::SeqCst) <= 8,
            "bounded semaphore must never exceed concurrency=8, saw {}",
            state.max_in_flight.load(Ordering::SeqCst)
        );
        assert_eq!(summary.total, 160);
        assert_eq!(summary.completed, 160);
        assert!(!summary.cancelled);
        assert_eq!(summary.ok_count, 140, "all 140 ok nodes including queued tail must pass");
        assert_eq!(summary.timeout_count, 8, "5x 504 + 3x hang must report timeout");
        assert_eq!(summary.failed_count, 10, "6x TLS + 4x DNS must fast-fail");

        // Verify distinct status & short error code classification.
        let tls_res = summary
            .results
            .iter()
            .find(|r| r.node_id == "node-tls-0")
            .unwrap();
        assert_eq!(tls_res.status, "failed");
        assert_eq!(tls_res.error.as_deref(), Some("PROXY_TLS_FAILED"));

        let dns_res = summary
            .results
            .iter()
            .find(|r| r.node_id == "node-dns-0")
            .unwrap();
        assert_eq!(dns_res.status, "failed");
        assert_eq!(dns_res.error.as_deref(), Some("PROXY_DNS_FAILED"));

        let unsup_res = summary
            .results
            .iter()
            .find(|r| r.node_id == "node-unsup-0")
            .unwrap();
        assert_eq!(unsup_res.status, "unsupported");

        // Verify progressive streaming events + final done=true event.
        let recorded = events.lock().unwrap();
        assert!(
            recorded.len() >= 10,
            "expected progressive batches across 160 nodes, got {}",
            recorded.len()
        );
        assert!(recorded.last().unwrap().done);
        assert!(!recorded.first().unwrap().done);
        let streamed_total: usize = recorded.iter().map(|e| e.results.len()).sum();
        assert_eq!(streamed_total, 160);
    }

    #[tokio::test]
    async fn batch_latency_instant_cancellation_stops_queued_and_inflight_nodes() {
        let secret = "test-secret-cancel".to_string();
        let state = MockMihomoState {
            expected_secret: secret.clone(),
            in_flight: Arc::new(AtomicUsize::new(0)),
            max_in_flight: Arc::new(AtomicUsize::new(0)),
            ok_delay_ms: 50,
            hang_ms: 10_000,
        };
        let endpoint = spawn_mock_mihomo(state).await;

        let targets: Vec<TargetSpec> = (0..150)
            .map(|i| inline_target(format!("hang-node-{i}"), format!("hang-{i}")))
            .collect();

        let batch_id = format!("cancel-test-{}", uuid::Uuid::new_v4());
        let reg = BatchRegistration::register(&batch_id).expect("register batch");
        let token = reg.token.clone();

        let cancel_id = batch_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            assert!(cancel_batch(&cancel_id), "active batch must cancel");
        });

        let started = Instant::now();
        let summary = execute_batch_queries(
            batch_id.clone(),
            "src-cancel".into(),
            targets,
            endpoint,
            secret,
            DEFAULT_TEST_URL.into(),
            Duration::from_secs(10),
            16,
            build_delay_client().expect("delay client"),
            token,
            |_| {},
        )
        .await;
        let elapsed = started.elapsed();
        drop(reg);

        assert!(summary.cancelled);
        assert!(
            elapsed < Duration::from_secs(2),
            "cancellation must abort promptly instead of waiting 10s, took {elapsed:?}"
        );
        assert_eq!(summary.total, 150);
        assert_eq!(summary.ok_count, 0);
        assert!(
            summary.results.iter().all(|r| r.status == "cancelled"),
            "all interrupted hanging nodes must report cancelled"
        );
        assert!(
            !cancel_batch(&batch_id),
            "cancelling already-finished batch returns false"
        );
    }

    #[tokio::test]
    async fn batch_latency_provider_backed_nodes_and_duplicate_names_across_providers() {
        let secret = "test-secret-providers".to_string();
        let state = MockMihomoState {
            expected_secret: secret.clone(),
            in_flight: Arc::new(AtomicUsize::new(0)),
            max_in_flight: Arc::new(AtomicUsize::new(0)),
            ok_delay_ms: 10,
            hang_ms: 1_000,
        };
        let endpoint = spawn_mock_mihomo(state).await;

        // Verify collect_native_node_tags preserves distinct provider for duplicate raw node names.
        let synthetic_catalog = ParsedCatalog {
            native: None,
            groups: vec![],
            nodes: vec![
                ParsedNode {
                    id: "prov-1-hk".into(),
                    name: "🇭🇰 HK 01".into(),
                    protocol: "vless".into(),
                    outbound: Some(json!({
                        "type": "mihomo-profile-ref",
                        "name": "🇭🇰 HK 01",
                        "provider": "Airport_01"
                    })),
                    error: None,
                },
                ParsedNode {
                    id: "prov-2-hk".into(),
                    name: "🇭🇰 HK 01 (Airport_02)".into(),
                    protocol: "anytls".into(),
                    outbound: Some(json!({
                        "type": "mihomo-profile-ref",
                        "name": "🇭🇰 HK 01",
                        "provider": "Airport_02"
                    })),
                    error: None,
                },
                ParsedNode {
                    id: "prov-2-tls".into(),
                    name: "tls-broken".into(),
                    protocol: "trojan".into(),
                    outbound: Some(json!({
                        "type": "mihomo-profile-ref",
                        "name": "tls-broken",
                        "provider": "Airport_02"
                    })),
                    error: None,
                },
                ParsedNode {
                    id: "prov-2-timeout".into(),
                    name: "slow-timeout".into(),
                    protocol: "hysteria2".into(),
                    outbound: Some(json!({
                        "type": "mihomo-profile-ref",
                        "name": "slow-timeout",
                        "provider": "Airport_02"
                    })),
                    error: None,
                },
                ParsedNode {
                    id: "inline-ok".into(),
                    name: "fast-ok-7".into(),
                    protocol: "vless".into(),
                    outbound: Some(json!({
                        "type": "mihomo-profile-ref",
                        "name": "fast-ok-7",
                        "provider": null
                    })),
                    error: None,
                },
            ],
        };

        let map = collect_native_node_tags(&synthetic_catalog);
        assert_eq!(map.len(), 5);
        assert_eq!(map["prov-1-hk"].provider.as_deref(), Some("Airport_01"));
        assert_eq!(map["prov-2-hk"].provider.as_deref(), Some("Airport_02"));
        assert_eq!(map["prov-1-hk"].tag, "🇭🇰 HK 01");
        assert_eq!(map["prov-2-hk"].tag, "🇭🇰 HK 01");
        assert_eq!(map["inline-ok"].provider, None);

        let targets: Vec<TargetSpec> = synthetic_catalog
            .nodes
            .iter()
            .map(|n| TargetSpec {
                node_id: n.id.clone(),
                target: map.get(&n.id).cloned(),
                unsupported_reason: None,
            })
            .collect();

        let summary = execute_batch_queries(
            "batch-providers".into(),
            "src-native".into(),
            targets,
            endpoint,
            secret,
            DEFAULT_TEST_URL.into(),
            Duration::from_secs(2),
            4,
            build_delay_client().expect("delay client"),
            BatchCancelToken::new(),
            |_| {},
        )
        .await;

        assert_eq!(summary.total, 5);
        assert_eq!(summary.ok_count, 3, "both provider-backed duplicate HK nodes + 1 inline node must pass");
        assert_eq!(summary.failed_count, 1);
        assert_eq!(summary.timeout_count, 1);

        let r1 = summary.results.iter().find(|r| r.node_id == "prov-1-hk").unwrap();
        let r2 = summary.results.iter().find(|r| r.node_id == "prov-2-hk").unwrap();
        let r_tls = summary.results.iter().find(|r| r.node_id == "prov-2-tls").unwrap();
        let r_to = summary.results.iter().find(|r| r.node_id == "prov-2-timeout").unwrap();
        let r_inline = summary.results.iter().find(|r| r.node_id == "inline-ok").unwrap();

        assert_eq!(r1.status, "ok");
        assert_eq!(r1.latency_ms, Some(42));
        assert_eq!(r2.status, "ok");
        assert_eq!(r2.latency_ms, Some(188));
        assert_eq!(r_tls.status, "failed");
        assert_eq!(r_tls.error.as_deref(), Some("PROXY_TLS_FAILED"));
        assert_eq!(r_to.status, "timeout");
        assert_eq!(r_inline.status, "ok");
        assert_eq!(r_inline.latency_ms, Some(27));
    }

    #[test]
    fn resolve_target_node_ids_ignores_empty_selector_group_test_url() {
        let cat = ParsedCatalog {
            native: None,
            nodes: vec![ParsedNode {
                id: "n-1".into(),
                name: "HK 01".into(),
                protocol: "vless".into(),
                outbound: Some(json!({"type": "mihomo-profile-ref", "name": "HK 01"})),
                error: None,
            }],
            groups: vec![super::super::codex_proxy_subscription_parser::ParsedGroup {
                id: "g-1".into(),
                name: "良心云".into(),
                kind: "select".into(),
                members: vec!["HK 01".into()],
                url: Some(String::new()),
                interval: None,
                tolerance: None,
                error: None,
                native: None,
            }],
        };

        let (ids, group_url) = resolve_target_node_ids(&cat, None, Some("良心云")).unwrap();
        assert_eq!(ids, vec!["n-1"]);
        assert_eq!(group_url, None, "empty group url must become None");

        let (ids2, group_url2) =
            resolve_target_node_ids(&cat, Some(&["n-1".to_string()]), Some("良心云")).unwrap();
        assert_eq!(ids2, vec!["n-1"]);
        assert_eq!(group_url2, None);
    }
}
