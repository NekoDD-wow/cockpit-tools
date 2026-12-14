import type { ProxyLatencyNodeOutcome, ProxyNodeLatencyStatus } from '../services/codexProxyCatalogService';

export interface LatencyValue { latencyMs: number; checkedAt: number }
export type LatencyState =
  | { status: 'queued' | 'running' | 'cancelled' }
  | { status: 'success'; value: LatencyValue }
  | { status: 'error'; error: unknown };

export interface ProxyNodeLatencyEntry {
  status: ProxyNodeLatencyStatus;
  ms: number | null;
  error: string | null;
  updatedAt: number | null;
}

export interface ProxyBatchLatencyProgress {
  running: boolean;
  batchId: string | null;
  sourceId: string | null;
  completed: number;
  total: number;
}

export type FlClashLatencyTone = 'good' | 'slow' | 'error' | 'testing' | 'queued' | 'idle';

export const LATENCY_FRESH_MS = 60_000;
export const FLCLASH_GOOD_LATENCY_MS = 600;

/** RFC 4122 v4 UUID helper that works in WebView, Node tests, and non-secure contexts. */
export function safeRandomUuid(): string {
  if (typeof globalThis.crypto?.randomUUID === 'function') {
    return globalThis.crypto.randomUUID();
  }
  const bytes = new Uint8Array(16);
  if (typeof globalThis.crypto?.getRandomValues === 'function') {
    globalThis.crypto.getRandomValues(bytes);
  } else {
    for (let i = 0; i < 16; i += 1) bytes[i] = Math.floor(Math.random() * 256);
  }
  bytes[6] = (bytes[6] & 0x0f) | 0x40;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

export function latencyFresh(result: LatencyState | undefined, now = Date.now()): boolean {
  return result?.status === 'success' && now >= result.value.checkedAt && now - result.value.checkedAt < LATENCY_FRESH_MS;
}

export function isLatencyEntryFresh(entry: ProxyNodeLatencyEntry | undefined, now = Date.now()): boolean {
  return entry?.status === 'ok' && entry.updatedAt !== null && now >= entry.updatedAt && now - entry.updatedAt < LATENCY_FRESH_MS;
}

export function outcomeToLatencyEntry(outcome: ProxyLatencyNodeOutcome, now = Date.now()): ProxyNodeLatencyEntry {
  const checkedAt = typeof outcome.checkedAt === 'number' && Number.isFinite(outcome.checkedAt) ? outcome.checkedAt : now;
  const status = outcome.status;
  if (status === 'ok') {
    const ms = typeof outcome.latencyMs === 'number' && Number.isFinite(outcome.latencyMs) && outcome.latencyMs >= 0
      ? Math.round(outcome.latencyMs)
      : null;
    if (ms !== null) {
      return { status: 'ok', ms, error: null, updatedAt: checkedAt };
    }
    return { status: 'failed', ms: null, error: outcome.error ?? 'PROXY_PROBE_FAILED', updatedAt: checkedAt };
  }
  if (status === 'queued' || status === 'testing') {
    return { status, ms: null, error: null, updatedAt: null };
  }
  if (status === 'timeout') {
    return { status: 'timeout', ms: null, error: outcome.error ?? 'PROXY_PROBE_TIMEOUT', updatedAt: checkedAt };
  }
  if (status === 'unsupported') {
    return { status: 'unsupported', ms: null, error: outcome.error ?? 'PROXY_UNSUPPORTED_PROTOCOL', updatedAt: checkedAt };
  }
  if (status === 'cancelled' || status === 'idle') {
    return { status: 'idle', ms: null, error: null, updatedAt: null };
  }
  return { status: 'failed', ms: null, error: outcome.error ?? 'PROXY_PROBE_FAILED', updatedAt: checkedAt };
}

export function latencyEntryToLegacyState(entry: ProxyNodeLatencyEntry | undefined): LatencyState | undefined {
  if (!entry || entry.status === 'idle') return undefined;
  if (entry.status === 'queued') return { status: 'queued' };
  if (entry.status === 'testing') return { status: 'running' };
  if (entry.status === 'ok' && entry.ms !== null) {
    return { status: 'success', value: { latencyMs: entry.ms, checkedAt: entry.updatedAt ?? Date.now() } };
  }
  return {
    status: 'error',
    error: entry.error ?? (entry.status === 'timeout' ? 'PROXY_PROBE_TIMEOUT' : entry.status === 'unsupported' ? 'PROXY_UNSUPPORTED_PROTOCOL' : 'PROXY_PROBE_FAILED'),
  };
}

export function legacyStateToLatencyEntry(state: LatencyState | undefined): ProxyNodeLatencyEntry {
  if (!state || state.status === 'cancelled') {
    return { status: 'idle', ms: null, error: null, updatedAt: null };
  }
  if (state.status === 'queued') {
    return { status: 'queued', ms: null, error: null, updatedAt: null };
  }
  if (state.status === 'running') {
    return { status: 'testing', ms: null, error: null, updatedAt: null };
  }
  if (state.status === 'success') {
    const ms = Number.isFinite(state.value.latencyMs) && state.value.latencyMs >= 0 ? Math.round(state.value.latencyMs) : null;
    return ms !== null
      ? { status: 'ok', ms, error: null, updatedAt: state.value.checkedAt }
      : { status: 'failed', ms: null, error: 'PROXY_PROBE_FAILED', updatedAt: state.value.checkedAt };
  }
  if (state.status === 'error') {
    const code = String(state.error ?? '');
    const status: ProxyNodeLatencyStatus = code.includes('TIMEOUT')
      ? 'timeout'
      : code.includes('UNSUPPORTED')
        ? 'unsupported'
        : 'failed';
    return { status, ms: null, error: code || 'PROXY_PROBE_FAILED', updatedAt: null };
  }
  return { status: 'idle', ms: null, error: null, updatedAt: null };
}

export function getLatencyTone(entry: ProxyNodeLatencyEntry | undefined): FlClashLatencyTone {
  if (!entry || entry.status === 'idle') return 'idle';
  if (entry.status === 'queued') return 'queued';
  if (entry.status === 'testing') return 'testing';
  if (entry.status === 'timeout' || entry.status === 'failed' || entry.status === 'unsupported') return 'error';
  if (entry.ms === null || !Number.isFinite(entry.ms) || entry.ms < 0) return 'error';
  return entry.ms < FLCLASH_GOOD_LATENCY_MS ? 'good' : 'slow';
}

export function isLatencyTimedOutOrFailed(entry: ProxyNodeLatencyEntry | undefined): boolean {
  return entry?.status === 'timeout' || entry?.status === 'failed';
}

/** FlClash delay sort order: ok (ascending ms) -> untested/pending -> timeout -> failed/unsupported. */
export function compareLatencyEntries(a: ProxyNodeLatencyEntry | undefined, b: ProxyNodeLatencyEntry | undefined): number {
  const rank = (entry: ProxyNodeLatencyEntry | undefined): number => {
    if (!entry || entry.status === 'idle' || entry.status === 'queued' || entry.status === 'testing') return 1;
    if (entry.status === 'ok' && entry.ms !== null) return 0;
    if (entry.status === 'timeout') return 2;
    return 3;
  };
  const ra = rank(a);
  const rb = rank(b);
  if (ra !== rb) return ra - rb;
  if (ra === 0 && a?.ms !== null && b?.ms !== null && a && b) {
    return a.ms - b.ms;
  }
  return 0;
}

/** Three workers, explicit cancellation, no selection changes and no retries. */
export function startLatencyBatch(ids: string[], deps: {
  id: () => string;
  measure: (nodeId: string, requestId: string) => Promise<LatencyValue>;
  cancel: (requestId: string) => Promise<unknown>;
  update: (nodeId: string, state: LatencyState) => void;
}) {
  const queue = [...new Set(ids)];
  const active = new Map<string, string>();
  const finished = new Set<string>();
  let next = 0; let cancelled = false;
  queue.forEach((id) => deps.update(id, { status: 'queued' }));
  const worker = async () => {
    while (!cancelled && next < queue.length) {
      const nodeId = queue[next++]; const requestId = deps.id();
      active.set(requestId, nodeId); deps.update(nodeId, { status: 'running' });
      try {
        const value = await deps.measure(nodeId, requestId);
        if (!cancelled) deps.update(nodeId, { status: 'success', value });
      } catch (error) {
        if (!cancelled) deps.update(nodeId, { status: 'error', error });
      } finally { active.delete(requestId); finished.add(nodeId); }
    }
  };
  const done = Promise.all(Array.from({ length: Math.min(3, queue.length) }, () => worker())).then(() => {});
  return {
    done,
    cancel() {
      if (cancelled) return; cancelled = true;
      for (const id of queue) if (!finished.has(id)) deps.update(id, { status: 'cancelled' });
      for (const requestId of active.keys()) void deps.cancel(requestId).catch(() => {});
    },
  };
}
