//! User-owned proxy sources. Secrets stay in an encrypted local catalog; IPC only gets summaries.
//! Account bindings are snapshots: refresh cannot reroute them; removing a source unbinds them.
use super::{
    account, atomic_write, codex_proxy_catalog_binding as binding,
    codex_proxy_manual_import as manual,
    codex_proxy_subscription_parser::{self as parser, ParsedCatalog},
    secure_account_storage,
};
#[cfg(test)]
#[path = "codex_proxy_import_tests.rs"]
mod import_tests;
/// 自建多节点策略的纯逻辑；与来源存储解耦，便于单独校验与单测。
#[path = "codex_proxy_strategy.rs"]
pub mod strategy;
#[path = "codex_proxy_subscription_url.rs"]
mod subscription_url;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    error::Error as _,
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc, LazyLock, Mutex,
    },
    time::{Duration, Instant},
};
pub use strategy::{StrategyMember, StrategyOptions};

const MAX_BODY: usize = parser::MAX_BYTES;
// Subscription servers choose their protocol set by client and version.
const VERGE_USER_AGENT: &str = "clash-verge/v2.6.0";
const MAX_STORE: u64 = 64 * 1024 * 1024;
const MAX_SOURCES: usize = 32;
const REFRESH_INTERVAL_MS: i64 = 6 * 60 * 60 * 1000;
const PARSER_VERSION: u8 = 4;
const DEFAULT_LATENCY_URL: &str = "http://www.gstatic.com/generate_204";
static DOWNLOADS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
static IO: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
static JOBS: LazyLock<Mutex<HashMap<String, Job>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static SOURCES_BUSY: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
static AUTO_STARTED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Serialize, Deserialize)]
struct Source {
    id: String,
    name: String,
    kind: String,
    url: Option<String>,
    #[serde(default)]
    subscription: manual::SubscriptionRequest,
    catalog: ParsedCatalog,
    updated_at: i64,
    last_attempt_at: Option<i64>,
    #[serde(default)]
    auto_update: bool,
    error: Option<String>,
    revision: String,
    #[serde(default)]
    network: super::codex_proxy_network::NetworkOptions,
    /// 来源默认项只用于账号草稿预填；旧文件缺失该字段时按“无默认项”处理。
    #[serde(default)]
    default: Option<SourceDefault>,
    /// 默认项因节点消失被清除后置位，直到用户重新设置或清除。
    #[serde(default)]
    default_invalidated: bool,
    /// 仅策略来源有值：成员副本对应的原始来源身份；旧文件缺失该字段时按 None 处理。
    #[serde(default)]
    strategy_members: Option<Vec<StrategyMemberRecord>>,
    /// 订阅响应头里的用量与到期：只保存数字与时间戳，不保存响应头原文；
    /// 手动来源与旧文件缺失该字段时按“没有用量信息”处理。
    #[serde(default)]
    usage: Option<SourceUsage>,
    /// Only a successful import/refresh advances this marker. Older subscriptions
    /// are retried in the background without blocking catalog reads.
    #[serde(default)]
    parser_version: u8,
    /// Optional local file path remembered when importing from disk so Refresh reloads from disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_file_path: Option<String>,
}
/// 订阅用量（`subscription-userinfo` 响应头）：全部为数字，单位为字节与毫秒时间戳。
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceUsage {
    /// 已上传与已下载字节；订阅端未提供时按 0 处理。
    #[serde(default)]
    pub upload: u64,
    #[serde(default)]
    pub download: u64,
    /// 套餐总流量；0 表示未知，界面不得据此算出 0%。
    #[serde(default)]
    pub total: u64,
    /// 到期时间（毫秒）；没有该字段表示订阅不限时或未提供。
    #[serde(default)]
    pub expire_at: Option<i64>,
    /// 最后一次成功读到用量的时间（毫秒），供界面判断数据新旧。
    #[serde(default)]
    pub at: i64,
}
/// 策略成员的真实来源身份：编辑策略时据此精确回读原来源节点，绝不按显示名猜测。
/// 只保存来源与节点的稳定 ID 及展示名，不含任何地址或凭据。
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StrategyMemberRecord {
    source_id: String,
    item_id: String,
    /// 副本名：内核按名称区分成员，同名去重后这里只留真正进入 catalog 的那个。
    name: String,
    /// 保存时的原来源名；来源改名后再次保存策略即刷新。
    source_name: String,
}
/// 已保存的来源默认项：稳定的资源 ID 与手选组成员，绝不保存节点地址或凭据。
#[derive(Clone, Serialize, Deserialize)]
struct SourceDefault {
    item_id: String,
    #[serde(default)]
    group_id: Option<String>,
    #[serde(default)]
    selections: BTreeMap<String, String>,
}
#[derive(Serialize, Deserialize)]
struct Store {
    version: u8,
    sources: Vec<Source>,
}
impl Default for Store {
    fn default() -> Self {
        Self {
            version: 1,
            sources: vec![],
        }
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogView {
    pub sources: Vec<SourceView>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceView {
    native_profile: bool,
    network: super::codex_proxy_network::NetworkOptions,
    ipv6_default: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_file_path: Option<String>,
    id: String,
    name: String,
    kind: String,
    updated_at: i64,
    revision: String,
    last_attempt_at: Option<i64>,
    auto_update: bool,
    error: Option<String>,
    needs_refresh: bool,
    default: Option<SourceDefaultView>,
    default_invalidated: bool,
    /// 仅策略来源有值：编辑弹框据此恢复上次保存的健康检查参数。
    strategy_options: Option<Value>,
    /// 仅策略来源有值：编辑弹框据此精确恢复每个成员的原来源节点。
    strategy_members: Option<Vec<StrategyMemberRecord>>,
    /// 订阅响应头里的用量与到期；没有该数据的来源不返回。
    usage: Option<SourceUsage>,
    nodes: Vec<NodeView>,
    groups: Vec<GroupView>,
}
/// 默认项的公开视图：只有资源 ID 与成员名，不含任何凭据。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceDefaultView {
    item_id: String,
    group_id: Option<String>,
    selections: BTreeMap<String, String>,
}
#[derive(Serialize)]
pub struct NodeView {
    #[serde(rename = "dialerProxy")]
    dialer_proxy: Option<String>,
    server: Option<String>,
    port: Option<u16>,
    insecure: bool,
    udp: Option<bool>,
    id: String,
    name: String,
    protocol: String,
    supported: bool,
    error: Option<String>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupView {
    native_selection: Option<String>,
    id: String,
    name: String,
    kind: String,
    members: Vec<String>,
    supported: bool,
    error: Option<String>,
    issues: Vec<parser::GroupIssue>,
    insecure_node_ids: Vec<String>,
    test_url: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    hidden: bool,
}
fn node_udp(node: &parser::ParsedNode) -> Option<bool> {
    let outbound = node.outbound.as_ref()?;
    let native = if outbound["type"] == "mihomo" {
        &outbound["proxy"]
    } else {
        outbound
    };
    match native["type"].as_str()? {
        "hysteria" | "hysteria2" | "tuic" => Some(true),
        "http" | "ssh" => Some(false),
        "ss" | "ssr" | "shadowsocks" | "socks" | "socks5" | "vmess" | "vless" | "trojan"
        | "wireguard" | "snell" | "anytls" | "mieru" => {
            Some(native.get("udp").and_then(Value::as_bool).unwrap_or(false))
        }
        _ => None,
    }
}

fn latency_url(group: Option<&parser::ParsedGroup>) -> Result<String, String> {
    let raw = group
        .and_then(|group| group.url.as_deref())
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .unwrap_or(DEFAULT_LATENCY_URL);
    let url = url::Url::parse(raw).map_err(|_| "CATALOG_INVALID")?;
    if raw.len() > 2048
        || raw.chars().any(char::is_control)
        || !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("CATALOG_INVALID".into());
    }
    Ok(url.into())
}

fn public_latency_url(group: &parser::ParsedGroup) -> Option<String> {
    let raw = latency_url(Some(group)).ok()?;
    let url = url::Url::parse(&raw).ok()?;
    // A custom health-check URL can contain a secret query even without URL
    // userinfo; it may be used locally but must not enter display metadata.
    if url.query().is_some() {
        return None;
    }
    Some(raw)
}

fn latency_target_url(
    catalog: &ParsedCatalog,
    node_id: &str,
    group_id: Option<&str>,
) -> Result<String, String> {
    let node = catalog
        .nodes
        .iter()
        .find(|node| node.id == node_id && node.error.is_none() && node.outbound.is_some())
        .ok_or("CATALOG_INVALID")?;
    let group = group_id
        .filter(|id| !id.is_empty())
        .map(|id| {
            catalog
                .groups
                .iter()
                .find(|group| group.id == id)
                .ok_or("CATALOG_NOT_FOUND")
        })
        .transpose()?;
    if let Some(group) = group {
        // A probe runs this one authorized node, not the whole group policy.
        // Unrelated missing/cyclic branches must not hide a reachable healthy
        // candidate. Group permission transactions keep their strict traversal.
        let groups: HashMap<_, _> = catalog
            .groups
            .iter()
            .map(|group| (group.name.as_str(), group))
            .collect();
        let mut visited = HashSet::new();
        let mut pending = vec![group];
        let mut reachable = false;
        let raw_node_name = node
            .outbound
            .as_ref()
            .and_then(|v| v.get("name"))
            .and_then(Value::as_str);
        while let Some(group) = pending.pop() {
            if !visited.insert(group.name.as_str()) {
                continue;
            }
            if group.members.contains(&node.name)
                || raw_node_name.is_some_and(|raw| group.members.iter().any(|m| m == raw))
            {
                reachable = true;
                break;
            }
            pending.extend(
                group
                    .members
                    .iter()
                    .filter_map(|name| groups.get(name.as_str()).copied()),
            );
        }
        if !reachable {
            return Err("CATALOG_INVALID".into());
        }
    }
    latency_url(group)
}

fn view(store: &Store) -> CatalogView {
    CatalogView {
        sources: store
            .sources
            .iter()
            .map(|s| {
                let issues = parser::group_issues(&s.catalog);
                SourceView {
                    native_profile: s.catalog.native.is_some(),
                    network: s.network.clone(),
                    ipv6_default: s.catalog.native.as_ref().is_none_or(|profile| {
                        super::codex_proxy_network::ipv6_default(&profile.config)
                    }),
                    local_file_path: s.local_file_path.clone(),
                    id: s.id.clone(),
                    name: s.name.clone(),
                    kind: s.kind.clone(),
                    updated_at: s.updated_at,
                    revision: s.revision.clone(),
                    last_attempt_at: s.last_attempt_at,
                    auto_update: has_subscription_url(s) && s.auto_update,
                    error: s.error.clone(),
                    needs_refresh: s.parser_version < PARSER_VERSION
                        && s.kind == "subscription"
                        && s.catalog
                            .nodes
                            .iter()
                            .any(|node| node.outbound.is_none() && node.error.is_some()),
                    default: s.default.as_ref().map(|d| SourceDefaultView {
                        item_id: d.item_id.clone(),
                        group_id: d.group_id.clone(),
                        selections: d.selections.clone(),
                    }),
                    default_invalidated: s.default_invalidated,
                    strategy_options: (s.kind == strategy::KIND)
                        .then(|| strategy::options_view(&s.catalog))
                        .flatten(),
                    usage: (s.kind == "subscription")
                        .then(|| s.usage.clone())
                        .flatten(),
                    strategy_members: (s.kind == strategy::KIND)
                        .then(|| s.strategy_members.clone())
                        .flatten(),
                    nodes: s
                        .catalog
                        .nodes
                        .iter()
                        .map(|n| NodeView {
                            dialer_proxy: parser::dialer(n).map(str::to_owned),
                            server: n.outbound.as_ref().and_then(|v| {
                                let endpoint = if v["type"] == "mihomo" {
                                    &v["proxy"]
                                } else {
                                    v
                                };
                                endpoint["server"].as_str().map(str::to_owned)
                            }),
                            port: n.outbound.as_ref().and_then(|v| {
                                let endpoint = if v["type"] == "mihomo" {
                                    &v["proxy"]
                                } else {
                                    v
                                };
                                endpoint
                                    .get("port")
                                    .or_else(|| endpoint.get("server_port"))
                                    .and_then(serde_json::Value::as_u64)
                                    .and_then(|port| u16::try_from(port).ok())
                            }),
                            insecure: n.outbound.as_ref().is_some_and(|v| binding::is_insecure(v)),
                            udp: node_udp(n),
                            id: n.id.clone(),
                            name: n.name.clone(),
                            protocol: n.protocol.clone(),
                            supported: n.error.is_none() && n.outbound.is_some(),
                            error: n.error.clone(),
                        })
                        .collect(),
                    groups: s
                        .catalog
                        .groups
                        .iter()
                        .zip(issues)
                        .map(|(g, issues)| GroupView {
                            native_selection: s
                                .catalog
                                .native
                                .as_ref()
                                .and_then(|_| g.native.as_ref())
                                .and_then(|v| v["default-selected"].as_str())
                                .map(str::to_owned),
                            id: g.id.clone(),
                            name: g.name.clone(),
                            kind: g.kind.clone(),
                            members: g.members.clone(),
                            supported: g.error.is_none()
                                && (s.catalog.native.is_some()
                                    || strategy::group_supported(&s.kind, &g.kind)),
                            error: g.error.clone(),
                            issues,
                            // Native nodes are engine references. They never need legacy
                            // certificate approval or a fresh graph walk per group.
                            insecure_node_ids: if s.catalog.native.is_some() {
                                Vec::new()
                            } else {
                                parser::reachable_nodes(&s.catalog, &g.id)
                                    .unwrap_or_default()
                                    .into_iter()
                                    .filter(|node| {
                                        node.error.as_deref() == Some("PROXY_TLS_INSECURE")
                                    })
                                    .map(|node| node.id.clone())
                                    .collect()
                            },
                            test_url: public_latency_url(g),
                            hidden: g
                                .native
                                .as_ref()
                                .and_then(|v| v["hidden"].as_bool())
                                .unwrap_or(false),
                        })
                        .collect(),
                }
            })
            .collect(),
    }
}
/// 删除来源前的只读影响预览条目：只含账号 id、展示名与邮箱，不含任何凭据或地址。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceDependencyAccount {
    id: String,
    name: String,
    email: String,
}
/// 删除来源前的只读影响预览：直接绑定该来源的账号、正在引用它的统一代理，以及引用它成员副本的策略。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceDependenciesView {
    client_targets: Vec<super::codex_client_proxy::Dependency>,
    client_target_count: usize,
    source_id: String,
    revision: String,
    accounts: Vec<SourceDependencyAccount>,
    account_count: usize,
    strategies: Vec<String>,
    strategy_count: usize,
    unified_proxy: bool,
}
/// 仍引用该来源成员副本的策略名称：只统计身份记录，不含任何地址或凭据。
fn strategy_dependency_names(sources: &[Source], source_id: &str) -> Vec<String> {
    sources
        .iter()
        .filter(|source| source.kind == strategy::KIND)
        .filter(|source| {
            source
                .strategy_members
                .as_deref()
                .is_some_and(|members| members.iter().any(|member| member.source_id == source_id))
        })
        .map(|source| source.name.clone())
        .collect()
}
/// 只保留直接绑定该来源的账号；展示名沿用账号名，缺失时回落到邮箱与 id。
fn dependency_accounts(
    accounts: Vec<crate::models::codex::CodexAccount>,
    source_id: &str,
) -> Vec<SourceDependencyAccount> {
    accounts
        .into_iter()
        .filter(|account| {
            account
                .egress_proxy_url
                .as_deref()
                .is_some_and(|raw| binding::belongs_to_source(raw, source_id))
        })
        .map(|account| {
            let name = account
                .account_name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    let email = account.email.trim();
                    (!email.is_empty()).then(|| email.to_owned())
                })
                .unwrap_or_else(|| account.id.clone());
            SourceDependencyAccount {
                id: account.id,
                name,
                email: account.email,
            }
        })
        .collect()
}
fn path() -> Result<PathBuf, String> {
    Ok(account::resolve_data_dir()
        .map_err(|_| "CATALOG_STORAGE")?
        .join("codex-proxy-sources.json"))
}
fn read(path: &Path) -> Result<Store, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Store::default()),
        Err(_) => return Err("CATALOG_STORAGE".into()),
    };
    if !metadata.is_file() || metadata.len() > MAX_STORE {
        return Err("CATALOG_STORAGE".into());
    }
    // Read-only decrypt: never restore backups, rotate data or generate a key on a read path.
    let mut store: Store = secure_account_storage::read_account_file_readonly(
        path,
        &path
            .parent()
            .ok_or("CATALOG_STORAGE")?
            .join("secure-account-storage.key"),
    )
    .map_err(|_| "CATALOG_STORAGE")?;
    if store.version != 1 || store.sources.len() > MAX_SOURCES {
        return Err("CATALOG_STORAGE".into());
    }
    for source in &mut store.sources {
        if !has_subscription_url(source) {
            source.auto_update = false;
        }
        parser::revalidate_retained_nodes(&mut source.catalog);
        revalidate_groups(&mut source.catalog).map_err(|_| "CATALOG_STORAGE")?;
    }
    Ok(store)
}
fn mutate<T>(
    path: &Path,
    change: impl FnOnce(&mut Store) -> Result<T, String>,
) -> Result<T, String> {
    let parent = path.parent().ok_or("CATALOG_STORAGE")?;
    fs::create_dir_all(parent).map_err(|_| "CATALOG_STORAGE")?;
    let lock_path = parent.join("codex-proxy-sources.lock");
    if lock_path.is_symlink() {
        return Err("CATALOG_STORAGE".into());
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|_| "CATALOG_STORAGE")?;
    lock.try_lock_exclusive().map_err(|_| "CATALOG_BUSY")?;
    let mut store = read(path)?;
    let result = change(&mut store)?;
    let plain = serde_json::to_vec(&store).map_err(|_| "CATALOG_STORAGE")?;
    if plain.len() as u64 > MAX_STORE / 2 {
        return Err("CATALOG_LIMIT".into());
    }
    let encrypted = secure_account_storage::serialize_account_file("codex-proxy-sources", &store)
        .map_err(|_| "CATALOG_STORAGE")?;
    atomic_write::write_secret_string_atomic(path, &encrypted).map_err(|_| "CATALOG_STORAGE")?;
    Ok(result)
}
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    blocking_with_timeout(Duration::from_secs(10), work).await
}
async fn blocking_with_timeout<T: Send + 'static>(
    timeout: Duration,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let permit = IO.try_acquire().map_err(|_| "CATALOG_BUSY")?;
    tokio::time::timeout(
        timeout,
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        }),
    )
    .await
    .map_err(|_| "CATALOG_TIMEOUT")?
    .map_err(|_| "CATALOG_STORAGE")?
}
pub async fn list() -> Result<CatalogView, String> {
    blocking(|| Ok(view(&read(&path()?)?))).await
}
/// Reorder only source cards. A full ID permutation prevents a stale UI from
/// dropping newly imported sources or resurrecting concurrently removed ones.
pub async fn reorder(source_ids: Vec<String>) -> Result<CatalogView, String> {
    if source_ids.len() > MAX_SOURCES
        || source_ids
            .iter()
            .any(|id| id.trim().is_empty() || id.len() > 256 || id.chars().any(char::is_control))
    {
        return Err("CATALOG_INVALID".into());
    }
    let source_count = source_ids.len();
    let positions: HashMap<_, _> = source_ids
        .into_iter()
        .enumerate()
        .map(|(index, id)| (id, index))
        .collect();
    // Detect duplicates before touching the catalog or acquiring its write lock.
    if positions.len() != source_count {
        return Err("CATALOG_INVALID".into());
    }
    let operation = Operation::begin(uuid::Uuid::new_v4().to_string())?;
    let state = operation.state.clone();
    blocking(move || {
        mutate(&path()?, |store| {
            if store.sources.len() != positions.len()
                || store
                    .sources
                    .iter()
                    .any(|source| !positions.contains_key(&source.id))
            {
                return Err("CATALOG_CHANGED".into());
            }
            commit(&state)?;
            // Read and reorder under the same lock, retaining the latest source
            // metadata and all binding revisions rather than a frontend snapshot.
            store.sources.sort_by_key(|source| positions[&source.id]);
            Ok(view(store))
        })
    })
    .await
}
async fn source(id: &str) -> Result<Source, String> {
    let id = id.to_owned();
    blocking(move || {
        read(&path()?)?
            .sources
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| "CATALOG_NOT_FOUND".into())
    })
    .await
}

/// Internal accessor for the pooled latency core. Never exposes subscription URLs or secrets to IPC.
pub(crate) async fn load_source_for_latency(
    id: &str,
) -> Result<
    Option<(
        String,
        ParsedCatalog,
        super::codex_proxy_network::NetworkOptions,
    )>,
    String,
> {
    match source(id).await {
        Ok(s) => Ok(Some((s.revision, s.catalog, s.network))),
        Err(err) if err == "CATALOG_NOT_FOUND" => Ok(None),
        Err(err) => Err(err),
    }
}
/// Identity-only validation for snapshot consumers: refreshing parameters does not rebind an account.
pub(crate) async fn reference_exists(source_id: &str, item_id: &str) -> Result<bool, String> {
    let source = match source(source_id).await {
        Ok(source) => source,
        Err(error) if error == "CATALOG_NOT_FOUND" => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(source.catalog.nodes.iter().any(|node| node.id == item_id)
        || source.catalog.groups.iter().any(|group| group.id == item_id))
}
fn valid_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > 80
        || name.len() > 256
        || name.chars().any(char::is_control)
        || name.contains("://")
    {
        return Err("CATALOG_NAME".into());
    }
    Ok(name.to_owned())
}

fn safe_generated_name(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.contains('@')
        || raw.contains('/')
        || raw.contains('\\')
        || raw.contains('?')
        || raw.contains("token=")
        || raw.contains("password=")
    {
        return None;
    }
    let name: String = raw.chars().take(80).collect();
    if name.len() > 256 {
        return None;
    }
    valid_name(&name).ok()
}
fn parse_decimal_u64(raw: &str, max: u64) -> Option<u64> {
    if let Ok(value) = raw.parse::<u64>() {
        return (value <= max).then_some(value);
    }
    let parsed = raw.parse::<f64>().ok()?;
    if !parsed.is_finite() || parsed < 0.0 || parsed > max as f64 {
        return None;
    }
    Some(parsed.trunc() as u64)
}

fn parse_decimal_i64(raw: &str) -> Option<i64> {
    if let Ok(value) = raw.parse::<i64>() {
        return (value > 0).then_some(value);
    }
    let parsed = raw.parse::<f64>().ok()?;
    if !parsed.is_finite() || parsed <= 0.0 || parsed > 4_102_444_800.0 {
        return None;
    }
    let value = parsed.trunc() as i64;
    (value > 0).then_some(value)
}

/// 解析订阅响应头 `subscription-userinfo`，形如：
/// `upload=0; download=1024; total=104857600; expire=1759999999`（兼容浮点/科学计数法）。
/// 只接受已知键与非负数值；单个字段非法时忽略该字段，全部缺失或全部非法返回 None。
/// 头里可能带套餐标识等其它字段，一律忽略，也不保存响应头原文。
fn subscription_usage(headers: &reqwest::header::HeaderMap) -> Option<SourceUsage> {
    /// 1 PiB：超过这个量级按解析错误处理，避免界面显示荒唐数值。
    const MAX_BYTES: u64 = 1 << 50;
    let raw = headers
        .get("subscription-userinfo")
        .or_else(|| {
            // Object stores prefix custom metadata with x-amz-meta-, x-oss-meta-, etc.
            headers.iter().find_map(|(key, value)| {
                key.as_str()
                    .ends_with("-subscription-userinfo")
                    .then_some(value)
            })
        })?
        .to_str()
        .ok()?;
    if raw.len() > 1024 {
        return None;
    }
    let (mut upload, mut download, mut total, mut expire) = (None, None, None, None);
    for field in raw.split(';') {
        let Some((key, value)) = field.trim().split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "upload" => upload = parse_decimal_u64(value, MAX_BYTES),
            "download" => download = parse_decimal_u64(value, MAX_BYTES),
            "total" => total = parse_decimal_u64(value, MAX_BYTES),
            // `expire=0` 与负数都表示“没有到期时间”，不当作有效值。
            "expire" => expire = parse_decimal_i64(value),
            _ => {}
        }
    }
    if upload.is_none() && download.is_none() && total.is_none() && expire.is_none() {
        return None;
    }
    Some(SourceUsage {
        upload: upload.unwrap_or(0),
        download: download.unwrap_or(0),
        total: total.unwrap_or(0),
        expire_at: expire.map(|seconds| seconds.saturating_mul(1000)),
        at: chrono::Utc::now().timestamp_millis(),
    })
}

fn strip_profile_extension(name: &str) -> &str {
    for suffix in [".yaml", ".yml", ".txt", ".conf"] {
        let Some(prefix_len) = name.len().checked_sub(suffix.len()) else {
            continue;
        };
        if prefix_len > 0
            && name.is_char_boundary(prefix_len)
            && name[prefix_len..].eq_ignore_ascii_case(suffix)
        {
            return &name[..prefix_len];
        }
    }
    name
}

fn decode_rfc5987_ext_value(raw: &str) -> Option<String> {
    // RFC 5987 ext-value grammar: charset "'" [ language ] "'" value-chars
    let (charset, rest) = raw.split_once('\'')?;
    let (_lang, encoded) = rest.split_once('\'')?;
    let charset_upper = charset.trim().to_ascii_uppercase();
    if !matches!(
        charset_upper.as_str(),
        "UTF-8" | "UTF8" | "ISO-8859-1" | "US-ASCII" | "ASCII"
    ) {
        return None;
    }
    urlencoding::decode(encoded.trim())
        .ok()
        .map(|s| s.into_owned())
}

fn subscription_title(headers: &reqwest::header::HeaderMap) -> Option<String> {
    use base64::Engine as _;
    if let Some(title) = headers
        .get("profile-title")
        .and_then(|v| v.to_str().ok())
        .filter(|s| s.len() <= 2048)
    {
        let decoded = if let Some(encoded) = title.strip_prefix("base64:") {
            base64::engine::general_purpose::STANDARD
                .decode(encoded.trim())
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
        } else {
            Some(title.to_owned())
        };
        if let Some(name) = decoded.and_then(|s| safe_generated_name(&s)) {
            return Some(name);
        }
    }
    let disposition = std::str::from_utf8(
        headers
            .get(reqwest::header::CONTENT_DISPOSITION)?
            .as_bytes(),
    )
    .ok()?;
    if disposition.len() > 2048 {
        return None;
    }
    for key in ["filename*", "filename"] {
        let (mut quoted, mut escaped) = (false, false);
        for field in disposition.split(|ch| {
            if escaped {
                escaped = false;
            } else if quoted && ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = !quoted;
            }
            !quoted && ch == ';'
        }) {
            let Some((k, v)) = field.trim().split_once('=') else {
                continue;
            };
            if !k.trim().eq_ignore_ascii_case(key) {
                continue;
            }
            let raw_val = v.trim().trim_matches('"');
            let decoded = if key == "filename*" {
                match decode_rfc5987_ext_value(raw_val) {
                    Some(decoded) => decoded,
                    None => continue,
                }
            } else {
                urlencoding::decode(raw_val)
                    .map(|s| s.into_owned())
                    .unwrap_or_else(|_| raw_val.to_owned())
            };
            let decoded = decoded.replace("\\\"", "\"");
            let name = strip_profile_extension(&decoded);
            if let Some(name) = safe_generated_name(name) {
                return Some(name);
            }
        }
    }
    None
}
fn fingerprints(store: &Store) -> HashSet<String> {
    store
        .sources
        .iter()
        .flat_map(|s| s.catalog.nodes.iter())
        .filter_map(manual::fingerprint)
        .collect()
}
pub async fn preview(
    input: String,
    options: manual::ImportOptions,
) -> Result<manual::ImportPreview, String> {
    blocking(move || {
        if parser::native::document(&input)?.is_some() {
            return Ok(manual::ImportPreview {
                native_profile: true,
                pending_providers: 0,
                structured: true,
                rows: vec![],
                valid: 0,
                invalid: 0,
                duplicates: 0,
            });
        }
        let mut prepared = manual::prepare(&input, &options, &fingerprints(&read(&path()?)?))?;
        prepared.preview.native_profile = prepared
            .catalog
            .nodes
            .iter()
            .any(parser::native::links::pending);
        Ok(prepared.preview)
    })
    .await
}
pub async fn rename(source_id: String, name: String) -> Result<CatalogView, String> {
    let name = valid_name(&name)?;
    let operation = Operation::begin(uuid::Uuid::new_v4().to_string())?;
    let state = operation.state.clone();
    blocking(move || {
        mutate(&path()?, |store| {
            let source = store
                .sources
                .iter_mut()
                .find(|s| s.id == source_id)
                .ok_or("CATALOG_NOT_FOUND")?;
            // 策略的分组名与来源名保持同步：分组 ID 由来源 ID 派生，改名不会让已有绑定失效。
            if source.kind == strategy::KIND {
                strategy::rename_group(&mut source.catalog, &name)?;
            }
            commit(&state)?;
            source.name = name;
            source.revision = uuid::Uuid::new_v4().to_string();
            Ok(view(store))
        })
    })
    .await
}

pub async fn latency(
    request_id: String,
    source_id: String,
    node_id: String,
    revision: String,
    group_id: Option<String>,
) -> Result<super::codex_proxy_probe::LatencyResult, String> {
    latency_with_preflight(
        request_id,
        Duration::from_secs(30),
        super::codex_proxy_engine_preflight::require(),
        async {
            let s = source(&source_id).await?;
            if s.revision != revision {
                return Err("CATALOG_CHANGED".into());
            }
            let catalog_for_url = s.catalog.clone();
            let node_for_url = node_id.clone();
            let test_url = blocking(move || {
                latency_target_url(&catalog_for_url, &node_for_url, group_id.as_deref())
            })
            .await?;
            super::codex_proxy_latency_pool::measure_single_node(
                &s.id,
                &s.revision,
                &s.catalog,
                &s.network,
                &node_id,
                &test_url,
                Duration::from_secs(8),
            )
            .await
        },
    )
    .await
}

/// Preparation belongs to the same cancellable deadline as the node request.
/// The shared engine check may finish for other callers after cancellation, but
/// this operation can no longer start its catalog read or temporary engine.
async fn latency_with_preflight<T>(
    request_id: String,
    timeout: Duration,
    preflight: impl std::future::Future<Output = Result<(), String>>,
    work: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let op = Operation::begin(request_id)?;
    cancellable(&op, async {
        let deadline = tokio::time::Instant::now() + timeout;
        tokio::time::timeout_at(deadline, async {
            preflight.await?;
            // Cancellation and a completed preflight can become ready together.
            // Recheck before work so select ordering cannot start a stale probe.
            if op.state.load(Ordering::Acquire) == 1 {
                return Err("CATALOG_CANCELLED".into());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("PROXY_PROBE_TIMEOUT".into());
            }
            work.await
        })
        .await
        .map_err(|_| "PROXY_PROBE_TIMEOUT".to_string())?
    })
    .await
}
#[derive(Clone)]
struct Job {
    state: Arc<AtomicU8>,
    created: Instant,
    active: bool,
}
struct Operation {
    id: String,
    state: Arc<AtomicU8>,
}
impl Operation {
    fn begin(id: String) -> Result<Self, String> {
        if uuid::Uuid::parse_str(&id).is_err() {
            return Err("CATALOG_INVALID".into());
        }
        let mut jobs = JOBS.lock().map_err(|_| "CATALOG_BUSY")?;
        jobs.retain(|_, j| j.active || j.created.elapsed() < Duration::from_secs(60));
        if let Some(j) = jobs.get(&id) {
            if j.active {
                return Err("CATALOG_BUSY".into());
            }
            jobs.remove(&id);
            return Err("CATALOG_CANCELLED".into());
        }
        if jobs.len() >= 64 {
            return Err("CATALOG_BUSY".into());
        }
        let state = Arc::new(AtomicU8::new(0));
        jobs.insert(
            id.clone(),
            Job {
                state: state.clone(),
                created: Instant::now(),
                active: true,
            },
        );
        Ok(Self { id, state })
    }
    async fn cancelled(&self) {
        while self.state.load(Ordering::Acquire) != 1 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
impl Drop for Operation {
    fn drop(&mut self) {
        // A timed-out spawn_blocking worker may still be waiting on disk. Revoke
        // its right to publish before removing the cancellation registration.
        let _ = self
            .state
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
        if let Ok(mut jobs) = JOBS.lock() {
            jobs.remove(&self.id);
        }
    }
}
pub fn cancel(id: String) -> Result<(), String> {
    if uuid::Uuid::parse_str(&id).is_err() {
        return Err("CATALOG_INVALID".into());
    }
    let mut jobs = JOBS.lock().map_err(|_| "CATALOG_BUSY")?;
    jobs.retain(|_, j| j.active || j.created.elapsed() < Duration::from_secs(60));
    if let Some(j) = jobs.get(&id) {
        if j.state
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            == Err(2)
        {
            return Err("CATALOG_FINISHING".into());
        }
    } else if jobs.len() < 64 {
        jobs.insert(
            id,
            Job {
                state: Arc::new(AtomicU8::new(1)),
                created: Instant::now(),
                active: false,
            },
        );
    }
    Ok(())
}
pub(crate) struct SourceGuard(String);
impl SourceGuard {
    pub(crate) fn new(id: String) -> Result<Self, String> {
        if !SOURCES_BUSY
            .lock()
            .map_err(|_| "CATALOG_BUSY")?
            .insert(id.clone())
        {
            return Err("CATALOG_BUSY".into());
        }
        Ok(Self(id))
    }
}
impl Drop for SourceGuard {
    fn drop(&mut self) {
        if let Ok(mut busy) = SOURCES_BUSY.lock() {
            busy.remove(&self.0);
        }
    }
}
fn commit(state: &AtomicU8) -> Result<(), String> {
    state
        .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
        .map(|_| ())
        .map_err(|_| "CATALOG_CANCELLED".into())
}
struct Download {
    body: String,
    title: Option<String>,
    usage: Option<SourceUsage>,
}
async fn fetch(url: url::Url, options: &manual::SubscriptionRequest) -> Result<Download, String> {
    let _permit = DOWNLOADS.try_acquire().map_err(|_| "CATALOG_BUSY")?;
    let user_agent = match options.user_agent.trim() {
        "" => VERGE_USER_AGENT,
        custom => custom,
    };
    let mut builder = reqwest::Client::builder()
        .user_agent(
            reqwest::header::HeaderValue::from_str(user_agent).map_err(|_| "CATALOG_INVALID")?,
        )
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(45));
    if options.direct {
        builder = builder.no_proxy();
    } else if !options.proxy.trim().is_empty() {
        let proxy = super::codex_account_proxy::normalize_direct_proxy(&options.proxy)
            .map_err(|_| "CATALOG_URL")?;
        builder = builder.proxy(reqwest::Proxy::all(proxy).map_err(|_| "CATALOG_URL")?);
    }
    let client = builder
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| download_request_error(&error))?;
    fetch_with_client(client, url).await
}

async fn fetch_with_client(client: reqwest::Client, mut url: url::Url) -> Result<Download, String> {
    // No account auth headers, cookies or remote converter. Declared providers
    // load separately inside the same cancellable import transaction.
    let mut previous = Vec::new();
    for hop in 0..=10 {
        let response = client
            .get(url.clone())
            .send()
            .await
            .map_err(|error| download_request_error(&error))?;
        if response.status().is_redirection() {
            if hop == 10 {
                return Err(download_failure("CATALOG_REDIRECT", None));
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|h| h.to_str().ok())
                .ok_or_else(|| download_failure("CATALOG_REDIRECT", None))?;
            let mut next = url
                .join(location)
                .map_err(|_| download_failure("CATALOG_REDIRECT", None))?;
            if !matches!(next.scheme(), "http" | "https")
                || next.host_str().is_none()
                || next.as_str().len() > 8192
            {
                return Err(download_failure("CATALOG_REDIRECT", None));
            }
            // Relative redirects inherit userinfo from Url::join. An absolute
            // redirect to the same origin needs the same Basic auth as well.
            if next.origin() == url.origin()
                && next.username().is_empty()
                && next.password().is_none()
                && !url.username().is_empty()
            {
                next.set_username(url.username())
                    .map_err(|_| "CATALOG_REDIRECT")?;
                next.set_password(url.password())
                    .map_err(|_| "CATALOG_REDIRECT")?;
            }
            previous.push(url);
            url = next;
            continue;
        }
        let title = subscription_title(response.headers()).filter(|name| {
            previous
                .iter()
                .chain([&url])
                .all(|origin| subscription_url::safe_title(origin, name))
        });
        let usage = subscription_usage(response.headers());
        return Ok(Download {
            body: read_response(response).await?,
            title,
            usage,
        });
    }
    Err("CATALOG_DOWNLOAD".into())
}
async fn read_response(response: reqwest::Response) -> Result<String, String> {
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let code = if matches!(status, 401 | 403) {
            "CATALOG_DOWNLOAD_DENIED"
        } else {
            "CATALOG_DOWNLOAD"
        };
        return Err(download_failure(code, Some(status)));
    }
    if response
        .content_length()
        .is_some_and(|l| l > MAX_BODY as u64)
    {
        return Err("CATALOG_LIMIT".into());
    }
    // Keep reqwest's BOM and Content-Type charset handling, while also decompressing
    // unlabeled gzip bodies and bounding the decoded stream even for compressed or
    // chunked responses without Content-Length.
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .cloned();
    let response: tauri::http::Response<reqwest::Body> = response.into();
    let response =
        response.map(|body| reqwest::Body::wrap(http_body_util::Limited::new(body, MAX_BODY)));
    let bytes = reqwest::Response::from(response)
        .bytes()
        .await
        .map_err(|error| download_request_error(&error))?;
    let payload: Vec<u8> = if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
        let decompressed = super::codex_proxy_yaml_preprocess::decompress_if_needed(&bytes)
            .map_err(|_| "CATALOG_FORMAT".to_string())?;
        if decompressed.len() > MAX_BODY {
            return Err("CATALOG_LIMIT".into());
        }
        decompressed
    } else {
        bytes.to_vec()
    };
    let mut rebuilt = tauri::http::Response::builder();
    if let Some(ct) = content_type {
        rebuilt = rebuilt.header(reqwest::header::CONTENT_TYPE, ct);
    }
    let rebuilt = rebuilt
        .body(reqwest::Body::from(payload))
        .map_err(|_| "CATALOG_FORMAT".to_string())?;
    reqwest::Response::from(rebuilt)
        .text()
        .await
        .map_err(|_| "CATALOG_FORMAT".to_string())
}

fn download_failure(code: &'static str, status: Option<u16>) -> String {
    // Neither the URL (which is a credential), response body nor raw error chain
    // may reach logs or IPC. Only fixed categories and HTTP status are observable.
    super::logger::log_warn(&format!(
        "[ProxyCatalog] subscription_download_failed: code={code}, http_status={status:?}"
    ));
    code.into()
}

fn download_request_error(error: &reqwest::Error) -> String {
    let code = if error.is_timeout() {
        "CATALOG_TIMEOUT"
    } else {
        // Skip reqwest's outer Display because it embeds the private URL. Inspect
        // only bounded source causes; their text is never displayed or logged.
        download_cause_code(error.source())
    };
    download_failure(code, None)
}

fn download_cause_code(mut cause: Option<&(dyn std::error::Error + 'static)>) -> &'static str {
    for _ in 0..8 {
        let Some(error) = cause else { break };
        if error.is::<http_body_util::LengthLimitError>() {
            return "CATALOG_LIMIT";
        }
        if error.is::<native_tls::Error>() || error.is::<rustls::Error>() {
            return "CATALOG_DOWNLOAD_TLS";
        }
        let text = error.to_string().to_ascii_lowercase();
        if text.contains("tls") || text.contains("ssl") || text.contains("certificate") {
            return "CATALOG_DOWNLOAD_TLS";
        }
        if text.contains("dns error")
            || text.contains("failed to lookup address")
            || text.contains("name or service not known")
            || text.contains("nodename nor servname provided")
        {
            return "CATALOG_DOWNLOAD_DNS";
        }
        cause = error.source();
    }
    "CATALOG_DOWNLOAD"
}

async fn parse_subscription(
    input: String,
    directory: String,
    rules_name: String,
    refreshing: bool,
) -> Result<ParsedCatalog, String> {
    if input.len() > MAX_BODY {
        return Err("CATALOG_LIMIT".into());
    }
    let (config, input) = blocking(move || Ok((parser::native::document(&input)?, input))).await?;
    if let Some(config) = config {
        // Verge requires a node or provider section in a remote profile.
        // A truncated groups-only response must not replace a good snapshot.
        if config.get("proxies").is_none() && config.get("proxy-providers").is_none() {
            return Err("SUBSCRIPTION_INVALID".into());
        }
        super::codex_proxy_engine_preflight::require().await?;
        return parser::native::inspect_mode(config, directory, rules_name, refreshing).await;
    }
    let mut catalog = blocking(move || parser::parse(&input)).await?;
    if catalog.nodes.iter().any(parser::native::links::pending) {
        super::codex_proxy_engine_preflight::require().await?;
    }
    parser::native::links::resolve(&mut catalog).await?;
    Ok(catalog)
}
async fn cancellable<T>(
    op: &Operation,
    work: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let result = tokio::select! {
        _ = op.cancelled() => Err("CATALOG_CANCELLED".into()),
        result = tokio::time::timeout(Duration::from_secs(60), work) =>
            result.unwrap_or_else(|_| Err("CATALOG_TIMEOUT".into())),
    };
    if result.is_err() {
        // Includes nested disk timeouts, not only the outer network deadline.
        let _ = op
            .state
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
    }
    result
}

pub async fn import(
    request_id: String,
    name: String,
    input: String,
    kind: String,
    options: manual::ImportOptions,
) -> Result<CatalogView, String> {
    let explicit_name = if name.trim().is_empty() {
        None
    } else {
        Some(valid_name(&name)?)
    };
    if !matches!(kind.as_str(), "subscription" | "manual") {
        return Err("CATALOG_INVALID".into());
    }
    let op = Operation::begin(request_id)?;
    cancellable(&op, async {
        let subscription = if kind == "subscription" {
            Some(subscription_url::parse(&input)?)
        } else {
            None
        };
        let url = subscription.as_ref().map(|s| s.url.to_string());
        let _source_guard = url
            .as_ref()
            .map(|url| {
                use sha2::{Digest, Sha256};
                SourceGuard::new(format!("import:{:x}", Sha256::digest(url.as_bytes())))
            })
            .transpose()?;
        let (mut catalog, suggested_name, usage) = if let Some(subscription) = subscription {
            let fallback = subscription
                .url
                .host_str()
                .unwrap_or("Subscription")
                .to_owned();
            let download = fetch(subscription.url, &options.subscription).await?;
            let usage = download.usage;
            (
                parse_subscription(
                    download.body,
                    options.resource_directory.clone(),
                    options.rules_name.clone(),
                    false,
                )
                .await?,
                subscription.name.or(download.title).unwrap_or(fallback),
                usage,
            )
        } else {
            let (native_config, input) =
                blocking(move || Ok((parser::native::document(&input)?, input))).await?;
            let opts = options.clone();
            let prepared = if let Some(config) = native_config {
                super::codex_proxy_engine_preflight::require().await?;
                let catalog = parser::native::inspect(
                    config,
                    options.resource_directory.clone(),
                    options.rules_name.clone(),
                )
                .await?;
                manual::Prepared {
                    preview: manual::ImportPreview {
                        native_profile: true,
                        pending_providers: 0,
                        structured: true,
                        rows: vec![],
                        valid: catalog.nodes.len(),
                        invalid: 0,
                        duplicates: 0,
                    },
                    catalog,
                }
            } else {
                blocking(move || {
                    let store = read(&path()?)?;
                    manual::prepare(&input, &opts, &fingerprints(&store))
                })
                .await?
            };
            if prepared.preview.invalid > 0 && !options.skip_invalid {
                return Err("IMPORT_INVALID".into());
            }
            let mut catalog = prepared.catalog;
            if options.skip_invalid {
                catalog.nodes.retain(|n| n.error.is_none());
                parser::validate(&mut catalog)?;
            }
            if catalog.nodes.is_empty() {
                return Err("IMPORT_EMPTY".into());
            }
            parser::native::links::resolve(&mut catalog).await?;
            let fallback =
                valid_name(&options.fallback_name).unwrap_or_else(|_| "Proxy list".into());
            let title = if catalog.nodes.len() == 1 {
                catalog.nodes[0].name.clone()
            } else {
                fallback
            };
            (catalog, title, None)
        };
        let name = explicit_name.unwrap_or_else(|| {
            safe_generated_name(&suggested_name).unwrap_or_else(|| "Proxy".into())
        });
        let state = op.state.clone();
        blocking(move || {
            mutate(&path()?, |store| {
                if store.sources.len() >= MAX_SOURCES {
                    return Err("CATALOG_LIMIT".into());
                }
                if let Some(url) = url.as_deref() {
                    if store
                        .sources
                        .iter()
                        .filter_map(|s| s.url.as_deref())
                        .any(|existing| {
                            existing == url
                                || subscription_url::parse(existing)
                                    .is_ok_and(|s| s.url.as_str() == url)
                        })
                    {
                        return Err("CATALOG_EXISTS".into());
                    }
                }
                if kind == "manual"
                    && options.skip_duplicates
                    && catalog.groups.is_empty()
                    && catalog.native.is_none()
                    && !catalog.nodes.iter().any(|n| parser::dialer(n).is_some())
                {
                    let existing = fingerprints(store);
                    catalog
                        .nodes
                        .retain(|n| manual::fingerprint(n).is_some_and(|f| !existing.contains(&f)));
                    if catalog.nodes.is_empty() {
                        return Err("IMPORT_EMPTY".into());
                    }
                }
                commit(&state)?;
                store.sources.push(Source {
                    id: uuid::Uuid::new_v4().to_string(),
                    name,
                    auto_update: kind == "subscription" && url.is_some(),
                    subscription: if url.is_some() {
                        options.subscription
                    } else {
                        Default::default()
                    },
                    kind,
                    url,
                    error: catalog
                        .native
                        .as_ref()
                        .filter(|profile| !profile.unavailable_providers.is_empty())
                        .map(|_| "CATALOG_PROVIDER_PARTIAL".to_owned()),
                    catalog,
                    network: Default::default(),
                    updated_at: chrono::Utc::now().timestamp_millis(),
                    last_attempt_at: None,
                    revision: uuid::Uuid::new_v4().to_string(),
                    default: None,
                    default_invalidated: false,
                    strategy_members: None,
                    usage,
                    parser_version: PARSER_VERSION,
                    local_file_path: None,
                });
                Ok(view(store))
            })
        })
        .await
    })
    .await
}

fn default_true() -> bool {
    true
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileImportPreview {
    pub native_profile: bool,
    pub pending_providers: usize,
    pub structured: bool,
    pub rows: Vec<manual::PreviewRow>,
    pub valid: usize,
    pub invalid: usize,
    pub duplicates: usize,
    pub suggested_name: Option<String>,
    pub warnings: Vec<String>,
    pub skipped_count: usize,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportFileRequest {
    #[serde(default)]
    pub name: Option<String>,
    pub path: String,
    #[serde(default = "default_true")]
    pub persist_path: bool,
    #[serde(default)]
    pub resource_directory: Option<String>,
    #[serde(default = "default_true")]
    pub skip_invalid: bool,
    #[serde(default)]
    pub update_id: Option<String>,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub rules_name: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportFileResult {
    pub sources: Vec<SourceView>,
    pub warnings: Vec<String>,
    pub skipped_count: usize,
}

fn normalize_display_path_str(raw: &str) -> String {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        stripped.to_owned()
    } else {
        raw.to_owned()
    }
}

fn normalize_display_path(path: &Path) -> String {
    normalize_display_path_str(&path.to_string_lossy())
}

fn read_local_file_text(raw_path: &str) -> Result<(PathBuf, String), String> {
    use std::io::Read as _;
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.contains('\0') {
        return Err("CATALOG_FILE_READ".into());
    }
    let file_path = PathBuf::from(trimmed);
    let metadata = match fs::metadata(&file_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err("CATALOG_FILE_NOT_FOUND".into());
        }
        Err(_) => return Err("CATALOG_FILE_READ".into()),
    };
    if !metadata.is_file() {
        return Err("CATALOG_FILE_READ".into());
    }
    if metadata.len() > MAX_BODY as u64 {
        return Err("CATALOG_FILE_TOO_LARGE".into());
    }
    let file = fs::File::open(&file_path).map_err(|_| "CATALOG_FILE_READ")?;
    let mut raw = Vec::new();
    file.take((MAX_BODY + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|_| "CATALOG_FILE_READ")?;
    if raw.len() > MAX_BODY {
        return Err("CATALOG_FILE_TOO_LARGE".into());
    }
    let decompressed = super::codex_proxy_yaml_preprocess::decompress_if_needed(&raw)
        .map_err(|_| "CATALOG_FORMAT".to_string())?;
    if decompressed.len() > MAX_BODY {
        return Err("CATALOG_FILE_TOO_LARGE".into());
    }
    let text = String::from_utf8(decompressed).map_err(|_| "CATALOG_FORMAT".to_string())?;
    let canonical = file_path.canonicalize().unwrap_or(file_path);
    Ok((canonical, text))
}

fn suggested_name_from_path(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_string_lossy();
    let stripped = strip_profile_extension(&stem);
    safe_generated_name(stripped)
}

/// Preview a local proxy configuration or share-link file without requiring Mihomo preflight.
pub async fn preview_local_file(file_path: String) -> Result<FileImportPreview, String> {
    blocking(move || preview_local_file_at(&path()?, &file_path)).await
}

fn preview_local_file_at(store_path: &Path, file_path: &str) -> Result<FileImportPreview, String> {
    let (canonical, text) = read_local_file_text(file_path)?;
    let suggested_name = suggested_name_from_path(&canonical);
    let mut warnings = Vec::new();

    if let Some(doc) = parser::native::document(&text)? {
        let pending_providers = doc
            .get("proxy-providers")
            .and_then(Value::as_object)
            .map(|m| m.len())
            .unwrap_or(0);
        let inline_proxies = doc
            .get("proxies")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(0);
        let has_file_provider = ["proxy-providers", "rule-providers"].iter().any(|section| {
            doc.get(*section)
                .and_then(Value::as_object)
                .is_some_and(|map| {
                    map.values().any(|entry| {
                        entry["type"] == "file"
                            && entry["payload"]
                                .as_array()
                                .is_none_or(|items| items.is_empty())
                    })
                })
        });
        if has_file_provider {
            warnings.push("PROXY_PROFILE_DIRECTORY".into());
        }
        return Ok(FileImportPreview {
            native_profile: true,
            pending_providers,
            structured: true,
            rows: vec![],
            valid: inline_proxies,
            invalid: 0,
            duplicates: 0,
            suggested_name,
            warnings,
            skipped_count: 0,
        });
    }

    let mut opts = manual::ImportOptions::default();
    opts.skip_invalid = true;
    let existing = fingerprints(&read(store_path)?);
    let mut prepared = manual::prepare(&text, &opts, &existing)?;
    prepared.preview.native_profile = prepared
        .catalog
        .nodes
        .iter()
        .any(parser::native::links::pending);
    let skipped_count = prepared.preview.invalid;
    if skipped_count > 0 {
        warnings.push("IMPORT_SKIPPED_INVALID".into());
    }
    Ok(FileImportPreview {
        native_profile: prepared.preview.native_profile,
        pending_providers: prepared.preview.pending_providers,
        structured: prepared.preview.structured,
        rows: prepared.preview.rows,
        valid: prepared.preview.valid,
        invalid: prepared.preview.invalid,
        duplicates: prepared.preview.duplicates,
        suggested_name,
        warnings,
        skipped_count,
    })
}

/// Import a local `.yaml`/`.yml`/`.txt`/`.conf` proxy file (native Clash profile or plain share links).
/// Mihomo preflight is enforced ONLY when the file is a native Clash profile.
pub async fn import_local_file(request: ImportFileRequest) -> Result<ImportFileResult, String> {
    import_local_file_at(path()?, request).await
}

async fn import_local_file_at(
    store_path: PathBuf,
    request: ImportFileRequest,
) -> Result<ImportFileResult, String> {
    let explicit_name = match request.name.as_deref().map(str::trim) {
        Some(n) if !n.is_empty() => Some(valid_name(n)?),
        _ => None,
    };
    let update_id = request
        .update_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let req_id = request
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let op = Operation::begin(req_id)?;
    let _source_guard = update_id
        .as_ref()
        .map(|id| SourceGuard::new(id.clone()))
        .transpose()?;

    cancellable(&op, async {
        let raw_path = request.path.clone();
        let (canonical_path, text) = blocking(move || read_local_file_text(&raw_path)).await?;
        let file_suggested_name = suggested_name_from_path(&canonical_path);
        let persisted_path = request
            .persist_path
            .then(|| normalize_display_path(&canonical_path));
        let resource_directory = request.resource_directory.clone().unwrap_or_default();
        let rules_name = request
            .rules_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("PROFILE")
            .to_owned();

        let candidate = text.clone();
        let native_config = blocking(move || parser::native::document(&candidate)).await?;
        let mut warnings = Vec::new();
        let skipped_count: usize;

        let catalog = if let Some(config) = native_config {
            super::codex_proxy_engine_preflight::require().await?;
            skipped_count = 0;
            parser::native::inspect(config, resource_directory, rules_name).await?
        } else {
            let store_for_read = store_path.clone();
            let skip_invalid = request.skip_invalid;
            let skip_duplicates = update_id.is_none();
            let (mut catalog, preview_invalid) = blocking(move || {
                let mut opts = manual::ImportOptions::default();
                opts.skip_invalid = skip_invalid;
                opts.skip_duplicates = skip_duplicates;
                let existing = if skip_duplicates {
                    fingerprints(&read(&store_for_read)?)
                } else {
                    HashSet::new()
                };
                let prepared = manual::prepare(&text, &opts, &existing)?;
                Ok((prepared.catalog, prepared.preview.invalid))
            })
            .await?;

            if preview_invalid > 0 && !request.skip_invalid {
                return Err("IMPORT_INVALID".into());
            }
            skipped_count = preview_invalid;
            if skipped_count > 0 {
                warnings.push("IMPORT_SKIPPED_INVALID".into());
            }
            if request.skip_invalid {
                catalog.nodes.retain(|n| n.error.is_none());
                parser::validate(&mut catalog)?;
            }
            if catalog.nodes.is_empty() {
                return Err("IMPORT_EMPTY".into());
            }
            if catalog.nodes.iter().any(parser::native::links::pending) {
                super::codex_proxy_engine_preflight::require().await?;
            }
            parser::native::links::resolve(&mut catalog).await?;
            catalog
        };

        let suggested_title = file_suggested_name.unwrap_or_else(|| {
            if catalog.nodes.len() == 1 {
                catalog.nodes[0].name.clone()
            } else {
                "Proxy list".into()
            }
        });
        let name = explicit_name.unwrap_or_else(|| {
            safe_generated_name(&suggested_title).unwrap_or_else(|| "Proxy".into())
        });

        let state = op.state.clone();
        let update_id_for_invalidation = update_id.clone();
        let catalog_view = blocking(move || {
            mutate(&store_path, |store| {
                let now = chrono::Utc::now().timestamp_millis();
                if let Some(target_id) = update_id {
                    let s = store
                        .sources
                        .iter_mut()
                        .find(|s| s.id == target_id)
                        .ok_or("CATALOG_NOT_FOUND")?;
                    commit(&state)?;
                    let mut catalog = catalog;
                    parser::revalidate_retained_nodes(&mut catalog);
                    revalidate_groups(&mut catalog)?;
                    s.catalog = catalog;
                    s.local_file_path = persisted_path;
                    s.parser_version = PARSER_VERSION;
                    drop_invalid_default(s);
                    s.updated_at = now;
                    s.last_attempt_at = Some(now);
                    s.error = s
                        .catalog
                        .native
                        .as_ref()
                        .filter(|profile| !profile.unavailable_providers.is_empty())
                        .map(|_| "CATALOG_PROVIDER_PARTIAL".to_owned());
                    s.revision = uuid::Uuid::new_v4().to_string();
                    Ok(view(store))
                } else {
                    if store.sources.len() >= MAX_SOURCES {
                        return Err("CATALOG_LIMIT".into());
                    }
                    commit(&state)?;
                    store.sources.push(Source {
                        id: uuid::Uuid::new_v4().to_string(),
                        name,
                        auto_update: false,
                        subscription: Default::default(),
                        kind: "manual".into(),
                        url: None,
                        error: catalog
                            .native
                            .as_ref()
                            .filter(|profile| !profile.unavailable_providers.is_empty())
                            .map(|_| "CATALOG_PROVIDER_PARTIAL".to_owned()),
                        catalog,
                        network: Default::default(),
                        updated_at: now,
                        last_attempt_at: None,
                        revision: uuid::Uuid::new_v4().to_string(),
                        default: None,
                        default_invalidated: false,
                        strategy_members: None,
                        usage: None,
                        parser_version: PARSER_VERSION,
                        local_file_path: persisted_path,
                    });
                    Ok(view(store))
                }
            })
        })
        .await?;

        if let Some(updated_id) = update_id_for_invalidation {
            super::codex_proxy_latency_pool::invalidate_source(&updated_id);
        }

        Ok(ImportFileResult {
            sources: catalog_view.sources,
            warnings,
            skipped_count,
        })
    })
    .await
}
/// 把勾选项解析成待复制的节点定义：只接受原来源里受支持的真实节点。
fn strategy_member_node(source: &Source, item_id: &str) -> Result<strategy::StrategyNode, String> {
    let node = source
        .catalog
        .nodes
        .iter()
        .find(|node| node.id == item_id)
        .ok_or("CATALOG_CHANGED")?;
    // 不可执行的节点不进入策略，保留实际协议及参数校验。
    if node.error.is_some() {
        return Err("CATALOG_INVALID".into());
    }
    strategy::copy_node(node, &source.catalog, source.kind != strategy::KIND)
}
/// 解析一个成员待复制的节点，返回（记录里的来源名，副本定义）。
/// 原来源仍在时按稳定节点 ID 解析；只有编辑已有策略且原来源已被删除时，才退回该策略上次
/// 保存的副本，避免再次编辑保存时静默丢掉仍然可用的成员。新建策略、其他策略的副本，以及
/// 原来源仍在但节点被移除或不可用的情况都不参与回退，保持原有失败语义。
fn strategy_member_copy(
    sources: &[Source],
    strategy_id: Option<&str>,
    member: &StrategyMember,
) -> Result<(String, strategy::StrategyNode), String> {
    if let Some(source) = sources.iter().find(|source| source.id == member.source_id) {
        // 原来源名每次都从当前来源读取：来源改名后再次保存即刷新记录。
        return Ok((
            source.name.clone(),
            strategy_member_node(source, &member.item_id)?,
        ));
    }
    let strategy = strategy_id
        .and_then(|id| {
            sources
                .iter()
                .find(|source| source.id == id && source.kind == strategy::KIND)
        })
        .ok_or_else(|| "CATALOG_NOT_FOUND".to_string())?;
    let record = strategy
        .strategy_members
        .as_deref()
        .and_then(|records| {
            records.iter().find(|record| {
                record.source_id == member.source_id && record.item_id == member.item_id
            })
        })
        .ok_or_else(|| "CATALOG_NOT_FOUND".to_string())?;
    // 副本按记录里的名称取自策略自己的 catalog；取不到或不再可用时沿用原有错误码。
    let copy = strategy
        .catalog
        .nodes
        .iter()
        .find(|node| node.name == record.name)
        .ok_or("CATALOG_CHANGED")?;
    // 来源已删除，没有更权威的来源名可读，只能沿用上次保存时记下的来源名。
    Ok((
        record.source_name.clone(),
        strategy_member_node(strategy, &copy.id)?,
    ))
}
/// 保存自建多节点策略：把勾选节点的 outbound 复制进策略来源，并按勾选顺序生成一个分组。
/// 策略来源没有 URL、不参与订阅自动刷新，只复用现有来源列表、默认项、绑定与删除链路。
pub async fn save_strategy(
    id: Option<String>,
    name: String,
    kind: String,
    members: Vec<StrategyMember>,
    options: StrategyOptions,
) -> Result<CatalogView, String> {
    let id = id.filter(|id| !id.trim().is_empty());
    let id_for_invalidation = id.clone();
    let name = valid_name(&name)?;
    strategy::validate(&kind, &members, &options)?;
    blocking(move || {
        mutate(&path()?, |store| {
            let resolved = members
                .iter()
                .map(|member| strategy_member_copy(&store.sources, id.as_deref(), member))
                .collect::<Result<Vec<_>, String>>()?;
            // 内核按副本名区分成员：同名只保留首次勾选的，身份记录必须与 strategy::build
            // 的去重规则完全一致，否则编辑策略时会恢复到并未进入 catalog 的那个来源节点。
            let mut seen = HashSet::with_capacity(resolved.len());
            let mut records = Vec::with_capacity(resolved.len());
            let mut copies = Vec::with_capacity(resolved.len());
            for (member, (source_name, node)) in members.iter().zip(resolved) {
                if !seen.insert(node.name.clone()) {
                    continue;
                }
                records.push(StrategyMemberRecord {
                    source_id: member.source_id.clone(),
                    item_id: member.item_id.clone(),
                    name: node.name.clone(),
                    source_name,
                });
                copies.push(node);
            }
            let source_id = match &id {
                Some(id) => id.clone(),
                None if store.sources.len() >= MAX_SOURCES => return Err("CATALOG_LIMIT".into()),
                None => uuid::Uuid::new_v4().to_string(),
            };
            let catalog = strategy::build(
                &name,
                &kind,
                &options,
                strategy::group_id(&source_id),
                copies,
            )?;
            let now = chrono::Utc::now().timestamp_millis();
            match id {
                Some(_) => {
                    let source = store
                        .sources
                        .iter_mut()
                        .find(|source| source.id == source_id)
                        .ok_or("CATALOG_NOT_FOUND")?;
                    if source.kind != strategy::KIND {
                        return Err("CATALOG_INVALID".into());
                    }
                    source.name = name;
                    source.catalog = catalog;
                    source.parser_version = PARSER_VERSION;
                    // 编辑保存整体替换身份记录，绝不追加历史成员。
                    source.strategy_members = Some(records);
                    source.error = None;
                    source.updated_at = now;
                    source.revision = uuid::Uuid::new_v4().to_string();
                    // 成员被移除时默认项失效并提示重选，绝不指向别的节点。
                    drop_invalid_default(source);
                }
                None => store.sources.push(Source {
                    id: source_id,
                    name,
                    kind: strategy::KIND.into(),
                    url: None,
                    subscription: Default::default(),
                    catalog,
                    network: Default::default(),
                    updated_at: now,
                    last_attempt_at: None,
                    auto_update: false,
                    error: None,
                    revision: uuid::Uuid::new_v4().to_string(),
                    default: None,
                    default_invalidated: false,
                    strategy_members: Some(records),
                    usage: None,
                    parser_version: PARSER_VERSION,
                    local_file_path: None,
                }),
            }
            Ok(view(store))
        })
    })
    .await
    .map(|view| {
        if let Some(updated_id) = &id_for_invalidation {
            super::codex_proxy_latency_pool::invalidate_source(updated_id);
        }
        view
    })
}
/// 策略删除只允许作用于策略来源，避免误删订阅或手写来源。
pub async fn ensure_strategy(source_id: &str) -> Result<(), String> {
    let stored = source(source_id).await?;
    if stored.kind != strategy::KIND {
        return Err("CATALOG_INVALID".into());
    }
    Ok(())
}
pub async fn refresh(request_id: String, source_id: String) -> Result<CatalogView, String> {
    refresh_with_directory(request_id, source_id, None).await
}
pub async fn refresh_with_directory(
    request_id: String,
    source_id: String,
    directory: Option<String>,
) -> Result<CatalogView, String> {
    refresh_with_directory_at(path()?, request_id, source_id, directory).await
}

async fn refresh_with_directory_at(
    store_path: PathBuf,
    request_id: String,
    source_id: String,
    directory: Option<String>,
) -> Result<CatalogView, String> {
    let _guard = SourceGuard::new(source_id.clone())?;
    let op = Operation::begin(request_id)?;
    let store_for_read = store_path.clone();
    let id_for_read = source_id.clone();
    let original = cancellable(&op, async move {
        blocking(move || {
            read(&store_for_read)?
                .sources
                .into_iter()
                .find(|s| s.id == id_for_read)
                .ok_or_else(|| "CATALOG_NOT_FOUND".into())
        })
        .await
    })
    .await?;
    let result = cancellable(&op, async {
        let (previous_directory, rules_name) = original
            .catalog
            .native
            .as_ref()
            .map(|p| (p.resource_directory.clone(), p.rules_name.clone()))
            .unwrap_or_default();
        let directory = directory.unwrap_or(previous_directory);
        let (catalog, usage) = if let Some(url) = &original.url {
            let download = fetch(subscription_url::parse(url)?.url, &original.subscription).await?;
            let catalog = parse_subscription(download.body, directory, rules_name, true).await?;
            (catalog, download.usage)
        } else if let Some(local_path) = &original.local_file_path {
            let path_owned = local_path.clone();
            let (_, text) = blocking(move || read_local_file_text(&path_owned)).await?;
            let (native_config, text) =
                blocking(move || Ok((parser::native::document(&text)?, text))).await?;
            let catalog = if let Some(config) = native_config {
                super::codex_proxy_engine_preflight::require().await?;
                parser::native::inspect_mode(config, directory, rules_name, true).await?
            } else {
                let mut catalog = blocking(move || {
                    let mut opts = manual::ImportOptions::default();
                    opts.skip_invalid = true;
                    opts.skip_duplicates = false;
                    let prepared = manual::prepare(&text, &opts, &HashSet::new())?;
                    let mut catalog = prepared.catalog;
                    catalog.nodes.retain(|n| n.error.is_none());
                    parser::validate(&mut catalog)?;
                    if catalog.nodes.is_empty() {
                        return Err("IMPORT_EMPTY".into());
                    }
                    Ok(catalog)
                })
                .await?;
                if catalog.nodes.iter().any(parser::native::links::pending) {
                    super::codex_proxy_engine_preflight::require().await?;
                }
                parser::native::links::resolve(&mut catalog).await?;
                catalog
            };
            (catalog, None)
        } else {
            // A local profile is already decoded. Refresh only its resources.
            let profile = original.catalog.native.as_ref().ok_or("CATALOG_INVALID")?;
            super::codex_proxy_engine_preflight::require().await?;
            let catalog =
                parser::native::inspect_mode(profile.config.clone(), directory, rules_name, true)
                    .await?;
            (catalog, None)
        };
        let state = op.state.clone();
        let id = source_id.clone();
        let revision = original.revision.clone();
        let store_for_mutate = store_path.clone();
        let catalog_view = blocking(move || {
            mutate(&store_for_mutate, |store| {
                let s = store
                    .sources
                    .iter_mut()
                    .find(|s| s.id == id)
                    .ok_or("CATALOG_NOT_FOUND")?;
                if s.revision != revision {
                    return Err("CATALOG_CHANGED".into());
                }
                commit(&state)?;
                let mut catalog = catalog;
                parser::revalidate_retained_nodes(&mut catalog);
                revalidate_groups(&mut catalog)?;
                s.catalog = catalog;
                s.parser_version = PARSER_VERSION;
                // 节点消失时不静默换节点：清除默认项，由资源和账号页提示用户重新设置。
                drop_invalid_default(s);
                s.updated_at = chrono::Utc::now().timestamp_millis();
                s.last_attempt_at = Some(s.updated_at);
                s.error = s
                    .catalog
                    .native
                    .as_ref()
                    .filter(|profile| !profile.unavailable_providers.is_empty())
                    .map(|_| "CATALOG_PROVIDER_PARTIAL".to_owned());
                if usage.is_some() {
                    s.usage = usage;
                }
                s.revision = uuid::Uuid::new_v4().to_string();
                Ok(view(store))
            })
        })
        .await?;
        super::codex_proxy_latency_pool::invalidate_source(&source_id);
        Ok(catalog_view)
    })
    .await;
    if let Err(error) = &result {
        // Retain the usable source. Error recording never replaces a newer refresh/removal.
        if error != "CATALOG_CANCELLED" && op.state.load(Ordering::Acquire) != 2 {
            let revision = original.revision;
            let error = error.clone();
            let _ = blocking(move || {
                mutate(&store_path, |store| {
                    if let Some(s) = store
                        .sources
                        .iter_mut()
                        .find(|s| s.id == source_id && s.revision == revision)
                    {
                        s.error = Some(error);
                        s.last_attempt_at = Some(chrono::Utc::now().timestamp_millis());
                    }
                    Ok(())
                })
            })
            .await;
        }
    }
    result
}
pub async fn remove(source_id: String) -> Result<CatalogView, String> {
    let operation = Operation::begin(uuid::Uuid::new_v4().to_string())?;
    let state = operation.state.clone();
    let id_for_invalidation = source_id.clone();
    let catalog_view = blocking(move || {
        mutate(&path()?, |store| {
            commit(&state)?;
            let before = store.sources.len();
            store.sources.retain(|s| s.id != source_id);
            if before == store.sources.len() {
                return Err("CATALOG_NOT_FOUND".into());
            }
            Ok(view(store))
        })
    })
    .await?;
    super::codex_proxy_latency_pool::invalidate_source(&id_for_invalidation);
    Ok(catalog_view)
}
/// 删除来源前的影响预览，按最新落盘状态汇总账号、策略与统一代理；只读、不修改任何配置。
pub async fn dependencies(source_id: String) -> Result<SourceDependenciesView, String> {
    // Serialize against operations that use SourceGuard; revision checks below also
    // cover catalog mutations which predate the guard discipline.
    let _guard = SourceGuard::new(source_id.clone())?;
    let stored = source(&source_id).await?;
    let target = source_id.clone();
    let (strategies, accounts) = blocking(move || {
        let strategies = strategy_dependency_names(&read(&path()?)?.sources, &target);
        let accounts = dependency_accounts(
            crate::modules::codex_account::list_accounts_for_proxy_removal()?,
            &target,
        );
        Ok((strategies, accounts))
    })
    .await?;
    let unified = crate::modules::codex_unified_proxy::ensure_loaded().await?;
    let mut client_targets = super::codex_client_proxy::dependencies(&source_id).await?;
    client_targets.extend(super::antigravity_proxy::dependencies(&source_id).await?.into_iter().map(|target| {
        super::codex_client_proxy::Dependency { target_id: target.target_id, name: target.name }
    }));
    client_targets.extend(super::platform_account_proxy::dependencies(&source_id).await?);
    let final_revision = source(&source_id).await?.revision;
    if final_revision != stored.revision {
        return Err("CATALOG_CHANGED".into());
    }
    // 只有已启用且正引用该来源的统一代理才会随删除关闭。
    let unified_proxy = unified.active()
        && unified
            .reference
            .as_ref()
            .is_some_and(|reference| reference.source_id == source_id);
    Ok(SourceDependenciesView {
        client_target_count: client_targets.len(),
        client_targets,
        source_id,
        revision: stored.revision,
        account_count: accounts.len(),
        accounts,
        strategy_count: strategies.len(),
        strategies,
        unified_proxy,
    })
}
pub async fn ensure_exists(source_id: &str) -> Result<(), String> {
    source(source_id).await.map(|_| ())
}
/// 默认项可解析性与选择器一致：节点或分组必须受支持，手选组必须给出合法成员。
/// 自建策略、订阅与手写来源均保留受支持的原生分组策略。
/// 与前端 `defaultProxySelections` 使用同一套规则，避免草稿预填与后端校验分叉。
fn default_error(
    source_kind: &str,
    catalog: &ParsedCatalog,
    item_id: &str,
    selections: &BTreeMap<String, String>,
) -> Option<&'static str> {
    if catalog.native.is_some() {
        return parser::native::binding_target(catalog, item_id, selections)
            .err()
            .map(|_| "CATALOG_INVALID");
    }
    fn node_supported(node: &parser::ParsedNode) -> bool {
        node.error.is_none() && node.outbound.is_some()
    }
    fn group_supported(source_kind: &str, group: &parser::ParsedGroup) -> bool {
        group.error.is_none() && strategy::group_supported(source_kind, &group.kind)
    }
    fn visit(
        source_kind: &str,
        name: &str,
        catalog: &ParsedCatalog,
        selections: &BTreeMap<String, String>,
        path: &mut Vec<String>,
    ) -> Option<&'static str> {
        if binding::is_blocking_builtin(name) {
            return None;
        }
        if path.len() >= 16 || path.iter().any(|entry| entry.as_str() == name) {
            return Some("CATALOG_INVALID");
        }
        if let Some(node) = catalog.nodes.iter().find(|node| node.name == name) {
            if !node_supported(node) {
                return Some("CATALOG_INVALID");
            }
            if let Some(dependency) = parser::dialer(node).filter(|s| *s != "DIRECT") {
                path.push(name.to_owned());
                let result = visit(source_kind, dependency, catalog, selections, path);
                path.pop();
                return result;
            }
            return None;
        }
        let Some(group) = catalog.groups.iter().find(|group| group.name == name) else {
            return Some("CATALOG_INVALID");
        };
        if !group_supported(source_kind, group) || group.members.is_empty() {
            return Some("CATALOG_INVALID");
        }
        // 手选组必须明确成员；自动分组保留策略，仅校验成员可解析。
        let members: Vec<&str> = match group.kind.as_str() {
            "select" => match selections.get(&group.id) {
                Some(member) if group.members.iter().any(|entry| entry == member) => {
                    vec![member.as_str()]
                }
                _ => return Some("CATALOG_INVALID"),
            },
            _ => group.members.iter().map(String::as_str).collect(),
        };
        path.push(name.to_owned());
        let problem = members
            .into_iter()
            .find_map(|member| visit(source_kind, member, catalog, selections, path));
        path.pop();
        problem
    }
    let Some(name) = catalog
        .nodes
        .iter()
        .find(|node| node.id == item_id)
        .map(|node| node.name.clone())
        .or_else(|| {
            catalog
                .groups
                .iter()
                .find(|group| group.id == item_id)
                .map(|group| group.name.clone())
        })
    else {
        // 该来源已没有这个资源：属于陈旧视图，提示重新选择而不是写入。
        return Some("CATALOG_CHANGED");
    };
    if binding::is_builtin_name(&name) {
        return Some("CATALOG_INVALID");
    }
    let mut path = Vec::new();
    visit(source_kind, &name, catalog, selections, &mut path)
}
/// 手选组上下文必须存在且确实包含该默认项，否则预填出来的浏览位置不可解释。
fn group_context_error(
    catalog: &ParsedCatalog,
    item_id: &str,
    group_id: Option<&str>,
) -> Option<&'static str> {
    let id = group_id.filter(|id| !id.is_empty())?;
    let Some(group) = catalog.groups.iter().find(|group| group.id == id) else {
        return Some("CATALOG_INVALID");
    };
    if id == item_id {
        return None;
    }
    let member = catalog
        .nodes
        .iter()
        .find(|node| node.id == item_id)
        .map(|node| node.name.as_str())
        .or_else(|| {
            catalog
                .groups
                .iter()
                .find(|child| child.id == item_id)
                .map(|child| child.name.as_str())
        });
    match member {
        Some(name) if group.members.iter().any(|member| member == name) => None,
        _ => Some("CATALOG_INVALID"),
    }
}
/// 订阅刷新或权限变化后默认项不再可解析时清除并标记，绝不替换成别的节点。
fn drop_invalid_default(source: &mut Source) -> bool {
    let invalid = source.default.as_ref().is_some_and(|default| {
        default_error(
            &source.kind,
            &source.catalog,
            &default.item_id,
            &default.selections,
        )
        .is_some()
    });
    if invalid {
        source.default = None;
        source.default_invalidated = true;
    }
    invalid
}
/// 保存来源默认项。写入前按当前落盘目录校验，非法输入只返回固定错误码。
pub async fn set_default(
    source_id: String,
    item_id: String,
    selections: BTreeMap<String, String>,
    group_id: Option<String>,
) -> Result<CatalogView, String> {
    let group_id = group_id.filter(|id| !id.is_empty());
    let operation = Operation::begin(uuid::Uuid::new_v4().to_string())?;
    let state = operation.state.clone();
    blocking(move || {
        mutate(&path()?, |store| {
            let source = store
                .sources
                .iter_mut()
                .find(|s| s.id == source_id)
                .ok_or("CATALOG_NOT_FOUND")?;
            if let Some(problem) =
                default_error(&source.kind, &source.catalog, &item_id, &selections)
            {
                return Err(problem.into());
            }
            let context = group_context_error(&source.catalog, &item_id, group_id.as_deref());
            if let Some(problem) = context {
                return Err(problem.into());
            }
            commit(&state)?;
            source.default = Some(SourceDefault {
                item_id,
                group_id,
                selections,
            });
            source.default_invalidated = false;
            source.revision = uuid::Uuid::new_v4().to_string();
            Ok(view(store))
        })
    })
    .await
}
/// 清除来源默认项；同时用于确认“默认项已失效”提示，使来源回到无默认项状态。
pub async fn clear_default(source_id: String) -> Result<CatalogView, String> {
    let operation = Operation::begin(uuid::Uuid::new_v4().to_string())?;
    let state = operation.state.clone();
    blocking(move || {
        mutate(&path()?, |store| {
            let source = store
                .sources
                .iter_mut()
                .find(|s| s.id == source_id)
                .ok_or("CATALOG_NOT_FOUND")?;
            commit(&state)?;
            source.default = None;
            source.default_invalidated = false;
            source.revision = uuid::Uuid::new_v4().to_string();
            Ok(view(store))
        })
    })
    .await
}
pub async fn set_auto_update(source_id: String, enabled: bool) -> Result<CatalogView, String> {
    let operation = Operation::begin(uuid::Uuid::new_v4().to_string())?;
    let state = operation.state.clone();
    blocking(move || {
        mutate(&path()?, |store| {
            let s = store
                .sources
                .iter_mut()
                .find(|s| s.id == source_id)
                .ok_or("CATALOG_NOT_FOUND")?;
            if !has_subscription_url(s) {
                return Err("CATALOG_INVALID".into());
            }
            commit(&state)?;
            s.auto_update = enabled;
            s.revision = uuid::Uuid::new_v4().to_string();
            Ok(view(store))
        })
    })
    .await
}
fn revalidate_groups(catalog: &mut ParsedCatalog) -> Result<(), String> {
    parser::validate(catalog)
}
pub async fn set_network(
    source_id: String,
    revision: String,
    mut network: super::codex_proxy_network::NetworkOptions,
) -> Result<CatalogView, String> {
    network.validate()?;
    network.interface.clear();
    let id_for_invalidation = source_id.clone();
    let (catalog_view, changed) = blocking(move || {
        mutate(&path()?, |store| {
            let s = store
                .sources
                .iter_mut()
                .find(|s| s.id == source_id)
                .ok_or("CATALOG_NOT_FOUND")?;
            if s.revision != revision {
                return Err("CATALOG_CHANGED".into());
            }
            let changed = s.network != network;
            if changed {
                s.network = network;
                s.revision = uuid::Uuid::new_v4().to_string();
            }
            Ok((view(store), changed))
        })
    })
    .await?;
    if changed {
        super::codex_proxy_latency_pool::invalidate_source(&id_for_invalidation);
    }
    Ok(catalog_view)
}
pub async fn set_insecure(
    source_id: String,
    node_id: String,
    revision: String,
    _enabled: bool,
) -> Result<CatalogView, String> {
    let id_for_invalidation = source_id.clone();
    let catalog_view = blocking(move || {
        mutate(&path()?, |store| {
            let s = store
                .sources
                .iter_mut()
                .find(|s| s.id == source_id)
                .ok_or("CATALOG_NOT_FOUND")?;
            if s.revision != revision {
                return Err("CATALOG_CHANGED".into());
            }
            let n = s
                .catalog
                .nodes
                .iter_mut()
                .find(|n| n.id == node_id)
                .ok_or("CATALOG_NOT_FOUND")?;
            if !n.outbound.as_ref().is_some_and(|o| binding::is_insecure(o))
                || n.error.as_ref().is_some_and(|e| e != "PROXY_TLS_INSECURE")
            {
                return Err("CATALOG_INVALID".into());
            }
            n.error = None;
            revalidate_groups(&mut s.catalog)?;
            drop_invalid_default(s);
            s.revision = uuid::Uuid::new_v4().to_string();
            Ok(view(store))
        })
    })
    .await?;
    super::codex_proxy_latency_pool::invalidate_source(&id_for_invalidation);
    Ok(catalog_view)
}

/// Compatibility endpoint for older clients. Node-declared TLS exceptions are
/// always accepted, while revision and subtree validation remain unchanged.
pub async fn set_group_insecure(
    source_id: String,
    group_id: String,
    revision: String,
    _enabled: bool,
) -> Result<CatalogView, String> {
    let guard = SourceGuard::new(source_id.clone())?;
    let id_for_invalidation = source_id.clone();
    let catalog_view = blocking(move || {
        let _guard = guard;
        mutate(&path()?, |store| {
            let source = store
                .sources
                .iter_mut()
                .find(|source| source.id == source_id)
                .ok_or("CATALOG_NOT_FOUND")?;
            if source.revision != revision {
                return Err("CATALOG_CHANGED".into());
            }
            let nodes = parser::reachable_nodes(&source.catalog, &group_id)?;
            let mut ids = HashSet::new();
            for node in nodes {
                if !node.outbound.as_ref().is_some_and(binding::is_insecure) {
                    continue;
                }
                if node
                    .error
                    .as_deref()
                    .is_some_and(|error| error != "PROXY_TLS_INSECURE")
                {
                    return Err("CATALOG_INVALID".into());
                }
                ids.insert(node.id.clone());
            }
            if ids.is_empty() {
                return Err("CATALOG_INVALID".into());
            }
            for node in &mut source.catalog.nodes {
                if ids.contains(&node.id) {
                    node.error = None;
                }
            }
            revalidate_groups(&mut source.catalog)?;
            drop_invalid_default(source);
            source.revision = uuid::Uuid::new_v4().to_string();
            Ok(view(store))
        })
    })
    .await?;
    super::codex_proxy_latency_pool::invalidate_source(&id_for_invalidation);
    Ok(catalog_view)
}
pub async fn snapshot(
    source_id: String,
    item_id: String,
    selections: BTreeMap<String, String>,
) -> Result<String, String> {
    snapshot_with_group(source_id, item_id, selections, None).await
}

pub async fn snapshot_with_group(
    source_id: String,
    item_id: String,
    selections: BTreeMap<String, String>,
    group_id: Option<String>,
) -> Result<String, String> {
    let s = source(&source_id).await?;
    blocking(move || {
        binding::with_network(
            &binding::encode_with_group(
                &s.id,
                &s.name,
                &item_id,
                &s.catalog,
                &selections,
                group_id.as_deref(),
            )?,
            s.network,
        )
    })
    .await
}
pub async fn probe(
    request_id: String,
    source_id: String,
    item_id: String,
    selections: BTreeMap<String, String>,
) -> Result<super::codex_proxy_probe::ProxyProbeResult, String> {
    let op = Operation::begin(request_id)?;
    cancellable(&op, async {
        let input = snapshot(source_id, item_id, selections).await?;
        super::codex_proxy_probe::probe_resource(input).await
    })
    .await
}
fn has_subscription_url(source: &Source) -> bool {
    source.kind == "subscription"
        && source
            .url
            .as_deref()
            .is_some_and(|url| subscription_url::parse(url).is_ok())
}
/// Independent maintenance: valid subscriptions with `auto_update == true` refresh
/// with the existing retry interval and source single-flight guard.
fn due_sources(sources: &[Source], now: i64) -> Vec<String> {
    sources
        .iter()
        .filter(|s| {
            has_subscription_url(s)
                && s.auto_update
                && ((s.parser_version < PARSER_VERSION
                    && s.last_attempt_at
                        .is_none_or(|attempt| attempt <= s.updated_at))
                    || now - s.last_attempt_at.unwrap_or(s.updated_at).max(s.updated_at)
                        >= REFRESH_INTERVAL_MS)
        })
        .map(|s| s.id.clone())
        .collect()
}
pub async fn auto_refresh_loop() {
    if AUTO_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let due = blocking(|| {
            let now = chrono::Utc::now().timestamp_millis();
            Ok(due_sources(&read(&path()?)?.sources, now))
        })
        .await;
        if let Ok(ids) = due {
            for id in ids {
                let source_id = id.clone();
                if refresh(uuid::Uuid::new_v4().to_string(), id).await.is_ok() {
                    // 统一代理引用同一来源时必须同步快照，否则自动刷新后账号仍走旧节点。
                    super::codex_unified_proxy::resync_source(&source_id, false).await;
                    if super::antigravity_proxy::resync_source(&source_id, false).await.is_err() {
                        super::logger::log_warn("[AntigravityProxy] source identity check failed");
                    }
                    if super::codex_client_proxy::resync_source(&source_id, false)
                        .await
                        .is_err()
                    {
                        super::logger::log_warn("[ClientProxy] source resync failed");
                    }
                }
                tokio::task::yield_now().await;
            }
        }
    }
}

#[cfg(test)]
mod catalog_upgrade_tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use reqwest::header::{HeaderMap, HeaderValue, CONTENT_DISPOSITION};
    use std::io::Write;

    #[test]
    fn subscription_url_accepts_bare_at_in_userinfo() {
        let parsed = subscription_url::parse(
            "https://alice@corp.example:p@ss@sub.example.test/api/sub?flag=1",
        )
        .expect("bare @ in userinfo should parse")
        .url;
        assert_eq!(parsed.host_str(), Some("sub.example.test"));
        assert_eq!(parsed.username(), "alice%40corp.example");
        assert_eq!(parsed.password(), Some("p%40ss"));
        assert_eq!(parsed.path(), "/api/sub");
    }

    #[test]
    fn subscription_title_parses_rfc5987_with_lang_and_fallback() {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename*=UTF-8'zh-CN'%E6%B5%8B%E8%AF%95%E8%AE%A2%E9%98%85.yaml; filename=\"fallback.yaml\""),
        );
        assert_eq!(subscription_title(&headers).as_deref(), Some("测试订阅"));

        // Invalid filename* charset falls back cleanly to filename instead of returning None.
        let mut headers_fallback = HeaderMap::new();
        headers_fallback.insert(
            CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename*=BROKEN'en'bad; filename=\"airport-profile.yml\""),
        );
        assert_eq!(
            subscription_title(&headers_fallback).as_deref(),
            Some("airport-profile")
        );
    }

    #[test]
    fn subscription_usage_parses_decimal_and_scientific_values() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "subscription-userinfo",
            HeaderValue::from_static("upload=1.5e6; download=2048.75; total=107374182400.0; expire=1759999999.0"),
        );
        let usage = subscription_usage(&headers).expect("decimal userinfo should parse");
        assert_eq!(usage.upload, 1_500_000);
        assert_eq!(usage.download, 2048);
        assert_eq!(usage.total, 107_374_182_400);
        assert_eq!(usage.expire_at, Some(1_759_999_999_000));
    }

    #[test]
    fn source_deserializes_without_local_file_path_for_backward_compat() {
        let legacy_json = serde_json::json!({
            "id": "src-legacy",
            "name": "Legacy",
            "kind": "manual",
            "url": null,
            "catalog": { "nodes": [], "groups": [] },
            "updated_at": 1700000000000_i64,
            "last_attempt_at": null,
            "auto_update": false,
            "error": null,
            "revision": "rev-1"
        });
        let parsed: Source = serde_json::from_value(legacy_json).expect("legacy source");
        assert!(parsed.local_file_path.is_none());
    }

    struct TestDataDir {
        root: tempfile::TempDir,
        previous: [Option<std::ffi::OsString>; 2],
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl TestDataDir {
        fn new() -> Self {
            let lock = account::TEST_DATA_DIR_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let root = tempfile::tempdir().expect("tempdir");
            let keys = ["COCKPIT_TOOLS_TEST_DATA_DIR", "COCKPIT_TOOLS_DATA_DIR"];
            let previous = keys.map(std::env::var_os);
            for key in keys {
                std::env::set_var(key, root.path());
            }
            Self {
                root,
                previous,
                _lock: lock,
            }
        }
    }

    impl Drop for TestDataDir {
        fn drop(&mut self) {
            for (key, old) in ["COCKPIT_TOOLS_TEST_DATA_DIR", "COCKPIT_TOOLS_DATA_DIR"]
                .into_iter()
                .zip(&self.previous)
            {
                match old {
                    Some(old) => std::env::set_var(key, old),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[tokio::test]
    async fn local_file_preview_import_gzip_and_reload_from_disk() {
        let fixture = TestDataDir::new();
        let file_path = fixture.root.path().join("my-nodes.txt");

        // Write plain links with one invalid line (no Mihomo binary needed!).
        let initial_content = concat!(
            "socks5://user:pass@127.0.0.1:1080#Node-Alpha\n",
            "not-a-valid-proxy-line-at-all\n",
            "http://127.0.0.1:8080#Node-Beta\n"
        );
        fs::write(&file_path, initial_content).expect("write initial file");

        let preview = preview_local_file(file_path.to_string_lossy().into_owned())
            .await
            .expect("preview file");
        assert!(!preview.native_profile);
        assert_eq!(preview.suggested_name.as_deref(), Some("my-nodes"));
        assert_eq!(preview.valid, 2);
        assert_eq!(preview.invalid, 1);
        assert_eq!(preview.skipped_count, 1);

        // Import with persist_path=true and skip_invalid=true (succeeds without Mihomo).
        let imported = import_local_file(ImportFileRequest {
            name: None,
            path: file_path.to_string_lossy().into_owned(),
            persist_path: true,
            resource_directory: None,
            skip_invalid: true,
            update_id: None,
            request_id: None,
            rules_name: None,
        })
        .await
        .expect("import local file");

        assert_eq!(imported.sources.len(), 1);
        assert_eq!(imported.skipped_count, 1);
        let source = &imported.sources[0];
        assert_eq!(source.name, "my-nodes");
        assert_eq!(source.nodes.len(), 2);
        assert!(source.local_file_path.is_some());
        let source_id = source.id.clone();

        // Update the local file on disk (even gzipped!) and verify Refresh reloads it!
        let updated_content = concat!(
            "socks5://user:pass@127.0.0.1:1080#Node-Alpha\n",
            "http://127.0.0.1:8080#Node-Beta\n",
            "http://127.0.0.1:8081#Node-Gamma\n"
        );
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(updated_content.as_bytes())
            .expect("gzip write");
        let gzipped = encoder.finish().expect("gzip finish");
        fs::write(&file_path, gzipped).expect("write gzipped update");

        let refreshed =
            refresh_with_directory(uuid::Uuid::new_v4().to_string(), source_id, None)
                .await
                .expect("refresh local file from disk");
        assert_eq!(refreshed.sources.len(), 1);
        assert_eq!(refreshed.sources[0].nodes.len(), 3);
        let stored_path = refreshed.sources[0].local_file_path.as_deref().unwrap();
        assert!(
            !stored_path.starts_with(r"\\?\"),
            "persisted local_file_path must strip Windows verbatim prefix: {stored_path}"
        );
    }

    #[test]
    fn normalize_display_path_strips_windows_verbatim_prefixes() {
        assert_eq!(
            normalize_display_path_str(r"\\?\E:\Downloads\config.yaml"),
            r"E:\Downloads\config.yaml"
        );
        assert_eq!(
            normalize_display_path_str(r"\\?\UNC\fileserver\share\config.yaml"),
            r"\\fileserver\share\config.yaml"
        );
        assert_eq!(
            normalize_display_path_str("/home/user/config.yaml"),
            "/home/user/config.yaml"
        );
    }

    #[tokio::test]
    async fn set_auto_update_honors_disabled_state_in_view_and_due_sources() {
        let _fixture = TestDataDir::new();
        let source_id = uuid::Uuid::new_v4().to_string();
        let seed_id = source_id.clone();
        mutate(&path().unwrap(), |store| {
            store.sources.push(Source {
                id: seed_id,
                name: "Sub".into(),
                kind: "subscription".into(),
                url: Some("https://sub.example.test/profile".into()),
                subscription: Default::default(),
                catalog: ParsedCatalog {
                    native: None,
                    nodes: vec![],
                    groups: vec![],
                },
                updated_at: 1,
                last_attempt_at: None,
                auto_update: true,
                error: None,
                revision: "rev-1".into(),
                network: Default::default(),
                default: None,
                default_invalidated: false,
                strategy_members: None,
                usage: None,
                parser_version: PARSER_VERSION,
                local_file_path: None,
            });
            Ok(())
        })
        .expect("seed subscription");

        let now = 1 + REFRESH_INTERVAL_MS + 1000;
        assert_eq!(due_sources(&read(&path().unwrap()).unwrap().sources, now), vec![source_id.clone()]);

        let disabled = set_auto_update(source_id.clone(), false)
            .await
            .expect("disable auto_update");
        assert!(!disabled.sources[0].auto_update);
        assert!(due_sources(&read(&path().unwrap()).unwrap().sources, now).is_empty());

        let reenabled = set_auto_update(source_id.clone(), true)
            .await
            .expect("enable auto_update");
        assert!(reenabled.sources[0].auto_update);
        assert_eq!(due_sources(&read(&path().unwrap()).unwrap().sources, now), vec![source_id]);
    }

    #[test]
    fn strip_profile_extension_handles_chinese_emoji_and_short_names_without_panic() {
        // Exact repro of live panic: "全局配置" is 12 UTF-8 bytes; 12 - 5 = 7 fell inside '配' (6..9).
        assert_eq!(strip_profile_extension("全局配置"), "全局配置");
        assert_eq!(strip_profile_extension("全局配置.yaml"), "全局配置");
        assert_eq!(strip_profile_extension("全局配置.YAML"), "全局配置");
        assert_eq!(strip_profile_extension("全局配置.yml"), "全局配置");
        assert_eq!(strip_profile_extension("全局配置.txt"), "全局配置");
        assert_eq!(strip_profile_extension("全局配置.conf"), "全局配置");
        assert_eq!(strip_profile_extension("🇭🇰节点.yml"), "🇭🇰节点");
        assert_eq!(strip_profile_extension("🇭🇰节点"), "🇭🇰节点");
        assert_eq!(strip_profile_extension("配置"), "配置");
        assert_eq!(strip_profile_extension(".yaml"), ".yaml");
        assert_eq!(strip_profile_extension(""), "");
        assert_eq!(strip_profile_extension("a.yaml"), "a");

        assert_eq!(
            suggested_name_from_path(Path::new(r"E:\Downloads\全局配置.yaml")).as_deref(),
            Some("全局配置")
        );
        assert_eq!(
            suggested_name_from_path(Path::new(r"E:\Downloads\🇭🇰节点.yml")).as_deref(),
            Some("🇭🇰节点")
        );
    }

    #[tokio::test]
    async fn preview_local_file_chinese_global_config_succeeds_without_utf8_panic() {
        let fixture = TestDataDir::new();
        let file_path = fixture.root.path().join("全局配置.yaml");
        let yaml = r#"
proxy-providers:
  Airport_01:
    type: http
    url: https://provider1.invalid/sub
    path: ./providers/p1.yaml
proxy-groups:
  - name: "𝑭𝑰𝑵𝑨𝑳"
    type: select
    use: [Airport_01]
"#;
        fs::write(&file_path, yaml).expect("write chinese yaml");

        let preview = preview_local_file(file_path.to_string_lossy().into_owned())
            .await
            .expect("preview chinese yaml must not panic");
        assert!(preview.native_profile);
        assert_eq!(preview.pending_providers, 1);
        assert_eq!(preview.suggested_name.as_deref(), Some("全局配置"));
    }

    #[test]
    fn latency_target_url_treats_empty_mihomo_selector_test_url_as_default_and_matches_provider_aliases() {
        let catalog = ParsedCatalog {
            native: None,
            nodes: vec![
                parser::ParsedNode {
                    id: "n-1".into(),
                    name: "🇭🇰 HK 01".into(),
                    protocol: "vless".into(),
                    outbound: Some(serde_json::json!({
                        "type": "mihomo-profile-ref",
                        "name": "🇭🇰 HK 01",
                        "provider": null
                    })),
                    error: None,
                },
                parser::ParsedNode {
                    id: "n-2".into(),
                    name: "Shared Node (Provider_02)".into(),
                    protocol: "anytls".into(),
                    outbound: Some(serde_json::json!({
                        "type": "mihomo-profile-ref",
                        "name": "Shared Node",
                        "provider": "Provider_02"
                    })),
                    error: None,
                },
            ],
            groups: vec![parser::ParsedGroup {
                id: "g-select".into(),
                name: "良心云".into(),
                kind: "select".into(),
                members: vec!["🇭🇰 HK 01".into(), "Shared Node".into()],
                // Repro of live Mihomo `/proxies` returning `"testUrl": ""` on Selector groups.
                url: Some(String::new()),
                interval: None,
                tolerance: None,
                error: None,
                native: None,
            }],
        };

        assert_eq!(
            latency_target_url(&catalog, "n-1", Some("g-select")).unwrap(),
            DEFAULT_LATENCY_URL
        );
        assert_eq!(
            latency_target_url(&catalog, "n-2", Some("g-select")).unwrap(),
            DEFAULT_LATENCY_URL
        );
    }
}

#[cfg(test)]
mod latency_url_tests {
    use super::*;

    fn group(url: Option<&str>) -> parser::ParsedGroup {
        parser::ParsedGroup {
            id: "g".into(),
            name: "g".into(),
            kind: "select".into(),
            members: Vec::new(),
            url: url.map(str::to_owned),
            interval: None,
            tolerance: None,
            error: None,
            native: None,
        }
    }

    #[test]
    fn empty_group_url_falls_back_to_default() {
        // Native Mihomo profiles report "testUrl": "" for select groups
        // without a health-check URL; cached catalogs may already hold it.
        assert_eq!(
            latency_url(Some(&group(Some("")))).unwrap(),
            DEFAULT_LATENCY_URL
        );
        assert_eq!(
            latency_url(Some(&group(Some("  ")))).unwrap(),
            DEFAULT_LATENCY_URL
        );
        assert_eq!(
            latency_url(Some(&group(None))).unwrap(),
            DEFAULT_LATENCY_URL
        );
        assert_eq!(latency_url(None).unwrap(), DEFAULT_LATENCY_URL);
    }

    #[test]
    fn custom_group_url_is_kept_and_invalid_still_rejected() {
        assert_eq!(
            latency_url(Some(&group(Some(
                "https://example.com/generate_204"
            ))))
            .unwrap(),
            "https://example.com/generate_204"
        );
        assert_eq!(
            latency_url(Some(&group(Some("not a url")))).unwrap_err(),
            "CATALOG_INVALID"
        );
        assert_eq!(
            public_latency_url(&group(Some(""))).as_deref(),
            Some(DEFAULT_LATENCY_URL)
        );
        assert_eq!(
            public_latency_url(&group(Some("https://example.com/check?token=x"))),
            None
        );
    }
}
