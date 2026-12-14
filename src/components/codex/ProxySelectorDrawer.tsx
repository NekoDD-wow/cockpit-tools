import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
  type UIEvent,
} from 'react';
import { createPortal } from 'react-dom';
import { useTranslation } from 'react-i18next';
import {
  ArrowDownUp,
  Check,
  ChevronLeft,
  ChevronRight,
  Clock,
  Cloud,
  Crosshair,
  Eye,
  EyeOff,
  FileCode2,
  Filter,
  Gauge,
  GitBranch,
  Layers,
  LoaderCircle,
  RefreshCw,
  Search,
  Server,
  Shuffle,
  Square,
  Users,
  X,
  Zap,
} from 'lucide-react';
import {
  catalogErrorKey,
  catalogGroupKindKey,
  catalogUnsupportedKey,
  type ProxyCatalog,
  type ProxyCatalogGroup,
  type ProxyCatalogNode,
  type ProxyCatalogSelections,
  type ProxyCatalogSource,
} from '../../services/codexProxyCatalogService';
import type { CodexProxyRuntimeStatus } from '../../services/codexAccountProxyService';
import type { LatencyState } from '../../utils/codexProxyLatency';
import type { ProxyLatencyLike } from './useProxyLatency';
import { proxyPickerTarget } from '../../utils/codexProxyPickerModel';
import { useEscCloseTopmost } from '../../hooks/useEscClose';
import { useModalScrollLock } from '../../hooks/useModalScrollLock';
import { useModalFocusTrap } from '../../hooks/useModalFocusTrap';
import { ModalErrorMessage } from '../ModalErrorMessage';
import { CodexProxySelectionIssues } from './CodexProxySelectionIssues';

// ============================================
// Pure Types & Helpers (exported for tests & consumers)
// ============================================

export type NodeOccupancyMap = Record<string, string[]>;

export type ProxyRegionId = 'all' | 'HK' | 'TW' | 'JP' | 'SG' | 'US' | 'KR' | 'GB' | 'DE';

export type DrawerNodeSort = 'default' | 'delay' | 'name';

export type DrawerLatencyTone = 'idle' | 'queued' | 'running' | 'good' | 'slow' | 'error';

export interface ProxyRegionFilterDef {
  id: ProxyRegionId;
  flag: string;
  labelKey: string;
  fallback: string;
  pattern: RegExp | null;
}

export const REGION_FILTERS: readonly ProxyRegionFilterDef[] = [
  { id: 'all', flag: '', labelKey: 'codexProxy.drawer.regionAll', fallback: 'All', pattern: null },
  { id: 'HK', flag: '🇭🇰', labelKey: 'codexProxy.drawer.regionHK', fallback: 'Hong Kong', pattern: /🇭🇰|香港|hong\s*kong|(?<![a-z])(?:hk|hkg)(?![a-z])/i },
  { id: 'TW', flag: '🇹🇼', labelKey: 'codexProxy.drawer.regionTW', fallback: 'Taiwan', pattern: /🇹🇼|台湾|台灣|台北|新北|彰化|taiwan|taipei|(?<![a-z])(?:tw|tpe)(?![a-z])/i },
  { id: 'JP', flag: '🇯🇵', labelKey: 'codexProxy.drawer.regionJP', fallback: 'Japan', pattern: /🇯🇵|日本|东京|東京|大阪|埼玉|成田|japan|tokyo|osaka|(?<![a-z])(?:jp|jpn|nrt|kix)(?![a-z])/i },
  { id: 'SG', flag: '🇸🇬', labelKey: 'codexProxy.drawer.regionSG', fallback: 'Singapore', pattern: /🇸🇬|新加坡|狮城|獅城|singapore|(?<![a-z])(?:sg|sgp|sin)(?![a-z])/i },
  { id: 'US', flag: '🇺🇸', labelKey: 'codexProxy.drawer.regionUS', fallback: 'United States', pattern: /🇺🇸|美国|美國|洛杉矶|硅谷|圣何塞|西雅图|纽约|达拉斯|芝加哥|united\s*states|america|los\s*angeles|san\s*jose|seattle|new\s*york|dallas|silicon|(?<![a-z])(?:us|usa)(?![a-z])/i },
  { id: 'KR', flag: '🇰🇷', labelKey: 'codexProxy.drawer.regionKR', fallback: 'South Korea', pattern: /🇰🇷|韩国|韓國|首尔|首爾|春川|釜山|korea|seoul|busan|(?<![a-z])(?:kr|kor|icn)(?![a-z])/i },
  { id: 'GB', flag: '🇬🇧', labelKey: 'codexProxy.drawer.regionGB', fallback: 'United Kingdom', pattern: /🇬🇧|英国|英國|伦敦|倫敦|united\s*kingdom|britain|london|(?<![a-z])(?:uk|gb|gbr|lhr)(?![a-z])/i },
  { id: 'DE', flag: '🇩🇪', labelKey: 'codexProxy.drawer.regionDE', fallback: 'Germany', pattern: /🇩🇪|德国|德國|法兰克福|法蘭克福|germany|frankfurt|(?<![a-z])(?:de|deu|fra)(?![a-z])/i },
] as const;

export function matchRegionFilter(nodeName: string, region: ProxyRegionId): boolean {
  if (region === 'all') return true;
  const def = REGION_FILTERS.find((entry) => entry.id === region);
  return def?.pattern ? def.pattern.test(nodeName) : true;
}

export function drawerLatencyTone(result: LatencyState | undefined): DrawerLatencyTone {
  if (!result || result.status === 'cancelled') return 'idle';
  if (result.status === 'queued') return 'queued';
  if (result.status === 'running') return 'running';
  if (result.status === 'error') return 'error';
  if (result.status !== 'success') return 'idle';
  const ms = result.value.latencyMs;
  if (!Number.isFinite(ms) || ms < 0) return 'error';
  if (ms < 600) return 'good';
  if (ms <= 1200) return 'slow';
  return 'error';
}

export function isLatencyTimeoutOrError(result: LatencyState | undefined): boolean {
  if (!result) return false;
  if (result.status === 'error') return true;
  if (result.status === 'success') {
    const ms = result.value.latencyMs;
    return !Number.isFinite(ms) || ms < 0;
  }
  return false;
}

export interface NodeOccupancyEntry {
  label: string;
  sourceId?: string | null;
  itemId?: string | null;
}

export function buildNodeOccupancyMap(entries: NodeOccupancyEntry[]): NodeOccupancyMap {
  const map: NodeOccupancyMap = {};
  const add = (key: string, label: string) => {
    if (!key || !label) return;
    const list = map[key] ?? (map[key] = []);
    if (!list.includes(label)) list.push(label);
  };
  for (const entry of entries) {
    if (!entry.itemId || !entry.label) continue;
    add(entry.itemId, entry.label);
    if (entry.sourceId) add(`${entry.sourceId}:${entry.itemId}`, entry.label);
  }
  return map;
}

export function getNodeOccupants(
  occupancy: NodeOccupancyMap | undefined,
  sourceId: string,
  itemId: string,
  excludeLabel?: string,
): string[] {
  if (!occupancy || !itemId) return [];
  const compositeKey = sourceId ? `${sourceId}:${itemId}` : '';
  const list = (compositeKey && occupancy[compositeKey]) ? occupancy[compositeKey] : occupancy[itemId] ?? [];
  if (!excludeLabel) return list;
  return list.filter((label) => label !== excludeLabel);
}

const ProxyNodeOccupancyContext = createContext<NodeOccupancyMap | undefined>(undefined);

export function ProxyNodeOccupancyProvider({
  value,
  children,
}: {
  value: NodeOccupancyMap;
  children: ReactNode;
}) {
  return (
    <ProxyNodeOccupancyContext.Provider value={value}>
      {children}
    </ProxyNodeOccupancyContext.Provider>
  );
}

export function useProxyNodeOccupancy(): NodeOccupancyMap | undefined {
  return typeof useContext === 'function' ? useContext(ProxyNodeOccupancyContext) : undefined;
}

export interface DrawerGroupPartition {
  visibleGroups: ProxyCatalogGroup[];
  hiddenGroups: ProxyCatalogGroup[];
}

export function partitionDrawerGroups(groups: ProxyCatalogGroup[]): DrawerGroupPartition {
  const visibleSelect: ProxyCatalogGroup[] = [];
  const visibleOther: ProxyCatalogGroup[] = [];
  const hiddenGroups: ProxyCatalogGroup[] = [];
  for (const group of groups) {
    const isHidden = Boolean((group as ProxyCatalogGroup & { hidden?: boolean }).hidden);
    if (isHidden) {
      hiddenGroups.push(group);
    } else if (group.kind === 'select') {
      visibleSelect.push(group);
    } else {
      visibleOther.push(group);
    }
  }
  return {
    visibleGroups: [...visibleSelect, ...visibleOther],
    hiddenGroups,
  };
}

/** Resolve direct leaf nodes first, then reachable descendant leaf nodes for nested Clash groups. */
export function resolveDrawerGroupNodes(
  source: ProxyCatalogSource,
  groupId: string,
): { leafNodes: ProxyCatalogNode[]; childGroups: ProxyCatalogGroup[] } {
  if (!groupId) {
    return { leafNodes: source.nodes, childGroups: [] };
  }
  const group = source.groups.find((entry) => entry.id === groupId);
  if (!group) {
    return { leafNodes: source.nodes, childGroups: [] };
  }
  const nodesByName = new Map(source.nodes.map((node) => [node.name, node]));
  const groupsByName = new Map(source.groups.map((entry) => [entry.name, entry]));
  const directLeaves: ProxyCatalogNode[] = [];
  const childGroups: ProxyCatalogGroup[] = [];
  const seenNodeIds = new Set<string>();
  const seenGroupIds = new Set<string>([group.id]);

  for (const memberName of group.members) {
    const leaf = nodesByName.get(memberName);
    if (leaf && !seenNodeIds.has(leaf.id)) {
      seenNodeIds.add(leaf.id);
      directLeaves.push(leaf);
      continue;
    }
    const child = groupsByName.get(memberName);
    if (child && !seenGroupIds.has(child.id)) {
      seenGroupIds.add(child.id);
      childGroups.push(child);
    }
  }

  // BFS through child groups so top-level selector groups (e.g. FINAL / AI-Only)
  // surface their reachable leaf nodes cleanly while keeping direct leaves first.
  const descendantLeaves: ProxyCatalogNode[] = [];
  const queue = [...childGroups];
  const visited = new Set<string>([group.id, ...childGroups.map((entry) => entry.id)]);
  while (queue.length > 0) {
    const current = queue.shift()!;
    for (const memberName of current.members) {
      const leaf = nodesByName.get(memberName);
      if (leaf && !seenNodeIds.has(leaf.id)) {
        seenNodeIds.add(leaf.id);
        descendantLeaves.push(leaf);
      } else {
        const nested = groupsByName.get(memberName);
        if (nested && !visited.has(nested.id)) {
          visited.add(nested.id);
          queue.push(nested);
        }
      }
    }
  }

  return {
    leafNodes: [...directLeaves, ...descendantLeaves],
    childGroups,
  };
}

export interface DrawerNodeFilterOptions {
  nodes: ProxyCatalogNode[];
  query: string;
  region: ProxyRegionId;
  hideTimeout: boolean;
  unusedOnly: boolean;
  sort: DrawerNodeSort;
  results: Record<string, LatencyState>;
  selectedNodeId?: string;
  sourceId: string;
  nodeOccupancy?: NodeOccupancyMap;
  currentAccountLabel?: string;
  frozenOrderIds?: string[];
}

function delaySortKey(result: LatencyState | undefined): { bucket: number; ms: number } {
  if (!result || result.status === 'queued' || result.status === 'running' || result.status === 'cancelled') {
    return { bucket: 1, ms: Number.POSITIVE_INFINITY };
  }
  if (result.status === 'error') {
    return { bucket: 2, ms: Number.POSITIVE_INFINITY };
  }
  if (result.status !== 'success') {
    return { bucket: 1, ms: Number.POSITIVE_INFINITY };
  }
  const ms = result.value.latencyMs;
  if (!Number.isFinite(ms) || ms < 0) {
    return { bucket: 2, ms: Number.POSITIVE_INFINITY };
  }
  return { bucket: 0, ms };
}

export function filterAndSortDrawerNodes(options: DrawerNodeFilterOptions): ProxyCatalogNode[] {
  const terms = options.query.trim().toLocaleLowerCase().split(/\s+/).filter(Boolean);
  const filtered = options.nodes.filter((node) => {
    const isSelected = Boolean(options.selectedNodeId && node.id === options.selectedNodeId);
    if (terms.length > 0) {
      const haystack = `${node.name} ${node.protocol}`.toLocaleLowerCase();
      if (!terms.every((term) => haystack.includes(term))) return false;
    }
    if (options.region !== 'all' && !matchRegionFilter(node.name, options.region)) {
      return false;
    }
    if (options.hideTimeout && !isSelected && isLatencyTimeoutOrError(options.results[node.id])) {
      return false;
    }
    if (options.unusedOnly && !isSelected) {
      const others = getNodeOccupants(options.nodeOccupancy, options.sourceId, node.id, options.currentAccountLabel);
      if (others.length > 0) return false;
    }
    return true;
  });

  const indexed = filtered.map((node, index) => ({ node, index }));
  if (options.frozenOrderIds && options.frozenOrderIds.length > 0) {
    const pos = new Map(options.frozenOrderIds.map((id, idx) => [id, idx]));
    indexed.sort((a, b) => {
      const left = pos.get(a.node.id) ?? pos.size + a.index;
      const right = pos.get(b.node.id) ?? pos.size + b.index;
      return left - right;
    });
    return indexed.map((entry) => entry.node);
  }

  if (options.sort === 'name') {
    indexed.sort((a, b) => a.node.name.localeCompare(b.node.name, undefined, { numeric: true }) || a.index - b.index);
  } else if (options.sort === 'delay') {
    indexed.sort((a, b) => {
      const left = delaySortKey(options.results[a.node.id]);
      const right = delaySortKey(options.results[b.node.id]);
      if (left.bucket !== right.bucket) return left.bucket - right.bucket;
      if (left.ms !== right.ms) return left.ms - right.ms;
      return a.index - b.index;
    });
  }
  return indexed.map((entry) => entry.node);
}

export interface OneToOneAssignment {
  accountId: string;
  node: ProxyCatalogNode;
  latencyMs?: number;
}

export interface OneToOneDistributionPlan {
  assignments: OneToOneAssignment[];
  unassignedAccountIds: string[];
  healthyUnusedCount: number;
}

/**
 * Assign 1 unique healthy unused node per account (lowest latency first, avoiding IP collisions).
 */
export function buildOneToOneDistribution(
  accountIds: string[],
  candidateNodes: ProxyCatalogNode[],
  results: Record<string, LatencyState>,
  sourceId: string,
  nodeOccupancy?: NodeOccupancyMap,
): OneToOneDistributionPlan {
  const healthyUnused = candidateNodes
    .map((node, index) => ({ node, index, result: results[node.id] }))
    .filter(({ node, result }) => {
      if (!node.supported) return false;
      if (isLatencyTimeoutOrError(result)) return false;
      const occupants = getNodeOccupants(nodeOccupancy, sourceId, node.id);
      return occupants.length === 0;
    });

  healthyUnused.sort((a, b) => {
    const left = delaySortKey(a.result);
    const right = delaySortKey(b.result);
    if (left.bucket !== right.bucket) return left.bucket - right.bucket;
    if (left.ms !== right.ms) return left.ms - right.ms;
    return a.index - b.index;
  });

  const assignments: OneToOneAssignment[] = [];
  const unassignedAccountIds: string[] = [];
  for (let i = 0; i < accountIds.length; i += 1) {
    const candidate = healthyUnused[i];
    if (!candidate) {
      unassignedAccountIds.push(accountIds[i]);
      continue;
    }
    const latencyMs = candidate.result?.status === 'success' && candidate.result.value.latencyMs >= 0
      ? candidate.result.value.latencyMs
      : undefined;
    assignments.push({ accountId: accountIds[i], node: candidate.node, latencyMs });
  }

  return {
    assignments,
    unassignedAccountIds,
    healthyUnusedCount: healthyUnused.length,
  };
}

// ============================================
// Component Interfaces
// ============================================

export type DrawerLatencyController = ProxyLatencyLike;

export interface ProxyDrawerAccountNav {
  index: number;
  total: number;
  hasPrev: boolean;
  hasNext: boolean;
  onPrev: () => void;
  onNext: () => void;
  prevLabel?: string;
  nextLabel?: string;
}

export interface ProxyDrawerModeOption {
  id: string;
  label: string;
  hint?: string;
  disabled?: boolean;
}

export interface ProxyDrawerBatchConfig {
  accountCount: number;
  accountIds: string[];
  canAssignAll: boolean;
  assignAllLabel?: string;
  onAssignAll: () => void;
  onDistributeOneToOne: (plan: OneToOneDistributionPlan, groupId: string) => void;
  onSetAllDirect?: () => void;
  onClearAll?: () => void;
  busy?: boolean;
  progress?: { current: number; total: number } | null;
  onCancelBatch?: () => void;
  summaryNote?: ReactNode;
  resultsPanel?: ReactNode;
}

export interface ProxySelectorDrawerProps {
  title: string;
  subtitle?: string;
  platformBadge?: ReactNode;
  batchBadge?: string;
  accountNav?: ProxyDrawerAccountNav;
  headerTabs?: ReactNode;
  modes?: ProxyDrawerModeOption[];
  activeMode?: string;
  onModeChange?: (modeId: string) => void;
  onClose: () => void;
  closeDisabled?: boolean;
  escEnabled?: boolean;
  focusTrapActive?: boolean;
  errorMessage?: string;
  statusNotice?: ReactNode;
  banner?: ReactNode;
  /** When provided, renders custom content (e.g. Direct form, Follow preview, Details tab) instead of the catalog grid. */
  customBody?: ReactNode;
  /** Rendered below the node grid (inside scroll area) or below customBody. */
  bodyFooter?: ReactNode;
  sources: ProxyCatalogSource[];
  catalogLoading?: boolean;
  catalogError?: string;
  onRetryCatalog?: () => void;
  onGoResources?: () => void;
  sourceId: string;
  itemId: string;
  groupId: string;
  selections: ProxyCatalogSelections;
  onSourceChange: (sourceId: string) => void;
  onSelectItem: (
    itemId: string,
    groupId: string,
    selections?: ProxyCatalogSelections,
    options?: { instant?: boolean },
  ) => void;
  onCatalogChange?: (catalog: ProxyCatalog) => void;
  onPendingChange?: (pending: boolean) => void;
  latency: DrawerLatencyController;
  nodeOccupancy?: NodeOccupancyMap;
  currentAccountLabel?: string;
  selectionBusy?: boolean;
  runtimeStatus?: CodexProxyRuntimeStatus | null;
  footerSummary?: string;
  instantApplySupported?: boolean;
  instantApply?: boolean;
  onInstantApplyChange?: (enabled: boolean) => void;
  canSave?: boolean;
  saving?: boolean;
  saveLabel?: string;
  onSave?: () => void;
  extraActions?: ReactNode;
  batch?: ProxyDrawerBatchConfig;
}

const NODE_CHUNK_SIZE = 60;

function isLocalFileSource(source: ProxyCatalogSource): boolean {
  return Boolean(source.localFilePath);
}

function defaultSelectMember(source: ProxyCatalogSource, group: ProxyCatalogGroup, selections: ProxyCatalogSelections): string {
  const existing = selections[group.id];
  if (existing && group.members.includes(existing)) return existing;
  if (group.nativeSelection && group.members.includes(group.nativeSelection)) return group.nativeSelection;
  const supported = group.members.find((name) => {
    const member = source.nodes.find((node) => node.name === name) ?? source.groups.find((entry) => entry.name === name);
    return Boolean(member?.supported);
  });
  return supported ?? group.members[0] ?? '';
}

export function ProxySelectorDrawer({
  title,
  subtitle,
  platformBadge,
  batchBadge,
  accountNav,
  headerTabs,
  modes,
  activeMode,
  onModeChange,
  onClose,
  closeDisabled = false,
  escEnabled = true,
  focusTrapActive = true,
  errorMessage,
  statusNotice,
  banner,
  customBody,
  bodyFooter,
  sources,
  catalogLoading = false,
  catalogError,
  onRetryCatalog,
  onGoResources,
  sourceId,
  itemId,
  groupId,
  selections,
  onSourceChange,
  onSelectItem,
  onCatalogChange,
  onPendingChange,
  latency,
  nodeOccupancy,
  currentAccountLabel,
  selectionBusy = false,
  footerSummary,
  instantApplySupported = false,
  instantApply = false,
  onInstantApplyChange,
  canSave = false,
  saving = false,
  saveLabel,
  onSave,
  extraActions,
  batch,
}: ProxySelectorDrawerProps) {
  const { t } = useTranslation();
  const titleId = useId();
  const panelRef = useRef<HTMLDivElement>(null);
  const gridScrollRef = useRef<HTMLDivElement>(null);
  const cardRefs = useRef<Map<string, HTMLDivElement>>(new Map());
  const workspaceOccupancy = useProxyNodeOccupancy();
  const effectiveOccupancy = nodeOccupancy ?? workspaceOccupancy;

  const activeSource = useMemo(
    () => sources.find((entry) => entry.id === sourceId) ?? sources[0],
    [sources, sourceId],
  );

  const { visibleGroups, hiddenGroups } = useMemo(
    () => partitionDrawerGroups(activeSource?.groups ?? []),
    [activeSource],
  );

  const [showHiddenGroups, setShowHiddenGroups] = useState(false);
  const [browsingGroupId, setBrowsingGroupId] = useState<string>(() => {
    if (!activeSource) return '';
    if (groupId && activeSource.groups.some((entry) => entry.id === groupId)) return groupId;
    if (itemId && activeSource.groups.some((entry) => entry.id === itemId)) return itemId;
    if (itemId && activeSource.nodes.some((entry) => entry.id === itemId)) return '';
    return visibleGroups[0]?.id ?? '';
  });
  const [query, setQuery] = useState('');
  const [region, setRegion] = useState<ProxyRegionId>('all');
  const [sort, setSort] = useState<DrawerNodeSort>('default');
  const [hideTimeout, setHideTimeout] = useState(false);
  const [unusedOnly, setUnusedOnly] = useState(false);
  const [renderLimit, setRenderLimit] = useState(NODE_CHUNK_SIZE);
  const [locatedNodeId, setLocatedNodeId] = useState<string>('');
  const [pendingCatalogAction, setPendingCatalogAction] = useState(false);

  const prevSourceRef = useRef(activeSource?.id ?? '');
  useEffect(() => {
    const nextId = activeSource?.id ?? '';
    if (nextId !== prevSourceRef.current) {
      prevSourceRef.current = nextId;
      setQuery('');
      setRegion('all');
      setRenderLimit(NODE_CHUNK_SIZE);
      if (activeSource) {
        if (groupId && activeSource.groups.some((entry) => entry.id === groupId)) {
          setBrowsingGroupId(groupId);
        } else if (itemId && activeSource.groups.some((entry) => entry.id === itemId)) {
          setBrowsingGroupId(itemId);
        } else if (itemId && activeSource.nodes.some((entry) => entry.id === itemId)) {
          setBrowsingGroupId('');
        } else {
          const { visibleGroups: nextVisible } = partitionDrawerGroups(activeSource.groups);
          setBrowsingGroupId(nextVisible[0]?.id ?? '');
        }
      } else {
        setBrowsingGroupId('');
      }
    }
  }, [activeSource, groupId, itemId]);

  // If restored binding targets a hidden group, make sure hidden groups are revealed.
  useEffect(() => {
    if (browsingGroupId && hiddenGroups.some((entry) => entry.id === browsingGroupId)) {
      setShowHiddenGroups(true);
    }
  }, [browsingGroupId, hiddenGroups]);

  // If the source refreshes in place and the currently browsed group disappears, reset cleanly.
  useEffect(() => {
    if (!activeSource) {
      if (browsingGroupId) setBrowsingGroupId('');
      return;
    }
    if (browsingGroupId && !activeSource.groups.some((entry) => entry.id === browsingGroupId)) {
      setBrowsingGroupId(visibleGroups[0]?.id ?? '');
    }
  }, [activeSource, browsingGroupId, visibleGroups]);

  const cancelLatency = useCallback(() => {
    if (latency.cancelBatch) latency.cancelBatch();
    else latency.cancel();
  }, [latency]);

  const handleClose = useCallback(() => {
    if (closeDisabled || saving || pendingCatalogAction) return;
    cancelLatency();
    onClose();
  }, [closeDisabled, saving, pendingCatalogAction, cancelLatency, onClose]);

  useEscCloseTopmost(escEnabled, handleClose, panelRef);
  useModalScrollLock(true);
  useModalFocusTrap(panelRef, focusTrapActive);

  // Target identity resolution
  const selectedTarget = useMemo(
    () => (activeSource ? proxyPickerTarget(activeSource, itemId, selections) : undefined),
    [activeSource, itemId, selections],
  );
  const selectedLeafId = useMemo(() => {
    if (!activeSource || !itemId) return '';
    if (activeSource.nodes.some((node) => node.id === itemId)) return itemId;
    if (selectedTarget && 'protocol' in selectedTarget) return selectedTarget.id;
    return '';
  }, [activeSource, itemId, selectedTarget]);

  const activeGroup = useMemo(
    () => activeSource?.groups.find((entry) => entry.id === browsingGroupId),
    [activeSource, browsingGroupId],
  );

  const { leafNodes: groupLeafNodes, childGroups } = useMemo(
    () => (activeSource ? resolveDrawerGroupNodes(activeSource, browsingGroupId) : { leafNodes: [], childGroups: [] }),
    [activeSource, browsingGroupId],
  );

  // Region counts over the current group's leaf nodes (so users can see counts before switching regions)
  const regionCounts = useMemo(() => {
    const counts: Record<ProxyRegionId, number> = {
      all: groupLeafNodes.length,
      HK: 0, TW: 0, JP: 0, SG: 0, US: 0, KR: 0, GB: 0, DE: 0,
    };
    for (const node of groupLeafNodes) {
      for (const def of REGION_FILTERS) {
        if (def.id !== 'all' && def.pattern?.test(node.name)) {
          counts[def.id] += 1;
        }
      }
    }
    return counts;
  }, [groupLeafNodes]);

  // Freeze delay sort order during active streaming latency batch so cards never jump under cursor
  const frozenOrderRef = useRef<{ signature: string; ids: string[] } | null>(null);
  const filterSignature = `${activeSource?.id ?? ''}|${browsingGroupId}|${query}|${region}|${hideTimeout}|${unusedOnly}|${sort}|${latency.sortRevision ?? 0}`;
  const frozenOrderIds = latency.running && sort === 'delay' && frozenOrderRef.current?.signature === filterSignature
    ? frozenOrderRef.current.ids
    : undefined;

  const filteredNodes = useMemo(
    () => filterAndSortDrawerNodes({
      nodes: groupLeafNodes,
      query,
      region,
      hideTimeout,
      unusedOnly,
      sort,
      results: latency.results,
      selectedNodeId: selectedLeafId,
      sourceId: activeSource?.id ?? '',
      nodeOccupancy: effectiveOccupancy,
      currentAccountLabel,
      frozenOrderIds,
    }),
    [
      groupLeafNodes, query, region, hideTimeout, unusedOnly, sort,
      latency.results, selectedLeafId, activeSource?.id,
      effectiveOccupancy, currentAccountLabel, frozenOrderIds,
    ],
  );

  useLayoutEffect(() => {
    if (!latency.running || sort !== 'delay' || frozenOrderRef.current?.signature !== filterSignature) {
      frozenOrderRef.current = { signature: filterSignature, ids: filteredNodes.map((node) => node.id) };
    }
  }, [filteredNodes, filterSignature, latency.running, sort]);

  // Reset chunk window when filters change, while keeping selected node in range if nearby
  useEffect(() => {
    setRenderLimit(NODE_CHUNK_SIZE);
  }, [activeSource?.id, browsingGroupId, query, region, hideTimeout, unusedOnly, sort]);

  const renderedNodes = useMemo(
    () => filteredNodes.slice(0, renderLimit),
    [filteredNodes, renderLimit],
  );
  const remainingCount = Math.max(0, filteredNodes.length - renderedNodes.length);

  // One-to-one batch plan computed live over the current filtered view
  const oneToOnePlan = useMemo(
    () => (batch && activeSource
      ? buildOneToOneDistribution(batch.accountIds, filteredNodes, latency.results, activeSource.id, effectiveOccupancy)
      : null),
    [batch, activeSource, filteredNodes, latency.results, effectiveOccupancy],
  );

  const testableNodeIds = useMemo(
    () => filteredNodes.filter((node) => node.supported).map((node) => node.id),
    [filteredNodes],
  );

  const handleBatchSpeedtest = useCallback(() => {
    if (latency.running) {
      cancelLatency();
      return;
    }
    if (!activeSource || !testableNodeIds.length) return;
    if (latency.testBatch) {
      void latency.testBatch(activeSource.id, testableNodeIds, activeGroup?.name, {
        groupId: activeGroup?.id,
      });
    } else {
      latency.measure(testableNodeIds, false, activeGroup?.id);
    }
  }, [latency, cancelLatency, activeSource, testableNodeIds, activeGroup?.id, activeGroup?.name]);

  const handleTestSingleNode = useCallback((nodeId: string) => {
    if (!activeSource) return;
    if (latency.testSingleNode) {
      void latency.testSingleNode(activeSource.id, nodeId, {
        groupId: activeGroup?.id,
        groupName: activeGroup?.name,
      });
    } else {
      latency.measure([nodeId], false, activeGroup?.id);
    }
  }, [latency, activeSource, activeGroup?.id, activeGroup?.name]);

  const handleSelectLeafNode = useCallback((node: ProxyCatalogNode) => {
    if (selectionBusy || pendingCatalogAction) return;
    if (!node.supported && !node.insecure) return;
    onSelectItem(node.id, activeGroup?.id ?? '', {}, { instant: instantApplySupported && instantApply });
  }, [selectionBusy, pendingCatalogAction, onSelectItem, activeGroup?.id, instantApplySupported, instantApply]);

  const handleBindActiveGroup = useCallback(() => {
    if (!activeSource || !activeGroup || selectionBusy || pendingCatalogAction) return;
    if (!activeGroup.supported) return;
    if (activeGroup.kind === 'select') {
      const member = defaultSelectMember(activeSource, activeGroup, selections);
      onSelectItem(
        activeGroup.id,
        activeGroup.id,
        member ? { ...selections, [activeGroup.id]: member } : selections,
        { instant: instantApplySupported && instantApply },
      );
      return;
    }
    onSelectItem(activeGroup.id, activeGroup.id, {}, { instant: instantApplySupported && instantApply });
  }, [activeSource, activeGroup, selectionBusy, pendingCatalogAction, selections, onSelectItem, instantApplySupported, instantApply]);

  const handleSelectChildGroup = useCallback((child: ProxyCatalogGroup) => {
    if (!activeSource || selectionBusy || pendingCatalogAction || !child.supported) return;
    if (child.kind === 'select') {
      const member = defaultSelectMember(activeSource, child, selections);
      onSelectItem(
        child.id,
        browsingGroupId || child.id,
        member ? { ...selections, [child.id]: member } : selections,
        { instant: instantApplySupported && instantApply },
      );
      return;
    }
    onSelectItem(child.id, browsingGroupId || child.id, {}, { instant: instantApplySupported && instantApply });
  }, [activeSource, selectionBusy, pendingCatalogAction, selections, onSelectItem, browsingGroupId, instantApplySupported, instantApply]);

  const handleLocateSelected = useCallback(() => {
    if (!activeSource || !selectedLeafId) return;
    // If selected node isn't in current filtered list, switch to All Nodes & clear filters so it can be located.
    const currentIndex = filteredNodes.findIndex((node) => node.id === selectedLeafId);
    if (currentIndex === -1) {
      if (browsingGroupId && !groupLeafNodes.some((node) => node.id === selectedLeafId)) {
        setBrowsingGroupId('');
      }
      if (region !== 'all') setRegion('all');
      if (query) setQuery('');
      setRenderLimit((prev) => Math.max(prev, activeSource.nodes.length));
    } else if (currentIndex >= renderLimit) {
      setRenderLimit(currentIndex + 24);
    }
    setLocatedNodeId(selectedLeafId);
    setTimeout(() => {
      const el = cardRefs.current.get(selectedLeafId);
      el?.scrollIntoView?.({ behavior: 'smooth', block: 'center' });
    }, 30);
    setTimeout(() => {
      setLocatedNodeId((curr) => (curr === selectedLeafId ? '' : curr));
    }, 1200);
  }, [activeSource, selectedLeafId, filteredNodes, browsingGroupId, groupLeafNodes, region, query, renderLimit]);

  const handleGridScroll = useCallback((event: UIEvent<HTMLDivElement>) => {
    if (remainingCount <= 0) return;
    const target = event.currentTarget;
    if (target.scrollTop + target.clientHeight >= target.scrollHeight - 280) {
      setRenderLimit((prev) => Math.min(filteredNodes.length, prev + NODE_CHUNK_SIZE));
    }
  }, [remainingCount, filteredNodes.length]);

  const handleSaveClick = useCallback(() => {
    if (!onSave || !canSave || saving || pendingCatalogAction) return;
    // Non-blocking save: cancel any running latency check cleanly and immediately persist.
    if (latency.running) cancelLatency();
    onSave();
  }, [onSave, canSave, saving, pendingCatalogAction, latency.running, cancelLatency]);

  // Build default footer summary
  const computedSummary = useMemo(() => {
    if (footerSummary !== undefined) return footerSummary;
    if (!activeSource || !itemId) return '';
    const item = activeSource.nodes.find((entry) => entry.id === itemId)
      ?? activeSource.groups.find((entry) => entry.id === itemId);
    if (!item) return activeSource.name;
    const grp = groupId && groupId !== item.id
      ? activeSource.groups.find((entry) => entry.id === groupId)?.name
      : undefined;
    const delayResult = selectedLeafId ? latency.results[selectedLeafId] : undefined;
    const delayStr = delayResult?.status === 'success' && delayResult.value.latencyMs >= 0
      ? `${Math.round(delayResult.value.latencyMs)} ms`
      : '';
    return [activeSource.name, grp, item.name, delayStr].filter(Boolean).join(' · ');
  }, [footerSummary, activeSource, itemId, groupId, selectedLeafId, latency.results]);

  const displayedGroups = useMemo(
    () => (showHiddenGroups ? [...visibleGroups, ...hiddenGroups] : visibleGroups),
    [showHiddenGroups, visibleGroups, hiddenGroups],
  );

  const progressPercent = latency.total > 0
    ? Math.min(100, Math.round((latency.completed / latency.total) * 100))
    : 0;

  const drawerContent = (
    <div
      className="proxy-drawer-backdrop"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) handleClose();
      }}
    >
      <div
        ref={panelRef}
        className="proxy-drawer-panel"
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        tabIndex={-1}
      >
        {/* Drawer Header */}
        <header className="proxy-drawer-header">
          <div className="proxy-drawer-header-top">
            <div className="proxy-drawer-identity">
              <div className="proxy-drawer-title-row">
                <h2 id={titleId} className="proxy-drawer-title" title={title}>{title}</h2>
                {platformBadge && <span className="proxy-drawer-platform-badge">{platformBadge}</span>}
                {batchBadge && <span className="proxy-drawer-batch-badge">{batchBadge}</span>}
              </div>
              {subtitle && <p className="proxy-drawer-subtitle" title={subtitle}>{subtitle}</p>}
            </div>

            <div className="proxy-drawer-header-controls">
              {accountNav && accountNav.total > 1 && (
                <div
                  className="proxy-drawer-account-nav"
                  role="group"
                  aria-label={t('codexProxy.drawer.accountSwitch', 'Switch account')}
                >
                  <button
                    type="button"
                    className="proxy-drawer-nav-btn"
                    disabled={!accountNav.hasPrev || saving || selectionBusy}
                    onClick={() => { cancelLatency(); accountNav.onPrev(); }}
                    aria-label={accountNav.prevLabel ?? t('codexProxy.drawer.prevAccount', 'Previous account')}
                    title={accountNav.prevLabel ?? t('codexProxy.drawer.prevAccount', 'Previous account')}
                  >
                    <ChevronLeft size={15} />
                  </button>
                  <span className="proxy-drawer-nav-counter">
                    {accountNav.index + 1} / {accountNav.total}
                  </span>
                  <button
                    type="button"
                    className="proxy-drawer-nav-btn"
                    disabled={!accountNav.hasNext || saving || selectionBusy}
                    onClick={() => { cancelLatency(); accountNav.onNext(); }}
                    aria-label={accountNav.nextLabel ?? t('codexProxy.drawer.nextAccount', 'Next account')}
                    title={accountNav.nextLabel ?? t('codexProxy.drawer.nextAccount', 'Next account')}
                  >
                    <ChevronRight size={15} />
                  </button>
                </div>
              )}
              <button
                type="button"
                className="proxy-drawer-close-btn"
                disabled={closeDisabled || saving || pendingCatalogAction}
                onClick={handleClose}
                aria-label={t('common.close')}
                title={t('common.close')}
              >
                <X size={17} />
              </button>
            </div>
          </div>

          {headerTabs && <div className="proxy-drawer-header-tabs">{headerTabs}</div>}

          {modes && modes.length > 0 && onModeChange && (
            <div
              className="proxy-drawer-mode-pills"
              role="radiogroup"
              aria-label={t('codex.proxy.managerAccounts.mode')}
            >
              {modes.map((modeOption) => {
                const isActive = activeMode === modeOption.id;
                return (
                  <button
                    key={modeOption.id}
                    type="button"
                    role="radio"
                    aria-checked={isActive}
                    className={`proxy-drawer-mode-pill${isActive ? ' is-active' : ''}`}
                    disabled={modeOption.disabled}
                    title={modeOption.hint ?? modeOption.label}
                    onClick={() => onModeChange(modeOption.id)}
                  >
                    {isActive && <Check size={13} aria-hidden="true" />}
                    <span>{modeOption.label}</span>
                  </button>
                );
              })}
            </div>
          )}
        </header>

        {/* Top Error / Status / Banner Notices */}
        <div className="proxy-drawer-notices">
          {errorMessage && <ModalErrorMessage message={errorMessage} />}
          {statusNotice && <div className="proxy-drawer-status-pill" role="status">{statusNotice}</div>}
          {banner}
        </div>

        {/* Drawer Main Body */}
        {customBody !== undefined ? (
          <div className="proxy-drawer-body is-scrollable">
            {customBody}
            {bodyFooter && <div className="proxy-drawer-body-footer">{bodyFooter}</div>}
          </div>
        ) : (
          <div className="proxy-drawer-body">
            {catalogError ? (
              <div className="proxy-drawer-grid-scroll">
                <div className="proxy-drawer-empty">
                  <ModalErrorMessage message={catalogError} />
                  {onRetryCatalog && (
                    <button type="button" className="btn btn-secondary compact" onClick={onRetryCatalog}>
                      <RefreshCw size={14} />{t('common.retry')}
                    </button>
                  )}
                </div>
                {bodyFooter && <div className="proxy-drawer-body-footer">{bodyFooter}</div>}
              </div>
            ) : catalogLoading && sources.length === 0 ? (
              <div className="proxy-drawer-grid-scroll">
                <div className="proxy-drawer-empty" role="status">
                  <LoaderCircle size={20} className="proxy-drawer-spinner" />
                  <p>{t('common.loading')}</p>
                </div>
                {bodyFooter && <div className="proxy-drawer-body-footer">{bodyFooter}</div>}
              </div>
            ) : sources.length === 0 ? (
              <div className="proxy-drawer-grid-scroll">
                <div className="proxy-drawer-empty">
                  <Server size={24} />
                  <p>{t('codex.proxy.unified.emptyCatalog')}</p>
                  {onGoResources && (
                    <button type="button" className="btn btn-primary compact" onClick={onGoResources}>
                      {t('codex.proxy.manager.proxies')}
                    </button>
                  )}
                </div>
                {bodyFooter && <div className="proxy-drawer-body-footer">{bodyFooter}</div>}
              </div>
            ) : (
              <>
                {/* Pinned FlClash-style Source / Group / Region / Action Toolbar */}
                <div className="proxy-drawer-catalog-chrome">
                  {/* Source Selector Strip */}
                  <div
                    className="proxy-drawer-sources"
                    role="tablist"
                    aria-label={t('codex.proxy.catalog.sources')}
                  >
                    {sources.map((src) => {
                      const isActive = src.id === activeSource?.id;
                      const isLocal = isLocalFileSource(src);
                      return (
                        <button
                          key={src.id}
                          type="button"
                          role="tab"
                          aria-selected={isActive}
                          className={`proxy-drawer-source-pill${isActive ? ' is-active' : ''}`}
                          disabled={selectionBusy || pendingCatalogAction}
                          title={src.name}
                          onClick={() => onSourceChange(src.id)}
                        >
                          {isLocal ? <FileCode2 size={13} aria-hidden="true" />
                            : src.kind === 'strategy' ? <Layers size={13} aria-hidden="true" />
                              : src.kind === 'subscription' ? <Cloud size={13} aria-hidden="true" />
                                : <Server size={13} aria-hidden="true" />}
                          <span className="proxy-drawer-source-name">{src.name}</span>
                          <span className="proxy-drawer-count-badge">{src.nodes.length}</span>
                        </button>
                      );
                    })}
                  </div>

                  {/* Group Tab Strip */}
                  {activeSource && (
                    <div className="proxy-drawer-groups-row">
                      <div
                        className="proxy-drawer-groups"
                        role="tablist"
                        aria-label={t('codex.proxy.catalog.groups')}
                      >
                        {displayedGroups.map((grp) => {
                          const isActive = browsingGroupId === grp.id;
                          const isHidden = Boolean((grp as ProxyCatalogGroup & { hidden?: boolean }).hidden);
                          return (
                            <button
                              key={grp.id}
                              type="button"
                              role="tab"
                              aria-selected={isActive}
                              className={`proxy-drawer-group-tab${isActive ? ' is-active' : ''}${isHidden ? ' is-hidden-group' : ''}`}
                              title={`${grp.name} (${t(catalogGroupKindKey(grp.kind))})`}
                              onClick={() => setBrowsingGroupId(grp.id)}
                            >
                              <span className="proxy-drawer-group-name">{grp.name}</span>
                              <span className="proxy-drawer-count-badge">{grp.members.length}</span>
                            </button>
                          );
                        })}
                        <button
                          type="button"
                          role="tab"
                          aria-selected={browsingGroupId === ''}
                          className={`proxy-drawer-group-tab${browsingGroupId === '' ? ' is-active' : ''}`}
                          onClick={() => setBrowsingGroupId('')}
                        >
                          <span className="proxy-drawer-group-name">
                            {t('codexProxy.drawer.allNodes', 'All Nodes')}
                          </span>
                          <span className="proxy-drawer-count-badge">{activeSource.nodes.length}</span>
                        </button>
                      </div>

                      {hiddenGroups.length > 0 && (
                        <button
                          type="button"
                          className="proxy-drawer-hidden-toggle"
                          aria-pressed={showHiddenGroups}
                          onClick={() => setShowHiddenGroups((prev) => !prev)}
                          title={t('codexProxy.drawer.toggleHiddenGroups', 'Show hidden policy groups')}
                        >
                          {showHiddenGroups ? <EyeOff size={12} /> : <Eye size={12} />}
                          <span>
                            {t('codexProxy.drawer.hiddenGroupsCount', 'Hidden ({{count}})', { count: hiddenGroups.length })}
                          </span>
                        </button>
                      )}
                    </div>
                  )}

                  {/* Quick Region Filter Chips */}
                  <div
                    className="proxy-drawer-regions"
                    role="group"
                    aria-label={t('codexProxy.drawer.regionFilterLabel', 'Filter by region')}
                  >
                    {REGION_FILTERS.map((def) => {
                      const count = regionCounts[def.id];
                      const isActive = region === def.id;
                      const isEmpty = def.id !== 'all' && count === 0;
                      return (
                        <button
                          key={def.id}
                          type="button"
                          aria-pressed={isActive}
                          className={`proxy-drawer-region-chip${isActive ? ' is-active' : ''}${isEmpty ? ' is-empty' : ''}`}
                          onClick={() => setRegion(def.id)}
                        >
                          {def.flag && <span aria-hidden="true">{def.flag}</span>}
                          <span>{t(def.labelKey, def.fallback)}</span>
                          <span className="proxy-drawer-count-badge">{count}</span>
                        </button>
                      );
                    })}
                  </div>

                  {/* Action Toolbar */}
                  <div className="proxy-drawer-toolbar">
                    <label className="proxy-drawer-search">
                      <Search size={14} aria-hidden="true" />
                      <input
                        type="text"
                        value={query}
                        onChange={(event) => setQuery(event.target.value)}
                        placeholder={t('codexProxy.drawer.searchPlaceholder', 'Search nodes or protocols (space for AND)')}
                        aria-label={t('codexProxy.drawer.searchPlaceholder', 'Search nodes or protocols (space for AND)')}
                      />
                      {query && (
                        <button
                          type="button"
                          className="proxy-drawer-search-clear"
                          onClick={() => setQuery('')}
                          aria-label={t('common.clear')}
                        >
                          <X size={12} />
                        </button>
                      )}
                    </label>

                    <div className="proxy-drawer-toolbar-actions">
                      <div
                        className="proxy-drawer-sort-group"
                        role="group"
                        aria-label={t('codex.proxy.catalog.sortLabel')}
                      >
                        {([
                          ['default', 'codexProxy.drawer.sortDefault', 'Default'],
                          ['delay', 'codexProxy.drawer.sortDelay', 'Delay ↑'],
                          ['name', 'codexProxy.drawer.sortName', 'Name'],
                        ] as const).map(([value, key, fallback]) => (
                          <button
                            key={value}
                            type="button"
                            className="proxy-drawer-sort-btn"
                            aria-pressed={sort === value}
                            onClick={() => setSort(value)}
                          >
                            {value === 'delay' && <ArrowDownUp size={11} aria-hidden="true" />}
                            <span>{t(key, fallback)}</span>
                          </button>
                        ))}
                      </div>

                      <button
                        type="button"
                        className="proxy-drawer-tool-chip"
                        aria-pressed={hideTimeout}
                        onClick={() => setHideTimeout((prev) => !prev)}
                        title={t('codexProxy.drawer.hideTimeoutHint', 'Hide timed-out or failed nodes (selected node stays visible)')}
                      >
                        <Filter size={12} aria-hidden="true" />
                        <span>{t('codexProxy.drawer.hideTimeout', 'Hide Timeout')}</span>
                      </button>

                      <button
                        type="button"
                        className="proxy-drawer-tool-chip"
                        aria-pressed={unusedOnly}
                        onClick={() => setUnusedOnly((prev) => !prev)}
                        title={t('codexProxy.drawer.unusedOnlyHint', 'Show only nodes not assigned to other accounts')}
                      >
                        <Users size={12} aria-hidden="true" />
                        <span>{t('codexProxy.drawer.unusedOnly', 'Unused Only')}</span>
                      </button>

                      <button
                        type="button"
                        className="proxy-drawer-tool-chip"
                        disabled={!selectedLeafId}
                        onClick={handleLocateSelected}
                        title={t('codexProxy.drawer.locateSelected', 'Locate Selected')}
                      >
                        <Crosshair size={12} aria-hidden="true" />
                        <span>{t('codexProxy.drawer.locateSelected', 'Locate')}</span>
                      </button>

                      <button
                        type="button"
                        className={`proxy-drawer-speedtest-btn${latency.running ? ' is-running' : ''}`}
                        disabled={!latency.running && testableNodeIds.length === 0}
                        onClick={handleBatchSpeedtest}
                      >
                        {latency.running
                          ? <><Square size={12} aria-hidden="true" /><span>{t('codexProxy.drawer.stopTest', 'Stop')}</span></>
                          : <><Gauge size={13} aria-hidden="true" /><span>{t('codexProxy.drawer.testGroup', 'Test Group')}</span></>}
                      </button>
                    </div>
                  </div>

                  {/* Inline Thin Speedtest Progress Bar */}
                  {latency.running && latency.total > 0 && (
                    <div className="proxy-drawer-progress" role="status" aria-live="polite">
                      <div className="proxy-drawer-progress-track">
                        <div
                          className="proxy-drawer-progress-fill"
                          style={{ width: `${progressPercent}%` }}
                        />
                      </div>
                      <span className="proxy-drawer-progress-label">
                        {latency.completed} / {latency.total}
                      </span>
                    </div>
                  )}

                  {latency.errorKey && <ModalErrorMessage message={t(latency.errorKey)} />}
                </div>

                {/* Scrollable Node Card Grid Area */}
                <div
                  ref={gridScrollRef}
                  className="proxy-drawer-grid-scroll"
                  onScroll={handleGridScroll}
                >
                  {/* Group Binding Option when browsing a Clash group tab */}
                  {activeSource && activeGroup && (
                    <button
                      type="button"
                      className={`proxy-drawer-group-bind-card${itemId === activeGroup.id ? ' is-selected' : ''}`}
                      disabled={selectionBusy || pendingCatalogAction || !activeGroup.supported}
                      onClick={handleBindActiveGroup}
                    >
                      <div className="proxy-drawer-group-bind-info">
                        <span className="proxy-drawer-group-bind-icon" aria-hidden="true">
                          <GitBranch size={15} />
                        </span>
                        <div className="proxy-drawer-group-bind-text">
                          <strong>
                            <span>{t('codexProxy.drawer.bindWholeGroup', 'Bind Group Policy')}: {activeGroup.name}</span>
                          </strong>
                          <small>
                            {!activeGroup.supported
                              ? t(catalogUnsupportedKey(activeGroup))
                              : activeGroup.kind === 'select'
                                ? t('codexProxy.drawer.bindSelectGroupHint', 'Bind to this selector group or pick a specific leaf node below')
                                : t('codexProxy.drawer.bindAutoGroupHint', 'Auto-failover / load-balance managed by engine without pinning a single node')}
                          </small>
                        </div>
                      </div>
                      <div className="proxy-drawer-group-bind-right">
                        {(() => {
                          const groupOccupants = getNodeOccupants(effectiveOccupancy, activeSource.id, activeGroup.id);
                          return groupOccupants.length > 0 ? (
                            <span
                              className="proxy-drawer-occupancy-pill"
                              title={groupOccupants.join(', ')}
                            >
                              <Users size={10} aria-hidden="true" />
                              {t('codexProxy.drawer.occupancyCount', '{{count}} accounts', { count: groupOccupants.length })}
                            </span>
                          ) : null;
                        })()}
                        <span className="proxy-drawer-group-kind-tag">
                          {t(catalogGroupKindKey(activeGroup.kind))}
                        </span>
                        {itemId === activeGroup.id && (
                          <span className="proxy-drawer-selected-check" aria-hidden="true">
                            <Check size={12} />
                          </span>
                        )}
                      </div>
                    </button>
                  )}

                  {/* Child Policy Groups inside the current group (e.g. Auto-Asia inside FINAL) */}
                  {activeSource && childGroups.length > 0 && (
                    <>
                      <div className="proxy-drawer-section-label">
                        <span>{t('codexProxy.drawer.subGroupsLabel', 'Policy Sub-Groups')}</span>
                        <span>{childGroups.length}</span>
                      </div>
                      <div className="proxy-drawer-subgroups-grid">
                        {childGroups.map((child) => {
                          const isSelected = itemId === child.id;
                          return (
                            <div
                              key={child.id}
                              className={`proxy-drawer-subgroup-card${isSelected ? ' is-selected' : ''}`}
                            >
                              <button
                                type="button"
                                className="proxy-drawer-subgroup-select"
                                disabled={selectionBusy || pendingCatalogAction || !child.supported}
                                title={child.supported ? `${child.name} · ${t(catalogGroupKindKey(child.kind))}` : t(catalogUnsupportedKey(child))}
                                onClick={() => handleSelectChildGroup(child)}
                              >
                                <strong>{child.name}</strong>
                                <small>{t(catalogGroupKindKey(child.kind))} · {child.members.length}</small>
                              </button>
                              {isSelected && (
                                <span className="proxy-drawer-selected-check" aria-hidden="true">
                                  <Check size={11} />
                                </span>
                              )}
                              <button
                                type="button"
                                className="proxy-drawer-subgroup-enter"
                                title={t('codexProxy.drawer.openGroupTab', 'View nodes in this group')}
                                aria-label={t('codexProxy.drawer.openGroupTab', 'View nodes in this group')}
                                onClick={() => setBrowsingGroupId(child.id)}
                              >
                                <ChevronRight size={13} />
                              </button>
                            </div>
                          );
                        })}
                      </div>
                    </>
                  )}

                  {/* Node Card Grid */}
                  {activeSource && (
                    <>
                      <div className="proxy-drawer-section-label">
                        <span>{t('codexProxy.drawer.nodesLabel', 'Proxy Nodes')}</span>
                        <span>{filteredNodes.length} / {groupLeafNodes.length}</span>
                      </div>

                      {renderedNodes.length === 0 ? (
                        <div className="proxy-drawer-empty">
                          <p>{t('codexProxy.drawer.noMatchingNodes', 'No proxy nodes match the current filters.')}</p>
                          {(query || region !== 'all' || hideTimeout || unusedOnly) && (
                            <button
                              type="button"
                              className="btn btn-secondary compact"
                              onClick={() => {
                                setQuery('');
                                setRegion('all');
                                setHideTimeout(false);
                                setUnusedOnly(false);
                              }}
                            >
                              {t('codexProxy.drawer.resetFilters', 'Reset Filters')}
                            </button>
                          )}
                        </div>
                      ) : (
                        <div className="proxy-drawer-grid" role="listbox" aria-label={t('codex.proxy.catalog.nodes')}>
                          {renderedNodes.map((node) => {
                            const isSelected = selectedLeafId === node.id;
                            const isLocated = locatedNodeId === node.id;
                            const isDisabled = !node.supported && !node.insecure;
                            const result = latency.results[node.id];
                            const tone = drawerLatencyTone(result);
                            const occupants = getNodeOccupants(effectiveOccupancy, activeSource.id, node.id);

                            let latencyLabel: ReactNode = <Zap size={11} aria-hidden="true" />;
                            let latencyTitle = t('codexProxy.drawer.clickToTestNode', 'Click to test latency');
                            if (tone === 'queued') {
                              latencyLabel = <Clock size={11} aria-hidden="true" />;
                              latencyTitle = t('codex.proxy.catalog.latency_queued');
                            } else if (tone === 'running') {
                              latencyLabel = <LoaderCircle size={12} className="proxy-drawer-spinner" aria-hidden="true" />;
                              latencyTitle = t('codex.proxy.catalog.latency_running');
                            } else if (result?.status === 'success' && result.value.latencyMs >= 0) {
                              latencyLabel = `${Math.round(result.value.latencyMs)} ms`;
                              latencyTitle = `${Math.round(result.value.latencyMs)} ms · ${t('codexProxy.drawer.clickToRetest', 'Click to retest')}`;
                            } else if (tone === 'error') {
                              const isTimeout = result?.status === 'error' && String(result.error).includes('TIMEOUT');
                              latencyLabel = t(isTimeout ? 'codex.proxy.latencyTimeout' : 'common.failed');
                              latencyTitle = result?.status === 'error'
                                ? `${t(catalogErrorKey(result.error))} · ${t('codexProxy.drawer.clickToRetest', 'Click to retest')}`
                                : t('common.failed');
                            }

                            return (
                              <div
                                key={node.id}
                                ref={(el) => {
                                  if (el) cardRefs.current.set(node.id, el);
                                  else cardRefs.current.delete(node.id);
                                }}
                                role="option"
                                aria-selected={isSelected}
                                aria-disabled={isDisabled || undefined}
                                tabIndex={isDisabled ? -1 : 0}
                                className={`proxy-drawer-node-card${isSelected ? ' is-selected' : ''}${isLocated ? ' is-located' : ''}${isDisabled ? ' is-disabled' : ''}`}
                                title={isDisabled ? `${node.name}\n${t(catalogUnsupportedKey(node))}` : node.name}
                                onClick={() => handleSelectLeafNode(node)}
                                onKeyDown={(event) => {
                                  if (event.target !== event.currentTarget) return;
                                  if (event.key === 'Enter' || event.key === ' ') {
                                    event.preventDefault();
                                    handleSelectLeafNode(node);
                                  }
                                }}
                              >
                                <div className="proxy-drawer-node-top">
                                  <span className="proxy-drawer-node-name">{node.name}</span>
                                  {isSelected && (
                                    <span className="proxy-drawer-selected-check" aria-hidden="true">
                                      <Check size={12} />
                                    </span>
                                  )}
                                </div>

                                <div className="proxy-drawer-node-bottom">
                                  <div className="proxy-drawer-node-meta">
                                    <span className="proxy-drawer-proto-tag">{node.protocol.toUpperCase()}</span>
                                    {node.udp === true && <span className="proxy-drawer-udp-tag">UDP</span>}
                                    {occupants.length > 0 && (
                                      <span
                                        className="proxy-drawer-occupancy-pill"
                                        title={occupants.join(', ')}
                                      >
                                        <Users size={10} aria-hidden="true" />
                                        {t('codexProxy.drawer.occupancyCount', '{{count}} accounts', { count: occupants.length })}
                                      </span>
                                    )}
                                  </div>

                                  <button
                                    type="button"
                                    className={`proxy-drawer-latency-btn is-${tone}`}
                                    disabled={!node.supported || tone === 'running'}
                                    title={latencyTitle}
                                    aria-label={`${node.name} · ${latencyTitle}`}
                                    onClick={(event) => {
                                      event.stopPropagation();
                                      handleTestSingleNode(node.id);
                                    }}
                                  >
                                    {latencyLabel}
                                  </button>
                                </div>
                              </div>
                            );
                          })}
                        </div>
                      )}

                      {remainingCount > 0 && (
                        <div className="proxy-drawer-load-more">
                          <button
                            type="button"
                            className="btn btn-secondary compact"
                            onClick={() => setRenderLimit((prev) => prev + NODE_CHUNK_SIZE)}
                          >
                            {t('codexProxy.drawer.showMoreNodes', 'Show more ({{count}} remaining)', { count: remainingCount })}
                          </button>
                          <button
                            type="button"
                            className="btn btn-secondary compact"
                            onClick={() => setRenderLimit(filteredNodes.length)}
                          >
                            {t('codexProxy.drawer.showAllNodes', 'Show all')}
                          </button>
                        </div>
                      )}

                      <CodexProxySelectionIssues
                        source={activeSource}
                        target={selectedTarget}
                        busy={selectionBusy}
                        onCatalogChange={onCatalogChange}
                        onPendingChange={(value) => {
                          if (value) cancelLatency();
                          setPendingCatalogAction(value);
                          onPendingChange?.(value);
                        }}
                      />
                    </>
                  )}

                  {bodyFooter && <div className="proxy-drawer-body-footer">{bodyFooter}</div>}
                </div>
              </>
            )}
          </div>
        )}

        {/* Non-Blocking Footer */}
        <footer className="proxy-drawer-footer">
          {batch ? (
            <>
              {batch.summaryNote && (
                <div className="proxy-drawer-footer-summary-row">
                  <div className="proxy-drawer-footer-summary">{batch.summaryNote}</div>
                  {batch.progress && (
                    <span className="proxy-drawer-progress-label" role="status">
                      {batch.progress.current} / {batch.progress.total}
                    </span>
                  )}
                </div>
              )}
              {batch.resultsPanel}
              <div className="proxy-drawer-footer-actions">
                <div className="proxy-drawer-footer-left">
                  {batch.busy ? (
                    <button type="button" className="btn btn-secondary" onClick={batch.onCancelBatch}>
                      {t('common.cancel')}
                    </button>
                  ) : (
                    <button type="button" className="btn btn-secondary" onClick={handleClose}>
                      {t('common.close')}
                    </button>
                  )}
                  {(batch.onSetAllDirect || batch.onClearAll) && (
                    <button
                      type="button"
                      className="btn btn-secondary"
                      disabled={Boolean(batch.busy) || pendingCatalogAction}
                      onClick={() => {
                        if (latency.running) cancelLatency();
                        (batch.onSetAllDirect ?? batch.onClearAll)?.();
                      }}
                    >
                      {batch.onSetAllDirect
                        ? t('codexProxy.drawer.batchSetDirect', 'Set All Direct')
                        : t('codexProxy.drawer.batchClearProxy', 'Clear Proxy')}
                    </button>
                  )}
                  {batch.onSetAllDirect && batch.onClearAll && (
                    <button
                      type="button"
                      className="btn btn-secondary"
                      disabled={Boolean(batch.busy) || pendingCatalogAction}
                      onClick={() => {
                        if (latency.running) cancelLatency();
                        batch.onClearAll?.();
                      }}
                    >
                      {t('codexProxy.drawer.batchClearProxy', 'Clear Proxy')}
                    </button>
                  )}
                </div>

                <div className="proxy-drawer-batch-actions">
                  {oneToOnePlan && (
                    <button
                      type="button"
                      className="btn btn-secondary proxy-drawer-batch-btn-auto"
                      disabled={Boolean(batch.busy) || pendingCatalogAction || oneToOnePlan.assignments.length === 0}
                      title={
                        oneToOnePlan.healthyUnusedCount < batch.accountCount
                          ? t('codexProxy.drawer.batchDistributePartialHint', '{{available}} unused healthy nodes available for {{total}} accounts', {
                              available: oneToOnePlan.healthyUnusedCount,
                              total: batch.accountCount,
                            })
                          : t('codexProxy.drawer.batchDistributeHint', 'Assign each account a unique lowest-latency unused node')
                      }
                      onClick={() => {
                        if (latency.running) cancelLatency();
                        batch.onDistributeOneToOne(oneToOnePlan, browsingGroupId);
                      }}
                    >
                      <Shuffle size={14} aria-hidden="true" />
                      <span>
                        {t('codexProxy.drawer.batchDistribute', 'Auto 1-to-1 ({{count}})', {
                          count: oneToOnePlan.assignments.length,
                        })}
                      </span>
                    </button>
                  )}

                  <button
                    type="button"
                    className="btn btn-primary"
                    disabled={Boolean(batch.busy) || pendingCatalogAction || !batch.canAssignAll}
                    onClick={() => {
                      if (latency.running) cancelLatency();
                      batch.onAssignAll();
                    }}
                  >
                    {batch.busy ? <RefreshCw size={14} className="proxy-drawer-spinner" /> : <Check size={14} />}
                    <span>{batch.assignAllLabel ?? t('codexProxy.drawer.batchAssignAll', 'Assign All to Selected')}</span>
                  </button>
                </div>
              </div>
            </>
          ) : (
            <>
              {(computedSummary || instantApplySupported) && (
                <div className="proxy-drawer-footer-summary-row">
                  <div className="proxy-drawer-footer-summary" title={computedSummary}>
                    {computedSummary || t('codexProxy.drawer.noSelectionSummary', 'Select a proxy node or group')}
                  </div>
                  {instantApplySupported && onInstantApplyChange && (
                    <label className="proxy-drawer-instant-toggle">
                      <input
                        type="checkbox"
                        checked={instantApply}
                        onChange={(event) => onInstantApplyChange(event.target.checked)}
                      />
                      <span>{t('codexProxy.drawer.instantApply', 'Instant apply')}</span>
                    </label>
                  )}
                </div>
              )}

              <div className="proxy-drawer-footer-actions">
                <div className="proxy-drawer-footer-left">
                  {extraActions}
                </div>
                <div className="proxy-drawer-footer-right">
                  <button
                    type="button"
                    className="btn btn-secondary"
                    disabled={closeDisabled || saving || pendingCatalogAction}
                    onClick={handleClose}
                  >
                    {t('common.close')}
                  </button>
                  {onSave && (
                    <button
                      type="button"
                      className="btn btn-primary"
                      disabled={!canSave || saving || pendingCatalogAction}
                      onClick={handleSaveClick}
                    >
                      {saving ? <RefreshCw size={14} className="proxy-drawer-spinner" /> : <Check size={14} />}
                      <span>{saveLabel ?? t(saving ? 'common.saving' : 'common.save')}</span>
                    </button>
                  )}
                </div>
              </div>
            </>
          )}
        </footer>
      </div>
    </div>
  );

  if (typeof document !== 'undefined' && document.body) {
    return createPortal(drawerContent, document.body);
  }
  return drawerContent;
}
