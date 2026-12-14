import { useEffect, useMemo, useRef, useState } from 'react';
import {
  Check,
  Clock,
  EyeOff,
  FileCode2,
  Gauge,
  LoaderCircle,
  Search,
  Square,
  X,
  Zap,
} from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { ModalErrorMessage } from '../ModalErrorMessage';
import {
  catalogErrorKey,
  catalogPartitionGroups,
  catalogUnsupportedKey,
  type ProxyCatalogNode,
  type ProxyCatalogSource,
} from '../../services/codexProxyCatalogService';
import type { ProxyLatencyLike } from './useProxyLatency';
import {
  compareLatencyEntries,
  getLatencyTone,
  isLatencyTimedOutOrFailed,
  legacyStateToLatencyEntry,
  type ProxyNodeLatencyEntry,
} from '../../utils/codexProxyLatency';
import {
  extractFileBasename,
  matchProxyRegion,
  matchesMultiTermSearch,
  PROXY_REGION_CHIPS,
  type ProxyRegionId,
} from '../../utils/codexProxyPresentation';

type NodeSortMode = 'default' | 'delay' | 'name';

const NODE_PAGE_CHUNK = 120;

/** Collect all reachable leaf nodes of a Clash group (handling nested url-test/fallback subgroups). */
function resolveGroupLeafNodes(source: ProxyCatalogSource, groupId: string): ProxyCatalogNode[] {
  const nodesByName = new Map(source.nodes.map((node) => [node.name, node]));
  const groupsByName = new Map(source.groups.map((group) => [group.name, group]));
  const root = source.groups.find((group) => group.id === groupId);
  if (!root) return source.nodes;

  const collected: ProxyCatalogNode[] = [];
  const seenNodeIds = new Set<string>();
  const visitedGroupIds = new Set<string>();

  const visit = (currentId: string) => {
    if (visitedGroupIds.has(currentId)) return;
    visitedGroupIds.add(currentId);
    const group = source.groups.find((entry) => entry.id === currentId);
    if (!group) return;
    for (const memberName of group.members) {
      const leaf = nodesByName.get(memberName);
      if (leaf && !seenNodeIds.has(leaf.id)) {
        seenNodeIds.add(leaf.id);
        collected.push(leaf);
        continue;
      }
      const childGroup = groupsByName.get(memberName);
      if (childGroup) visit(childGroup.id);
    }
  };

  visit(root.id);
  return collected;
}

/** Nodes are visible where the subscription was expanded; credentials never enter this view. */
export function CodexProxyResourceNodes({
  source,
  itemId,
  busy,
  latency,
  onChoose,
}: {
  source: ProxyCatalogSource;
  itemId: string;
  busy: boolean;
  latency: ProxyLatencyLike;
  onChoose: (id: string) => void;
}) {
  const { t } = useTranslation();
  const [activeGroupId, setActiveGroupId] = useState('');
  const [showHiddenGroups, setShowHiddenGroups] = useState(false);
  const [region, setRegion] = useState<ProxyRegionId>('all');
  const [query, setQuery] = useState('');
  const [sortMode, setSortMode] = useState<NodeSortMode>('default');
  const [hideTimeout, setHideTimeout] = useState(false);
  const [visibleLimit, setVisibleLimit] = useState(NODE_PAGE_CHUNK);

  const isRunning = Boolean(latency.progress?.running ?? latency.running);
  const sortRevision = latency.sortRevision ?? 0;

  // Snapshot entries used for sorting & hide-timeout so cards never jump while a batch is actively streaming.
  const entryMap = useMemo<Record<string, ProxyNodeLatencyEntry>>(() => {
    if (latency.entries && Object.keys(latency.entries).length > 0) {
      return latency.entries;
    }
    const derived: Record<string, ProxyNodeLatencyEntry> = {};
    for (const [id, state] of Object.entries(latency.results)) {
      derived[id] = legacyStateToLatencyEntry(state);
    }
    return derived;
  }, [latency.entries, latency.results]);

  const stableEntriesRef = useRef<Record<string, ProxyNodeLatencyEntry>>(entryMap);
  if (!isRunning) {
    stableEntriesRef.current = entryMap;
  }
  // Refresh the stable snapshot whenever a batch finishes (sortRevision bumps) or source changes.
  const stableEntries = useMemo(
    () => (isRunning ? stableEntriesRef.current : entryMap),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [isRunning, sortRevision, source.id, source.revision, isRunning ? null : entryMap],
  );

  // Reset per-source filter state cleanly when switching sources.
  useEffect(() => {
    setActiveGroupId('');
    setShowHiddenGroups(false);
    setRegion('all');
    setQuery('');
    setVisibleLimit(NODE_PAGE_CHUNK);
  }, [source.id]);

  // Clear stale group tab if the source refreshes in place and removes that group.
  useEffect(() => {
    if (activeGroupId && !source.groups.some((entry) => entry.id === activeGroupId)) {
      setActiveGroupId('');
    }
  }, [source.groups, activeGroupId]);

  // Reset pagination chunk when active filters change.
  useEffect(() => {
    setVisibleLimit(NODE_PAGE_CHUNK);
  }, [activeGroupId, region, query, sortMode, hideTimeout]);

  const { visible: visibleGroups, hidden: hiddenGroups } = useMemo(
    () => catalogPartitionGroups(source),
    [source],
  );
  const displayedGroups = showHiddenGroups ? [...visibleGroups, ...hiddenGroups] : visibleGroups;
  const activeGroup = useMemo(
    () => source.groups.find((entry) => entry.id === activeGroupId) ?? null,
    [source.groups, activeGroupId],
  );

  const groupLeafCountMap = useMemo(() => {
    const counts = new Map<string, number>();
    for (const group of displayedGroups) {
      counts.set(group.id, resolveGroupLeafNodes(source, group.id).length);
    }
    return counts;
  }, [source, displayedGroups]);

  const groupNodes = useMemo(
    () => (activeGroupId ? resolveGroupLeafNodes(source, activeGroupId) : source.nodes),
    [source, activeGroupId],
  );

  const regionCounts = useMemo(() => {
    const counts: Record<ProxyRegionId, number> = {
      all: groupNodes.length,
      HK: 0,
      TW: 0,
      JP: 0,
      SG: 0,
      US: 0,
      KR: 0,
      UK: 0,
      DE: 0,
    };
    for (const node of groupNodes) {
      for (const chip of PROXY_REGION_CHIPS) {
        if (chip.id !== 'all' && chip.pattern?.test(node.name)) {
          counts[chip.id] += 1;
        }
      }
    }
    return counts;
  }, [groupNodes]);

  const filteredAndSorted = useMemo(() => {
    const list = groupNodes.filter((node) => {
      if (region !== 'all' && !matchProxyRegion(node.name, region)) return false;
      if (query.trim() && !matchesMultiTermSearch(`${node.name} ${node.protocol}`, query)) return false;
      if (hideTimeout && node.id !== itemId && isLatencyTimedOutOrFailed(stableEntries[node.id])) {
        return false;
      }
      return true;
    });

    if (sortMode === 'default') return list;
    const copy = [...list];
    if (sortMode === 'name') {
      copy.sort((a, b) => a.name.localeCompare(b.name));
      return copy;
    }
    copy.sort((a, b) => compareLatencyEntries(stableEntries[a.id], stableEntries[b.id]));
    return copy;
  }, [groupNodes, region, query, hideTimeout, itemId, stableEntries, sortMode]);

  const renderedNodes = useMemo(() => {
    if (filteredAndSorted.length <= visibleLimit) return filteredAndSorted;
    const slice = filteredAndSorted.slice(0, visibleLimit);
    if (itemId && !slice.some((node) => node.id === itemId)) {
      const selectedNode = filteredAndSorted.find((node) => node.id === itemId);
      if (selectedNode) return [...slice, selectedNode];
    }
    return slice;
  }, [filteredAndSorted, visibleLimit, itemId]);

  const testableIds = useMemo(
    () => filteredAndSorted.filter((node) => node.supported).map((node) => node.id),
    [filteredAndSorted],
  );

  const handleBatchTest = () => {
    if (!testableIds.length) return;
    if (latency.testBatch) {
      void latency.testBatch(source.id, testableIds, activeGroup?.name, { groupId: activeGroup?.id });
    } else {
      latency.measure(testableIds, false, activeGroup?.id);
    }
  };

  const handleStopBatch = () => {
    if (latency.cancelBatch) {
      latency.cancelBatch();
    } else {
      latency.cancel();
    }
  };

  const handleSingleNodeTest = (nodeId: string) => {
    if (latency.testSingleNode) {
      void latency.testSingleNode(source.id, nodeId, {
        groupId: activeGroup?.id,
        groupName: activeGroup?.name,
      });
    } else {
      latency.measure([nodeId], false, activeGroup?.id);
    }
  };

  const streamProgress = latency.progress && latency.progress.running && latency.progress.total > 0
    ? latency.progress
    : null;
  const progressPercent = streamProgress
    ? Math.min(100, Math.round((streamProgress.completed / Math.max(1, streamProgress.total)) * 100))
    : 0;
  const showRegionBar = source.nodes.length > 1;
  const remainingCount = Math.max(0, filteredAndSorted.length - renderedNodes.length);

  return (
    <div className="codex-resource-node-browser">
      <ModalErrorMessage message={latency.errorKey ? t(latency.errorKey) : null} />

      {source.localFilePath && (
        <div className="codex-resource-local-file-bar" title={source.localFilePath}>
          <FileCode2 size={14} aria-hidden="true" />
          <strong className="codex-resource-local-file-name">
            {extractFileBasename(source.localFilePath)}
          </strong>
          <span className="codex-resource-local-file-hint">
            {t('codexProxy.localFileReloadHint', '已关联本地配置文件，可在更多菜单点击刷新一键重新加载')}
          </span>
        </div>
      )}

      {/* Horizontal Clash Group Tabs */}
      {displayedGroups.length > 0 && (
        <div className="codex-resource-group-tabs" role="tablist" aria-label={t('codex.proxy.catalog.groups')}>
          <button
            type="button"
            role="tab"
            aria-selected={activeGroupId === ''}
            className={`codex-resource-group-tab${activeGroupId === '' ? ' is-active' : ''}`}
            onClick={() => setActiveGroupId('')}
          >
            <span>{t('codexProxy.allNodesTab', '全部节点')}</span>
            <span className="codex-resource-tab-count">{source.nodes.length}</span>
          </button>
          {displayedGroups.map((group) => {
            const active = activeGroupId === group.id;
            const count = groupLeafCountMap.get(group.id) ?? 0;
            return (
              <button
                key={group.id}
                type="button"
                role="tab"
                aria-selected={active}
                className={`codex-resource-group-tab${active ? ' is-active' : ''}${group.hidden ? ' is-hidden-group' : ''}`}
                title={group.name}
                onClick={() => setActiveGroupId(group.id)}
              >
                <span className="codex-resource-group-tab-label">{group.name}</span>
                <span className="codex-resource-tab-count">{count}</span>
              </button>
            );
          })}
          {hiddenGroups.length > 0 && (
            <button
              type="button"
              className={`codex-resource-group-tab is-toggle${showHiddenGroups ? ' is-active' : ''}`}
              aria-pressed={showHiddenGroups}
              onClick={() => setShowHiddenGroups((prev) => !prev)}
            >
              {showHiddenGroups
                ? t('codexProxy.hideSecondaryGroups', '收起隐藏分组')
                : t('codexProxy.showHiddenGroups', '+{{count}} 隐藏分组', { count: hiddenGroups.length })}
            </button>
          )}
        </div>
      )}

      {/* Quick Region Filter Chips */}
      {showRegionBar && (
        <div className="codex-resource-region-chips" role="group" aria-label={t('codexProxy.regionFilterLabel', '地区筛选')}>
          {PROXY_REGION_CHIPS.map((chip) => {
            const count = regionCounts[chip.id];
            const active = region === chip.id;
            const empty = chip.id !== 'all' && count === 0;
            return (
              <button
                key={chip.id}
                type="button"
                className={`codex-resource-region-chip${active ? ' is-active' : ''}`}
                aria-pressed={active}
                disabled={empty && !active}
                onClick={() => setRegion(chip.id)}
              >
                {chip.flag && <span aria-hidden="true">{chip.flag}</span>}
                <span>{t(chip.labelKey, chip.fallbackLabel)}</span>
                {count > 0 && <span className="codex-resource-chip-count">{count}</span>}
              </button>
            );
          })}
        </div>
      )}

      {/* Action Toolbar: Search + Sort + Hide Timeout + Batch Speedtest */}
      <div className="codex-resource-node-toolbar">
        <label className="codex-proxy-search">
          <Search size={15} aria-hidden="true" />
          <input
            value={query}
            aria-label={t('codex.proxy.catalog.search')}
            placeholder={t('codex.proxy.catalog.search')}
            onChange={(event) => setQuery(event.target.value)}
          />
          {query && (
            <button
              type="button"
              className="codex-resource-search-clear"
              aria-label={t('common.close')}
              onClick={() => setQuery('')}
            >
              <X size={13} />
            </button>
          )}
        </label>

        <div className="codex-resource-node-controls">
          <div className="codex-resource-sort-group" role="group" aria-label={t('codexProxy.sortLabel', '排序方式')}>
            {(
              [
                { id: 'default', key: 'codexProxy.sortDefault', fallback: '默认' },
                { id: 'delay', key: 'codexProxy.sortDelay', fallback: '延迟 ↑' },
                { id: 'name', key: 'codexProxy.sortName', fallback: '名称' },
              ] as const
            ).map((opt) => (
              <button
                key={opt.id}
                type="button"
                className={`codex-resource-sort-btn${sortMode === opt.id ? ' is-active' : ''}`}
                aria-pressed={sortMode === opt.id}
                onClick={() => setSortMode(opt.id)}
              >
                {t(opt.key, opt.fallback)}
              </button>
            ))}
          </div>

          <button
            type="button"
            className={`btn btn-secondary compact codex-resource-filter-btn${hideTimeout ? ' active' : ''}`}
            aria-pressed={hideTimeout}
            onClick={() => setHideTimeout((prev) => !prev)}
          >
            <EyeOff size={13} aria-hidden="true" />
            <span>{t('codexProxy.hideTimeout', '隐藏超时')}</span>
          </button>

          {isRunning ? (
            <button
              type="button"
              className="btn btn-secondary compact codex-resource-stop-btn"
              onClick={handleStopBatch}
            >
              <Square size={12} aria-hidden="true" />
              <span>{t('codex.proxy.cancelCheck')}</span>
            </button>
          ) : (
            <button
              type="button"
              className="btn btn-secondary compact"
              disabled={busy || !testableIds.length}
              onClick={handleBatchTest}
            >
              <Gauge size={14} aria-hidden="true" />
              <span>
                {t('codexProxy.batchTest', '批量测速')} · {testableIds.length}
              </span>
            </button>
          )}
        </div>
      </div>

      {/* Live Streaming Progress Bar */}
      {streamProgress && (
        <div className="codex-resource-latency-progress" role="status" aria-live="polite">
          <div className="codex-resource-latency-progress-track">
            <div
              className="codex-resource-latency-progress-fill"
              style={{ width: `${progressPercent}%` }}
            />
          </div>
          <span className="codex-resource-latency-progress-count">
            {streamProgress.completed} / {streamProgress.total} ({progressPercent}%)
          </span>
        </div>
      )}

      {/* Responsive Multi-Column FlClash Node Card Grid */}
      <div
        className="codex-resource-cards-grid"
        role="group"
        aria-label={t('codex.proxy.catalog.nodes')}
      >
        {renderedNodes.map((node) => {
          const entry = entryMap[node.id] ?? { status: 'idle', ms: null, error: null, updatedAt: null };
          const tone = getLatencyTone(entry);
          const active = itemId === node.id;
          const badgeDisabled = busy || !node.supported || entry.status === 'testing';
          const badgeTitle =
            entry.status === 'ok' && entry.ms !== null
              ? `${entry.ms} ms · ${t('codexProxy.clickRetestNode', '点击单独重测该节点')}`
              : entry.status === 'timeout' || entry.status === 'failed'
                ? `${t(catalogErrorKey(entry.error))} · ${t('codexProxy.clickRetestNode', '点击单独重测该节点')}`
                : t('codexProxy.clickTestNode', '点击测试节点延迟');

          return (
            <div
              key={node.id}
              className={`codex-resource-node-card${active ? ' is-selected' : ''}${!node.supported ? ' is-unsupported' : ''}`}
            >
              <button
                type="button"
                className="codex-resource-node-card-main"
                aria-pressed={active}
                disabled={busy || !node.supported}
                onClick={() => onChoose(node.id)}
              >
                <div className="codex-resource-node-card-head">
                  <span className="codex-resource-choice-mark" aria-hidden="true">
                    {active && <Check size={11} />}
                  </span>
                  <strong className="codex-resource-node-card-name" title={node.name}>
                    {node.name}
                  </strong>
                </div>
                <div className="codex-resource-node-card-meta">
                  <span className="codex-resource-protocol-pill">
                    {node.protocol.toUpperCase()}
                  </span>
                  {node.udp === true && (
                    <span className="codex-resource-protocol-pill is-udp">UDP</span>
                  )}
                  {!node.supported && (
                    <span className="codex-resource-unsupported-tag" title={t(catalogUnsupportedKey(node))}>
                      {t(catalogUnsupportedKey(node))}
                    </span>
                  )}
                </div>
              </button>

              <button
                type="button"
                className={`codex-resource-delay-pill is-${tone}`}
                disabled={badgeDisabled}
                title={badgeTitle}
                aria-label={`${node.name} · ${badgeTitle}`}
                onClick={(event) => {
                  event.stopPropagation();
                  handleSingleNodeTest(node.id);
                }}
              >
                {entry.status === 'testing' ? (
                  <LoaderCircle size={13} className="codex-proxy-latency-spinner" aria-hidden="true" />
                ) : entry.status === 'queued' ? (
                  <Clock size={12} aria-hidden="true" />
                ) : entry.status === 'ok' && entry.ms !== null ? (
                  <span>{entry.ms} ms</span>
                ) : entry.status === 'timeout' ? (
                  <span>{t('codex.proxy.latencyTimeout')}</span>
                ) : entry.status === 'failed' || entry.status === 'unsupported' ? (
                  <span>{t('common.failed')}</span>
                ) : (
                  <Zap size={12} aria-hidden="true" />
                )}
              </button>
            </div>
          );
        })}
      </div>

      {!renderedNodes.length && (
        <p className="codex-proxy-page-note codex-resource-nodes-empty">
          {t('codex.proxy.catalog.noResults')}
        </p>
      )}

      {remainingCount > 0 && (
        <div className="codex-resource-nodes-more">
          <button
            type="button"
            className="btn btn-secondary compact"
            onClick={() => setVisibleLimit((prev) => prev + NODE_PAGE_CHUNK)}
          >
            {t('codexProxy.showMoreNodes', '显示更多节点 (剩余 {{count}} 个)', { count: remainingCount })}
          </button>
        </div>
      )}
    </div>
  );
}
