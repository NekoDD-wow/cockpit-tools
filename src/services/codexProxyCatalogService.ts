import { invoke } from '@tauri-apps/api/core';
import type { CodexAccount } from '../types/codex';
import type { CodexProxyProbeResult } from './codexAccountProxyService';
import { presentProxyEnginePrerequisite, proxyEnginePrerequisiteCode, proxyEnginePrerequisiteKey, withProxyEnginePrerequisite } from '../utils/codexProxyEnginePrerequisite';

export type ProxyTunBypassMode = 'auto' | 'physical_nic' | 'follow_system';
export type ProxyNodeLatencyStatus = 'idle' | 'queued' | 'testing' | 'ok' | 'timeout' | 'failed' | 'unsupported';

export interface ProxyPhysicalNicInfo {
  name: string;
  description: string;
  ifIndex: number;
  gateway: string | null;
}

export interface ProxyTunDiagnostics {
  tunDetected: boolean;
  tunAdapters: string[];
  activePhysicalNic: ProxyPhysicalNicInfo | null;
  systemProxy: string | null;
  configuredMode: ProxyTunBypassMode | string;
  effectiveMode: string;
  flclashBypassRules: string[];
}

export interface ProxyLatencyNodeOutcome {
  nodeId: string;
  status: ProxyNodeLatencyStatus | 'cancelled' | string;
  latencyMs?: number | null;
  error?: string | null;
  checkedAt?: number | null;
}

export interface ProxyLatencyProgressEvent {
  batchId: string;
  sourceId: string;
  completed: number;
  total: number;
  done: boolean;
  cancelled: boolean;
  results: ProxyLatencyNodeOutcome[];
}

export interface ProxyBatchLatencyRequest {
  sourceId: string;
  batchId: string;
  nodeIds?: string[];
  groupName?: string;
  testUrl?: string;
  timeoutMs?: number;
  concurrency?: number;
}

export interface ProxyBatchLatencySummary {
  batchId: string;
  sourceId: string;
  total: number;
  completed: number;
  okCount: number;
  timeoutCount: number;
  failedCount: number;
  cancelled: boolean;
  results: ProxyLatencyNodeOutcome[];
}

export interface ProxyFileImportRequest {
  name?: string;
  path: string;
  persistPath?: boolean;
  resourceDirectory?: string;
  skipInvalid?: boolean;
  updateId?: string;
  requestId?: string;
  rulesName?: string;
}

export interface ProxyFileImportResult extends ProxyCatalog {
  warnings?: string[];
  skippedCount?: number;
}

export interface ProxyCatalogNode { id: string; name: string; protocol: string; supported: boolean; error: string | null; insecure?: boolean; udp?: boolean | null; server?: string | null; port?: number | null; dialerProxy?: string | null }
export interface ProxyCatalogIssue { name: string; error: string }
export interface ProxyCatalogGroup { id: string; name: string; kind: string; members: string[]; supported: boolean; error: string | null; issues?: ProxyCatalogIssue[]; insecureNodeIds?: string[]; testUrl?: string | null; nativeSelection?: string | null; hidden?: boolean }
/** A saved default is draft-only prefill: stable ids plus the manual member choices. */
export interface ProxyCatalogDefault { itemId: string; groupId: string | null; selections: ProxyCatalogSelections }
/** Strategy sources only: the original source and node each copied member came from. */
export interface ProxyCatalogStrategyMember { sourceId: string; itemId: string; name: string; sourceName: string }
export interface ProxyCatalogNetwork { doh: boolean; dnsServers?: string[]; ipv6?: boolean; tunBypassMode?: ProxyTunBypassMode | null }
export type ProxyNetworkOptions = ProxyCatalogNetwork;
export interface ProxyCatalogSource {
  nativeProfile?: boolean;
  network?: ProxyCatalogNetwork;
  ipv6Default?: boolean;
  localFilePath?: string | null;
  id: string; name: string; kind: 'subscription' | 'manual' | 'strategy'; updatedAt: number; lastAttemptAt: number | null;
  revision: string; autoUpdate: boolean; error: string | null; nodes: ProxyCatalogNode[]; groups: ProxyCatalogGroup[]; needsRefresh?: boolean;
  default: ProxyCatalogDefault | null; defaultInvalidated: boolean;
  /** Subscription sources only: usage from the `subscription-userinfo` response header, never the raw header. */
  usage?: { upload: number; download: number; total: number; expireAt: number | null; at: number } | null;
  /** Strategy sources only: the saved health-check parameters, so editing never resets them. */
  strategyOptions?: { kind?: string; url?: string | null; interval?: number | null; timeout?: number | null; tolerance?: number | null; lazy?: boolean | null } | null;
  /** Strategy sources only: ordered original identities, so editing never guesses by name. */
  strategyMembers?: ProxyCatalogStrategyMember[] | null;
}
export interface ProxyCatalog { sources: ProxyCatalogSource[] }
export type ProxyCatalogSelections = Record<string, string>;
export interface ProxyCatalogDependencyAccount { id: string; name: string; email: string }
/** Read-only removal preview: identifiers and display names only, never node credentials. */
export interface ProxyCatalogDependencies {
  sourceId: string; revision: string; accounts: ProxyCatalogDependencyAccount[]; accountCount: number; unifiedProxy: boolean;
  strategies: string[]; strategyCount: number;
  clientTargets?: { targetId: string; name: string }[];
  clientTargetCount?: number;
}
function timed<T>(pending: Promise<T>, command: string, args?: Record<string, unknown>, timeoutMs = 60_000): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => {
      const nestedRequestId =
        args?.request && typeof args.request === 'object'
          ? (args.request as { requestId?: unknown }).requestId
          : undefined;
      const cancelId =
        typeof args?.requestId === 'string'
          ? args.requestId
          : typeof nestedRequestId === 'string'
            ? nestedRequestId
            : null;
      if (cancelId && command !== 'codex_proxy_catalog_cancel') {
        void invoke('codex_proxy_catalog_cancel', { requestId: cancelId }).catch(() => {});
      }
      reject(new Error('CATALOG_TIMEOUT'));
    }, timeoutMs);
    pending.then(resolve, reject).finally(() => clearTimeout(timer));
  });
}
function call<T>(command: string, args?: Record<string, unknown>, timeoutMs = 60_000): Promise<T> {
  const request = timed(invoke<T>(command, args), command, args, timeoutMs);
  if (command === 'codex_proxy_catalog_latency') {
    // One temporary probe timing out says nothing about the installed engine.
    return request.catch((error) => {
      if (proxyEnginePrerequisiteCode(error) !== 'PROXY_ENGINE_TIMEOUT') presentProxyEnginePrerequisite(error);
      throw error;
    });
  }
  // Reads, cancellation and removal remain available without an engine.
  const guarded = ['codex_proxy_catalog_import', 'codex_proxy_catalog_import_file', 'codex_proxy_catalog_refresh', 'codex_proxy_catalog_bind', 'codex_proxy_catalog_probe', 'codex_proxy_catalog_batch_latency'];
  return guarded.includes(command) ? withProxyEnginePrerequisite(request) : request;
}
function normalizeFileImportResult(raw: unknown): ProxyFileImportResult {
  if (raw && typeof raw === 'object') {
    const record = raw as Record<string, unknown>;
    if (Array.isArray(record.sources)) {
      return record as unknown as ProxyFileImportResult;
    }
    if (record.catalog && typeof record.catalog === 'object' && Array.isArray((record.catalog as Record<string, unknown>).sources)) {
      return {
        sources: (record.catalog as ProxyCatalog).sources,
        warnings: Array.isArray(record.warnings) ? (record.warnings as string[]) : undefined,
        skippedCount: typeof record.skippedCount === 'number' ? record.skippedCount : undefined,
      };
    }
  }
  return { sources: [] };
}
let listing: Promise<ProxyCatalog> | null = null;
export function getProxyCatalog(): Promise<ProxyCatalog> {
  if (!listing) {
    listing = invoke<ProxyCatalog>('codex_proxy_catalog_list');
    void listing.then(() => { listing = null; }, () => { listing = null; });
  }
  return timed(listing, 'codex_proxy_catalog_list');
}
export function importProxyCatalog(requestId: string, name: string, input: string, kind: 'subscription' | 'manual', options?: ProxyImportOptions): Promise<ProxyCatalog> {
  if (options?.localFilePath) {
    return importProxyCatalogFile({
      name: name || undefined,
      path: options.localFilePath,
      persistPath: options.persistPath ?? true,
      resourceDirectory: options.resourceDirectory || undefined,
      skipInvalid: options.skipInvalid,
      requestId,
      rulesName: options.rulesName || undefined,
    });
  }
  const cleanOptions = options
    ? {
        protocol: options.protocol,
        format: options.format,
        skipInvalid: options.skipInvalid,
        skipDuplicates: options.skipDuplicates,
        fallbackName: options.fallbackName,
        ...(options.resourceDirectory !== undefined ? { resourceDirectory: options.resourceDirectory } : {}),
        ...(options.rulesName !== undefined ? { rulesName: options.rulesName } : {}),
        ...(options.subscription !== undefined ? { subscription: options.subscription } : {}),
      }
    : undefined;
  return call('codex_proxy_catalog_import', { requestId, name, input, kind, options: cleanOptions }, 90_000);
}
export function previewProxyCatalogFile(path: string): Promise<ProxyImportPreview> {
  return timed(invoke<ProxyImportPreview>('codex_proxy_catalog_preview_file', { path }), 'codex_proxy_catalog_preview_file', { path }, 60_000);
}
export async function importProxyCatalogFile(request: ProxyFileImportRequest): Promise<ProxyFileImportResult> {
  const raw = await call<unknown>('codex_proxy_catalog_import_file', { request }, 90_000);
  return normalizeFileImportResult(raw);
}
export function batchLatencyProxyCatalog(request: ProxyBatchLatencyRequest): Promise<ProxyBatchLatencySummary> {
  return withProxyEnginePrerequisite(invoke<ProxyBatchLatencySummary>('codex_proxy_catalog_batch_latency', { request }));
}
export function cancelBatchLatencyProxyCatalog(batchId: string): Promise<boolean> {
  return invoke<boolean>('codex_proxy_catalog_batch_latency_cancel', { batchId });
}
export function getProxyTunDiagnostics(forceRefresh?: boolean): Promise<ProxyTunDiagnostics> {
  return timed(invoke<ProxyTunDiagnostics>('codex_proxy_tun_diagnostics', { forceRefresh: Boolean(forceRefresh) }), 'codex_proxy_tun_diagnostics', undefined, 15_000);
}
export function setProxyTunBypassMode(mode: ProxyTunBypassMode): Promise<ProxyTunDiagnostics> {
  return timed(invoke<ProxyTunDiagnostics>('codex_proxy_tun_bypass_set', { mode }), 'codex_proxy_tun_bypass_set', undefined, 15_000);
}
export function refreshProxyCatalog(requestId: string, sourceId: string, resourceDirectory?: string): Promise<ProxyCatalog> {
  return call('codex_proxy_catalog_refresh', { requestId, sourceId, ...(resourceDirectory === undefined ? {} : { resourceDirectory }) });
}
export function cancelProxyCatalog(requestId: string): Promise<void> { return call('codex_proxy_catalog_cancel', { requestId }); }
export function removeProxyCatalog(sourceId: string): Promise<ProxyCatalog> { return call('codex_proxy_catalog_remove', { sourceId }); }
/** Display ordering only; does not alter proxy-group members or routing. */
export function reorderProxyCatalog(sourceIds: string[]): Promise<ProxyCatalog> {
  return call('codex_proxy_catalog_reorder', { sourceIds });
}
export function getProxyCatalogDependencies(sourceId: string): Promise<ProxyCatalogDependencies> {
  return call('codex_proxy_catalog_dependencies', { sourceId });
}
export function setProxyCatalogAutoUpdate(sourceId: string, enabled: boolean): Promise<ProxyCatalog> {
  return call('codex_proxy_catalog_set_auto_update', { sourceId, enabled });
}
export function setProxyCatalogNetwork(sourceId: string, revision: string, network: ProxyCatalogNetwork): Promise<ProxyCatalog> {
  return call('codex_proxy_catalog_network', { sourceId, revision, network });
}
export function setProxyCatalogDefault(sourceId: string, itemId: string, selections: ProxyCatalogSelections, groupId?: string): Promise<ProxyCatalog> {
  return call('codex_proxy_catalog_set_default', { sourceId, itemId, selections, ...(groupId === undefined ? {} : { groupId }) });
}
export function clearProxyCatalogDefault(sourceId: string): Promise<ProxyCatalog> {
  return call('codex_proxy_catalog_clear_default', { sourceId });
}
export function bindProxyCatalog(accountId: string, sourceId: string, itemId: string, selections: ProxyCatalogSelections, groupId?: string): Promise<CodexAccount> {
  return call('codex_proxy_catalog_bind', { accountId, sourceId, itemId, selections, ...(groupId === undefined ? {} : { groupId }) });
}
export function probeProxyCatalog(requestId: string, sourceId: string, itemId: string, selections: ProxyCatalogSelections): Promise<CodexProxyProbeResult> {
  return call('codex_proxy_catalog_probe', { requestId, sourceId, itemId, selections });
}
function catalogGroupSortRank(group: ProxyCatalogGroup): number {
  const hidden = Boolean(group.hidden);
  if (!hidden && group.kind === 'select') return 0;
  if (!hidden) return 1;
  if (group.kind === 'select') return 2;
  return 3;
}

/** Order Clash groups cleanly: visible `select` groups first, then visible policy groups, then hidden groups. */
export function catalogVisibleGroups(source: ProxyCatalogSource, includeHidden = false): ProxyCatalogGroup[] {
  const indexed = source.groups.map((group, index) => ({ group, index }));
  const filtered = includeHidden ? indexed : indexed.filter(({ group }) => !group.hidden);
  return filtered
    .sort((a, b) => catalogGroupSortRank(a.group) - catalogGroupSortRank(b.group) || a.index - b.index)
    .map(({ group }) => group);
}

/** Partition groups into primary visible groups and secondary hidden groups while preserving relative order. */
export function catalogPartitionGroups(source: ProxyCatalogSource): {
  visible: ProxyCatalogGroup[];
  hidden: ProxyCatalogGroup[];
  all: ProxyCatalogGroup[];
} {
  const visible = catalogVisibleGroups(source, false);
  const hidden = source.groups
    .map((group, index) => ({ group, index }))
    .filter(({ group }) => Boolean(group.hidden))
    .sort((a, b) => catalogGroupSortRank(a.group) - catalogGroupSortRank(b.group) || a.index - b.index)
    .map(({ group }) => group);
  return { visible, hidden, all: [...visible, ...hidden] };
}

/** Only reachable selectors matter: unrelated groups never block binding a node. */
export function catalogSelectors(source: ProxyCatalogSource, itemId: string, selections: ProxyCatalogSelections): ProxyCatalogGroup[] {
  if (source.nativeProfile && itemId) {
    return source.groups
      .map((group, index) => ({ group, index }))
      .filter(({ group }) => group.kind === 'select')
      .sort((a, b) => Number(Boolean(a.group.hidden)) - Number(Boolean(b.group.hidden)) || a.index - b.index)
      .map(({ group }) => group);
  }
  const required: ProxyCatalogGroup[] = [];
  const visited = new Set<string>();
  const visit = (item: ProxyCatalogGroup | ProxyCatalogNode | undefined) => {
    if (!item || visited.has(item.id)) return;
    visited.add(item.id);
    if (!('kind' in item)) {
      if (item.dialerProxy) visit([...source.nodes, ...source.groups].find((entry) => entry.name === item.dialerProxy));
      return;
    }
    const group = item;
    if (group.kind === 'select') required.push(group);
    const members = group.kind === 'select' ? [selections[group.id]].filter(Boolean) : group.members;
    for (const name of members) visit([...source.nodes, ...source.groups].find((entry) => entry.name === name));
  };
  visit([...source.nodes, ...source.groups].find((entry) => entry.id === itemId));
  return required;
}
const catalogGroupLabels: Record<string, string> = {
  native: 'groups', relay: 'groups', select: 'manualGroup', 'url-test': 'latencyGroup', fallback: 'fallbackGroup', 'load-balance': 'loadBalanceGroup',
};
/** Resolve only known group strategies to localized labels. */
export function catalogGroupKindKey(kind: string): string {
  return `codex.proxy.catalog.${Object.prototype.hasOwnProperty.call(catalogGroupLabels, kind) ? catalogGroupLabels[kind] : 'reasonStrategy'}`;
}
/** Only these built-ins preserve fail-closed group semantics for account proxies. */
export function isCatalogBlockingMember(name: string): boolean {
  return name === 'REJECT' || name === 'REJECT-DROP';
}
/** Explain unavailable resources using fixed copy only, never backend details. */
export function catalogUnsupportedKey(item?: { error?: string | null; kind?: string; protocol?: string }, memberName?: string): string {
  const prefix = 'codex.proxy.catalog.';
  if (!item) {
    if (isCatalogBlockingMember(memberName ?? '')) return prefix + 'blockingMemberHint';
    return prefix + (['DIRECT', 'PASS', 'PASS-RULE', 'COMPATIBLE'].includes(memberName ?? '') ? 'reasonBuiltin' : 'reasonMissing');
  }
  const reasons: Record<string, string> = {
    SUBSCRIPTION_GROUP_STRATEGY: 'reasonStrategy',
    SUBSCRIPTION_GROUP_OPTIONS: 'reasonOptions',
    SUBSCRIPTION_GROUP_TIMEOUT: 'reasonGroupTimeout',
    SUBSCRIPTION_PROVIDER_UNSUPPORTED: 'reasonProvider',
    SUBSCRIPTION_PROVIDER_CONFIG: 'reasonProviderConfig',
    PROXY_PROFILE_DIRECTORY: 'resourceDirectoryRequired',
    PROXY_PROFILE_RESOURCE: 'resourceMissing',
    SUBSCRIPTION_GROUP_UNAVAILABLE: 'reasonMembers',
    SUBSCRIPTION_GROUP_CYCLE: 'reasonCycle',
    SUBSCRIPTION_GROUP_MEMBER_MISSING: 'reasonMissing',
    SUBSCRIPTION_GROUP_MEMBER_UNSUPPORTED: 'reasonMemberUnsupported',
    PROXY_UNSUPPORTED_OPTION: 'reasonOptions',
    PROXY_TLS_INSECURE: 'refreshRequired',
    PROXY_TRANSPORT_UNSUPPORTED: 'reasonTransport',
    PROXY_ECH_UNSUPPORTED: 'reasonEch',
    SUBSCRIPTION_INVALID: 'reasonInvalid',
  };
  if (item.error && reasons[item.error]) return prefix + reasons[item.error];
  if (item.kind && !Object.prototype.hasOwnProperty.call(catalogGroupLabels, item.kind)) return prefix + 'reasonStrategy';
  if (item.error === 'SUBSCRIPTION_UNSUPPORTED') return prefix + 'reasonOptions';
  return prefix + 'reasonUnknown';
}
/** Never show an untrusted backend message or a subscription URL in an error. */
export function catalogErrorKey(error: unknown): string {
  const prerequisite = proxyEnginePrerequisiteKey(error);
  if (prerequisite) return prerequisite;
  const code = String(error).replace(/^Error:\s*/, '').trim();
  if (code === 'UNIFIED_PROXY_STORAGE' || code === 'UNIFIED_PROXY_LOADING') return 'codex.proxy.unified.errorRead';
  if (code === 'UNIFIED_PROXY_TIMEOUT') return 'codex.proxy.unified.errorTimeout';
  if (code === 'CATALOG_FILE_NOT_FOUND') return 'codexProxy.errorFileNotFound';
  if (code === 'CATALOG_FILE_READ') return 'codexProxy.errorFileRead';
  if (code === 'CATALOG_STORAGE') return 'codexProxy.errorStorage';
  if (code === 'PROXY_FAKE_IP_BLOCKED') return 'codexProxy.errorFakeIpBlocked';
  if (code === 'PROXY_CONNECT_FAILED') return 'codexProxy.errorConnectFailed';
  if (code === 'PROXY_RESOURCE_SELECTION_REQUIRED') return 'codexProxy.errorSelectionRequired';
  if (code === 'SUBSCRIPTION_ITEM_LIMIT_TRUNCATED') return 'codexProxy.warningItemLimitTruncated';
  const keys: Record<string, string> = {
    IMPORT_INVALID: 'invalidInput', IMPORT_AMBIGUOUS: 'ambiguous', IMPORT_EMPTY: 'noNewNodes', CATALOG_URL: 'invalidInput', CATALOG_NAME: 'invalidInput', CATALOG_FORMAT: 'invalidInput',
    CATALOG_INVALID: 'invalidInput', CATALOG_DOWNLOAD: 'downloadFailed', CATALOG_REDIRECT: 'downloadRedirect',
    CATALOG_DOWNLOAD_DENIED: 'downloadDenied', CATALOG_DOWNLOAD_TLS: 'downloadTls',
    CATALOG_DOWNLOAD_DNS: 'errorDns',
    CATALOG_TIMEOUT: 'timeout', CATALOG_LIMIT: 'tooLarge', CATALOG_BUSY: 'busy', CATALOG_FINISHING: 'busy',
    CATALOG_FILE_TOO_LARGE: 'tooLarge',
    CATALOG_CHANGED: 'changed', CATALOG_NOT_FOUND: 'changed', CATALOG_EXISTS: 'exists',
    CATALOG_PARTIAL_UNBIND: 'partialDelete', CATALOG_PROVIDER_PARTIAL: 'partialProviders',
    PROXY_ECH_DNS: 'errorEchDns', PROXY_DNS_FAILED: 'errorDns', PROXY_TLS_FAILED: 'errorTls', PROXY_HANDSHAKE_FAILED: 'errorHandshake',
    PROXY_CONNECTION_REFUSED: 'errorRefused', PROXY_CONNECT_TIMEOUT: 'errorConnectTimeout', PROXY_TARGET_FAILED: 'errorTarget',
    PROXY_INTERFACE_FAILED: 'errorInterface', PROXY_NETWORK_INVALID: 'errorInterface', PROXY_INTERFACES_FAILED: 'errorInterface',
    PROXY_DNS_INVALID: 'invalidDnsServer',
    PROXY_PROBE_BUSY: 'busy', PROXY_RESOURCE_INVALID: 'unsupported', PROXY_UNSUPPORTED_OPTION: 'unsupported',
    SUBSCRIPTION_UNSUPPORTED: 'unsupported', SUBSCRIPTION_INVALID: 'invalidInput', SUBSCRIPTION_EMPTY: 'invalidInput',
    SUBSCRIPTION_TOO_LARGE: 'tooLarge', SUBSCRIPTION_DUPLICATE_NAME: 'invalidInput', SUBSCRIPTION_GROUP_UNAVAILABLE: 'unsupported',
    SUBSCRIPTION_GROUP_STRATEGY: 'reasonStrategy', SUBSCRIPTION_GROUP_OPTIONS: 'reasonOptions',
    SUBSCRIPTION_GROUP_CYCLE: 'reasonCycle', SUBSCRIPTION_GROUP_MEMBER_MISSING: 'reasonMissing',
    SUBSCRIPTION_GROUP_MEMBER_UNSUPPORTED: 'reasonMemberUnsupported',
    SUBSCRIPTION_GROUP_TIMEOUT: 'reasonGroupTimeout',
    SUBSCRIPTION_PROVIDER_UNSUPPORTED: 'reasonProvider', PROXY_TLS_INSECURE: 'refreshRequired',
    SUBSCRIPTION_PROVIDER_CONFIG: 'reasonProviderConfig',
    PROXY_PROFILE_DIRECTORY: 'resourceDirectoryRequired',
    PROXY_PROFILE_RESOURCE: 'resourceMissing',
    PROXY_TRANSPORT_UNSUPPORTED: 'reasonTransport', PROXY_ECH_UNSUPPORTED: 'reasonEch',
  };
  if (code === 'CATALOG_CANCELLED' || code === 'PROXY_PROBE_CANCELLED') return 'common.cancelled';
  if (code === 'PROXY_ENGINE_MISSING') return 'codex.proxy.engineMissing';
  if (code === 'PROXY_UNSUPPORTED_PROTOCOL') return 'codex.proxy.unsupportedProtocol';
  if (code === 'PROXY_ENGINE_CONFIG_INVALID') return 'codex.proxy.catalog.reasonInvalid';
  if (code === 'PROXY_PROBE_TIMEOUT' || code === 'PROXY_ENGINE_TIMEOUT') return 'codex.proxy.probeTimeout';
  if (code === 'PROXY_PROBE_FAILED' || code === 'PROXY_PROBE_RESPONSE' || code === 'PROXY_ENGINE_STOPPED' || code === 'PROXY_RUNTIME_NOT_READY') return 'codex.proxy.probeFailed';
  if (code === 'PROXY_RUNTIME_BUSY' || code === 'PROXY_RUNTIME_STARTING') return 'codex.proxy.probeBusy';
  if (code === 'PROXY_RUNTIME_CAPACITY') return 'codex.proxy.runtimeCapacity';
  if (code === 'PROXY_RUNTIME_FAILED' || code === 'PROXY_RUNTIME_READ_TIMEOUT') return 'codex.proxy.runtimeReadFailed';
  return `codex.proxy.catalog.${keys[code] ?? 'failed'}`;
}

export interface ProxyImportOptions {
  protocol: string;
  format: string;
  skipInvalid: boolean;
  skipDuplicates: boolean;
  fallbackName: string;
  resourceDirectory?: string;
  rulesName?: string;
  subscription?: { userAgent: string; direct: boolean; proxy: string };
  localFilePath?: string;
  persistPath?: boolean;
  autoUpdate?: boolean;
}
export interface ProxyImportRow { line: number; name: string | null; protocol: string | null; server: string | null; port: number | null; authenticated: boolean | null; duplicate: boolean; error: string | null }
export interface ProxyImportPreview {
  structured: boolean;
  rows: ProxyImportRow[];
  valid: number;
  invalid: number;
  duplicates: number;
  pendingProviders?: number;
  nativeProfile?: boolean;
  suggestedName?: string | null;
  warnings?: string[];
  skippedCount?: number;
}
export interface ProxyLatency { latencyMs: number; checkedAt: number }
export function previewProxyImport(input: string, options: ProxyImportOptions): Promise<ProxyImportPreview> {
  return call('codex_proxy_catalog_preview', { input, options });
}
export function renameProxySource(sourceId: string, name: string): Promise<ProxyCatalog> {
  return call('codex_proxy_catalog_rename', { sourceId, name });
}
export function measureProxyLatency(requestId: string, sourceId: string, nodeId: string, revision: string, groupId?: string): Promise<ProxyLatency> {
  return call('codex_proxy_catalog_latency', { requestId, sourceId, nodeId, revision, ...(groupId ? { groupId } : {}) });
}
/** Browsing keeps immediate leaf members and child groups as separate choices. */
export function catalogGroupNodes(source: ProxyCatalogSource, groupId: string, includeUnsupported = false): string[] {
  const group = source.groups.find((g) => g.id === groupId);
  const nodes = new Map(source.nodes.map((node) => [node.name, node]));
  return [...new Set((group?.members ?? []).flatMap((name) => { const node = nodes.get(name); return node && (node.supported || includeUnsupported) ? [node.id] : []; }))];
}
/** Test only the clicked item and its descendants, never its parent or other saved choices. */
export function catalogLatencyCandidates(source: ProxyCatalogSource, itemId: string): string[] {
  const ids = new Set<string>();
  const visited = new Set<string>();
  const node = (id: string) => { const value = source.nodes.find((entry) => entry.id === id); if (value?.supported) ids.add(value.id); };
  node(itemId);
  const visit = (id: string) => {
    if (visited.has(id)) return;
    visited.add(id);
    const group = source.groups.find((entry) => entry.id === id);
    for (const name of group?.members ?? []) {
      const leaf = source.nodes.find((entry) => entry.name === name);
      if (leaf) node(leaf.id);
      const child = source.groups.find((entry) => entry.name === name);
      if (child) visit(child.id);
    }
  };
  visit(itemId);
  return [...ids];
}
export function setProxyNodeInsecure(sourceId: string, nodeId: string, revision: string, enabled: boolean): Promise<ProxyCatalog> { return call('codex_proxy_catalog_insecure', { sourceId, nodeId, revision, enabled }); }
export function setProxyGroupInsecure(sourceId: string, groupId: string, revision: string, enabled: boolean): Promise<ProxyCatalog> { return call('codex_proxy_catalog_group_insecure', { sourceId, groupId, revision, enabled }); }
