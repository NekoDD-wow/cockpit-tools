import { useCallback, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import {
  batchLatencyProxyCatalog,
  cancelBatchLatencyProxyCatalog,
  catalogErrorKey,
  catalogLatencyCandidates,
  type ProxyBatchLatencySummary,
  type ProxyCatalogSource,
  type ProxyLatencyProgressEvent,
} from '../../services/codexProxyCatalogService';
import { preflightCodexProxyEngine } from '../../services/codexProxyEngineService';
import {
  isLatencyEntryFresh,
  latencyEntryToLegacyState,
  outcomeToLatencyEntry,
  safeRandomUuid,
  type LatencyState,
  type ProxyBatchLatencyProgress,
  type ProxyNodeLatencyEntry,
} from '../../utils/codexProxyLatency';

export const LATENCY_PROGRESS_EVENT = 'codex-proxy-latency-progress';

export interface ProxyBatchLatencyOptions {
  testUrl?: string;
  timeoutMs?: number;
  concurrency?: number;
  onlyStale?: boolean;
  groupId?: string;
}

export interface ProxySingleNodeLatencyOptions {
  groupId?: string;
  groupName?: string;
  testUrl?: string;
  timeoutMs?: number;
}

export interface UseProxyLatencyResult {
  /** Legacy per-node latency map for backward compatibility with CodexProxyPicker & tests. */
  results: Record<string, LatencyState>;
  /** Rich FlClash-style per-node latency entries (status, ms, error, updatedAt). */
  entries: Record<string, ProxyNodeLatencyEntry>;
  /** Active batch progress snapshot. */
  progress: ProxyBatchLatencyProgress;
  /** Increments ONLY when a batch finishes (or cancels with partial results) so sorted cards never jump mid-test. */
  sortRevision: number;
  running: boolean;
  total: number;
  completed: number;
  errorKey: string;
  /** Legacy batch/stale measurement helper preserved for existing callers. */
  measure: (ids: string[], onlyStale?: boolean, groupId?: string) => void;
  /** Legacy cancel alias for cancelBatch. */
  cancel: () => void;
  /** Stream a bounded high-concurrency batch test via backend latency pool. */
  testBatch: (
    sourceId?: string,
    nodeIds?: string[],
    groupName?: string,
    options?: ProxyBatchLatencyOptions,
  ) => Promise<ProxyBatchLatencySummary | null>;
  /** Immediately test a single node without cancelling an active batch or clearing other results. */
  testSingleNode: (
    sourceId: string,
    nodeId: string,
    options?: ProxySingleNodeLatencyOptions,
  ) => Promise<ProxyNodeLatencyEntry | null>;
  /** Cancel the active batch and cleanly reset pending queued/testing entries. */
  cancelBatch: () => void;
}

/** Compatible shape accepted by components that also work with minimal unit-test latency mocks. */
export type ProxyLatencyLike = Pick<
  UseProxyLatencyResult,
  'results' | 'running' | 'total' | 'completed' | 'errorKey' | 'measure' | 'cancel'
> & Partial<UseProxyLatencyResult>;

interface ActiveBatchContext {
  batchId: string;
  sourceId: string;
  targetIds: Set<string>;
  cancelled: boolean;
  settled: boolean;
  completed: number;
  unlisten: UnlistenFn | null;
}

async function subscribeLatencyProgress(
  handler: (event: ProxyLatencyProgressEvent) => void,
): Promise<UnlistenFn | null> {
  if (typeof window === 'undefined') return null;
  try {
    return await listen<ProxyLatencyProgressEvent>(LATENCY_PROGRESS_EVENT, (event) => {
      if (event?.payload) handler(event.payload);
    });
  } catch {
    // Graceful fallback in non-Tauri browser preview or Node test environments.
    return null;
  }
}

function resolveBatchNodeIds(
  source: ProxyCatalogSource | undefined,
  targetSourceId: string,
  nodeIds?: string[],
  groupName?: string,
): string[] {
  const matchesSource = Boolean(source && source.id === targetSourceId);
  if (nodeIds !== undefined) {
    const deduped = [...new Set(nodeIds)];
    if (!matchesSource || !source) return deduped;
    const supported = new Set(source.nodes.filter((n) => n.supported).map((n) => n.id));
    return deduped.filter((id) => supported.has(id));
  }
  if (!matchesSource || !source) return [];
  if (groupName) {
    const group = source.groups.find((g) => g.name === groupName || g.id === groupName);
    if (group) return catalogLatencyCandidates(source, group.id);
  }
  return source.nodes.filter((n) => n.supported).map((n) => n.id);
}

/**
 * Streaming high-concurrency latency hook backed by the Rust warm Mihomo latency pool.
 * Uses a unified per-source entry map (FlClash pattern) so single-node clicks and batch tests
 * remain visible across all Clash group tabs while forwarding groupId to backend testUrl lookups.
 */
export function useProxyLatency(source: ProxyCatalogSource | undefined): UseProxyLatencyResult {
  const key = source ? `${source.id}:${source.revision}` : '';
  const [cache, setCache] = useState<{ key: string; entries: Record<string, ProxyNodeLatencyEntry> }>({
    key,
    entries: {},
  });
  const [progress, setProgress] = useState<ProxyBatchLatencyProgress>({
    running: false,
    batchId: null,
    sourceId: source?.id ?? null,
    completed: 0,
    total: 0,
  });
  const [sortRevision, setSortRevision] = useState(0);
  const [errorKey, setErrorKey] = useState('');

  const latestCache = useRef(cache);
  latestCache.current = cache;
  const latestKey = useRef(key);
  latestKey.current = key;
  const latestSource = useRef(source);
  latestSource.current = source;

  const activeBatch = useRef<ActiveBatchContext | null>(null);
  const batchGen = useRef(0);
  const sourceGen = useRef(0);
  const nodeOpGen = useRef<Map<string, number>>(new Map());

  const bumpNodeOpGen = useCallback((nodeId: string): number => {
    const next = (nodeOpGen.current.get(nodeId) ?? 0) + 1;
    nodeOpGen.current.set(nodeId, next);
    return next;
  }, []);

  const entries = useMemo<Record<string, ProxyNodeLatencyEntry>>(
    () => (cache.key === key ? cache.entries : {}),
    [cache, key],
  );

  const results = useMemo<Record<string, LatencyState>>(() => {
    const map: Record<string, LatencyState> = {};
    for (const [nodeId, entry] of Object.entries(entries)) {
      const legacy = latencyEntryToLegacyState(entry);
      if (legacy) map[nodeId] = legacy;
    }
    return map;
  }, [entries]);

  const patchEntries = useCallback(
    (targetKey: string, updater: (current: Record<string, ProxyNodeLatencyEntry>) => Record<string, ProxyNodeLatencyEntry>) => {
      setCache((old) => {
        const prevEntries = old.key === targetKey ? old.entries : {};
        return {
          key: targetKey,
          entries: updater(prevEntries),
        };
      });
    },
    [],
  );

  const stopActiveBatch = useCallback((notifyBackend: boolean, clearPending: boolean) => {
    const ctx = activeBatch.current;
    if (!ctx) return;
    activeBatch.current = null;
    ctx.cancelled = true;
    const unlisten = ctx.unlisten;
    ctx.unlisten = null;
    if (unlisten) {
      try { unlisten(); } catch { /* ignore */ }
    }
    if (notifyBackend) {
      void cancelBatchLatencyProxyCatalog(ctx.batchId).catch(() => {});
    }
    if (clearPending) {
      const targetKey = latestKey.current;
      patchEntries(targetKey, (prev) => {
        const next = { ...prev };
        for (const nodeId of ctx.targetIds) {
          const cur = next[nodeId];
          if (cur && (cur.status === 'queued' || cur.status === 'testing')) {
            next[nodeId] = { status: 'idle', ms: null, error: null, updatedAt: null };
          }
        }
        return next;
      });
    }
    setProgress((prev) => ({ ...prev, running: false }));
    if (ctx.completed > 0 && !ctx.settled) {
      ctx.settled = true;
      setSortRevision((rev) => rev + 1);
    }
  }, [patchEntries]);

  useLayoutEffect(() => {
    sourceGen.current += 1;
    batchGen.current += 1;
    nodeOpGen.current.clear();
    stopActiveBatch(true, false);
    setCache({ key, entries: {} });
    setProgress({
      running: false,
      batchId: null,
      sourceId: source?.id ?? null,
      completed: 0,
      total: 0,
    });
    setSortRevision(0);
    setErrorKey('');
    return () => {
      sourceGen.current += 1;
      batchGen.current += 1;
      stopActiveBatch(true, false);
    };
  }, [key, source?.id, stopActiveBatch]);

  const cancelBatch = useCallback(() => {
    stopActiveBatch(true, true);
  }, [stopActiveBatch]);

  const testBatch = useCallback(async (
    sourceId?: string,
    nodeIds?: string[],
    groupName?: string,
    options?: ProxyBatchLatencyOptions,
  ): Promise<ProxyBatchLatencySummary | null> => {
    const currentSource = latestSource.current;
    const targetSourceId = sourceId || currentSource?.id || '';
    if (!targetSourceId) return null;

    const targetKey = latestKey.current;
    const prevEntries = latestCache.current.key === targetKey ? latestCache.current.entries : {};

    const resolvedIds = resolveBatchNodeIds(currentSource, targetSourceId, nodeIds, groupName);
    const pendingIds = options?.onlyStale
      ? resolvedIds.filter((id) => !isLatencyEntryFresh(prevEntries[id]))
      : resolvedIds;

    // Cancel any previous batch before starting a new one.
    stopActiveBatch(true, true);
    setErrorKey('');

    if (pendingIds.length === 0 && (nodeIds !== undefined || (currentSource && currentSource.id === targetSourceId))) {
      setProgress({
        running: false,
        batchId: null,
        sourceId: targetSourceId,
        completed: 0,
        total: 0,
      });
      return null;
    }

    const currentGen = ++batchGen.current;
    for (const id of pendingIds) {
      bumpNodeOpGen(id);
    }
    const batchId = safeRandomUuid();
    const targetIdSet = new Set(pendingIds);
    const ctx: ActiveBatchContext = {
      batchId,
      sourceId: targetSourceId,
      targetIds: targetIdSet,
      cancelled: false,
      settled: false,
      completed: 0,
      unlisten: null,
    };
    activeBatch.current = ctx;

    setProgress({
      running: true,
      batchId,
      sourceId: targetSourceId,
      completed: 0,
      total: pendingIds.length,
    });

    try {
      await preflightCodexProxyEngine(!options?.onlyStale);
      if (ctx.cancelled || batchGen.current !== currentGen) return null;

      if (pendingIds.length > 0) {
        patchEntries(targetKey, (prev) => {
          const next = { ...prev };
          for (const id of pendingIds) {
            next[id] = { status: 'queued', ms: null, error: null, updatedAt: null };
          }
          return next;
        });
      }

      const applyOutcomes = (
        outcomes: ProxyLatencyProgressEvent['results'],
        completed: number,
        total: number,
        done: boolean,
      ) => {
        if (ctx.cancelled || batchGen.current !== currentGen) return;
        ctx.completed = completed;
        const now = Date.now();
        if (outcomes.length > 0) {
          patchEntries(targetKey, (prev) => {
            const next = { ...prev };
            for (const outcome of outcomes) {
              next[outcome.nodeId] = outcomeToLatencyEntry(outcome, now);
            }
            return next;
          });
        }
        setProgress({
          running: !done,
          batchId,
          sourceId: targetSourceId,
          completed,
          total: total > 0 ? total : pendingIds.length,
        });
        if (done && !ctx.settled) {
          ctx.settled = true;
          patchEntries(targetKey, (prev) => {
            const next = { ...prev };
            for (const id of ctx.targetIds) {
              const cur = next[id];
              if (cur && (cur.status === 'queued' || cur.status === 'testing')) {
                next[id] = { status: 'idle', ms: null, error: null, updatedAt: null };
              }
            }
            return next;
          });
          setSortRevision((rev) => rev + 1);
        }
      };

      const unlisten = await subscribeLatencyProgress((payload) => {
        if (payload.batchId !== batchId) return;
        applyOutcomes(payload.results ?? [], payload.completed, payload.total, payload.done);
      });
      if (ctx.cancelled || batchGen.current !== currentGen) {
        unlisten?.();
        return null;
      }
      ctx.unlisten = unlisten;

      const resolvedGroupName = groupName
        ?? (options?.groupId && currentSource && currentSource.id === targetSourceId
          ? currentSource.groups.find((g) => g.id === options.groupId)?.name
          : undefined);

      const explicitTestUrl = options?.testUrl?.trim();
      const summary = await batchLatencyProxyCatalog({
        sourceId: targetSourceId,
        batchId,
        ...(pendingIds.length > 0 ? { nodeIds: pendingIds } : {}),
        ...(resolvedGroupName ? { groupName: resolvedGroupName } : {}),
        ...(explicitTestUrl ? { testUrl: explicitTestUrl } : {}),
        ...(options?.timeoutMs !== undefined ? { timeoutMs: options.timeoutMs } : {}),
        ...(options?.concurrency !== undefined ? { concurrency: options.concurrency } : {}),
      });

      if (ctx.cancelled || batchGen.current !== currentGen) return summary;
      applyOutcomes(summary.results ?? [], summary.completed, summary.total, true);
      return summary;
    } catch (error) {
      if (!ctx.cancelled && batchGen.current === currentGen) {
        setErrorKey(catalogErrorKey(error));
        patchEntries(targetKey, (prev) => {
          const next = { ...prev };
          for (const id of ctx.targetIds) {
            const cur = next[id];
            if (cur && (cur.status === 'queued' || cur.status === 'testing')) {
              next[id] = { status: 'idle', ms: null, error: null, updatedAt: null };
            }
          }
          return next;
        });
        setProgress((prev) => ({ ...prev, running: false }));
      }
      return null;
    } finally {
      const unlisten = ctx.unlisten;
      ctx.unlisten = null;
      if (unlisten) {
        try { unlisten(); } catch { /* ignore */ }
      }
      if (activeBatch.current === ctx) {
        activeBatch.current = null;
      }
      if (batchGen.current === currentGen) {
        setProgress((prev) => (prev.batchId === batchId ? { ...prev, running: false } : prev));
      }
    }
  }, [bumpNodeOpGen, patchEntries, stopActiveBatch]);

  const testSingleNode = useCallback(async (
    sourceId: string,
    nodeId: string,
    options?: ProxySingleNodeLatencyOptions,
  ): Promise<ProxyNodeLatencyEntry | null> => {
    const currentSource = latestSource.current;
    const targetSourceId = sourceId || currentSource?.id || '';
    if (!targetSourceId || !nodeId) return null;

    const targetKey = latestKey.current;
    const startSourceGen = sourceGen.current;
    const opGen = bumpNodeOpGen(nodeId);

    if (!activeBatch.current) {
      setErrorKey('');
    }

    patchEntries(targetKey, (prev) => ({
      ...prev,
      [nodeId]: { status: 'testing', ms: null, error: null, updatedAt: null },
    }));

    try {
      await preflightCodexProxyEngine(true);
      if (sourceGen.current !== startSourceGen || nodeOpGen.current.get(nodeId) !== opGen) {
        return null;
      }

      const resolvedGroupName =
        options?.groupName ??
        (options?.groupId && currentSource && currentSource.id === targetSourceId
          ? currentSource.groups.find((g) => g.id === options.groupId)?.name
          : undefined);

      // Always route single-node latency checks through the warm pooled batch engine
      // (same fast Mihomo controller pool used by "Test Group"), without cancelling
      // any active batch, mutating batch progress, or bumping sortRevision mid-click.
      const explicitTestUrl = options?.testUrl?.trim();
      const summary = await batchLatencyProxyCatalog({
        sourceId: targetSourceId,
        batchId: safeRandomUuid(),
        nodeIds: [nodeId],
        ...(resolvedGroupName ? { groupName: resolvedGroupName } : {}),
        ...(explicitTestUrl ? { testUrl: explicitTestUrl } : {}),
        ...(options?.timeoutMs !== undefined ? { timeoutMs: options.timeoutMs } : {}),
        concurrency: 1,
      });
      const outcome = summary.results.find((item) => item.nodeId === nodeId);
      const entry: ProxyNodeLatencyEntry = outcome
        ? outcomeToLatencyEntry(outcome)
        : { status: 'failed', ms: null, error: 'PROXY_PROBE_FAILED', updatedAt: Date.now() };

      if (sourceGen.current !== startSourceGen || nodeOpGen.current.get(nodeId) !== opGen) {
        return null;
      }
      patchEntries(targetKey, (prev) => ({
        ...prev,
        [nodeId]: entry,
      }));
      return entry;
    } catch (error) {
      if (sourceGen.current !== startSourceGen || nodeOpGen.current.get(nodeId) !== opGen) {
        return null;
      }
      const code = String(error).replace(/^Error:\s*/, '').trim();
      const status = code.includes('TIMEOUT')
        ? 'timeout'
        : code.includes('UNSUPPORTED')
          ? 'unsupported'
          : 'failed';
      const entry: ProxyNodeLatencyEntry = {
        status,
        ms: null,
        error: code || 'PROXY_PROBE_FAILED',
        updatedAt: Date.now(),
      };
      patchEntries(targetKey, (prev) => ({
        ...prev,
        [nodeId]: entry,
      }));
      if (code !== 'CATALOG_CANCELLED' && code !== 'PROXY_PROBE_CANCELLED') {
        setErrorKey(catalogErrorKey(error));
      }
      return entry;
    }
  }, [bumpNodeOpGen, patchEntries]);

  const measure = useCallback((ids: string[], onlyStale = false, groupId?: string) => {
    const currentSource = latestSource.current;
    if (!currentSource) return;
    void testBatch(currentSource.id, ids, undefined, { onlyStale, groupId });
  }, [testBatch]);

  return {
    results,
    entries,
    progress,
    sortRevision,
    running: progress.running,
    total: progress.total,
    completed: progress.completed,
    errorKey,
    measure,
    cancel: cancelBatch,
    testBatch,
    testSingleNode,
    cancelBatch,
  };
}
