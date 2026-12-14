import assert from 'node:assert/strict';
import test from 'node:test';
import { deferred, loadHookModule, settlePromises } from '../../tests/helpers/reactHookHarness';
import {
  compareLatencyEntries,
  FLCLASH_GOOD_LATENCY_MS,
  getLatencyTone,
  isLatencyEntryFresh,
  isLatencyTimedOutOrFailed,
  latencyEntryToLegacyState,
  legacyStateToLatencyEntry,
  outcomeToLatencyEntry,
  safeRandomUuid,
  type ProxyNodeLatencyEntry,
} from './codexProxyLatency';
import {
  catalogPartitionGroups,
  catalogSelectors,
  catalogVisibleGroups,
  type ProxyCatalogGroup,
  type ProxyCatalogSource,
  type ProxyLatencyProgressEvent,
} from '../services/codexProxyCatalogService';

const UUID_V4_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;

const mkGroup = (id: string, name: string, kind: string, members: string[], hidden = false): ProxyCatalogGroup => ({
  id,
  name,
  kind,
  members,
  supported: true,
  error: null,
  hidden,
});

const sampleSource: ProxyCatalogSource = {
  id: 'src-1',
  name: 'Global Config',
  kind: 'subscription',
  nativeProfile: true,
  revision: 'rev-1',
  updatedAt: 1_700_000_000_000,
  lastAttemptAt: null,
  autoUpdate: true,
  error: null,
  default: null,
  defaultInvalidated: false,
  localFilePath: 'E:\\Downloads\\profile.yaml',
  nodes: [
    { id: 'n1', name: '🇭🇰 HK-01', protocol: 'vless', supported: true, error: null },
    { id: 'n2', name: '🇯🇵 JP-01', protocol: 'anytls', supported: true, error: null },
    { id: 'n3', name: '🇺🇸 US-01', protocol: 'hysteria2', supported: true, error: null },
    { id: 'n4', name: 'Broken', protocol: 'unknown', supported: false, error: 'PROXY_UNSUPPORTED_PROTOCOL' },
  ],
  groups: [
    mkGroup('g-auto-hidden', 'Auto Hidden', 'url-test', ['🇭🇰 HK-01', '🇯🇵 JP-01'], true),
    mkGroup('g-fallback', 'Fallback Visible', 'fallback', ['🇭🇰 HK-01', '🇺🇸 US-01'], false),
    mkGroup('g-select-1', '𝑭𝑰𝑵𝑨𝑳', 'select', ['Fallback Visible', '🇭🇰 HK-01'], false),
    mkGroup('g-select-hidden', 'Hidden Select', 'select', ['🇺🇸 US-01'], true),
    mkGroup('g-select-2', '𝑨𝑰-𝑶𝒏𝒍𝒚', 'select', ['🇯🇵 JP-01', '🇺🇸 US-01'], false),
  ],
};

test('safeRandomUuid produces valid RFC4122 v4 UUIDs', () => {
  const id1 = safeRandomUuid();
  const id2 = safeRandomUuid();
  assert.match(id1, UUID_V4_RE);
  assert.match(id2, UUID_V4_RE);
  assert.notEqual(id1, id2);
});

test('FlClash latency thresholds, conversions, and sorting follow expected ordering', () => {
  assert.equal(FLCLASH_GOOD_LATENCY_MS, 600);
  const fast = outcomeToLatencyEntry({ nodeId: 'n1', status: 'ok', latencyMs: 142.4 }, 1000);
  const slow = outcomeToLatencyEntry({ nodeId: 'n2', status: 'ok', latencyMs: 600 }, 1000);
  const timedOut = outcomeToLatencyEntry({ nodeId: 'n3', status: 'timeout' }, 1000);
  const failed = outcomeToLatencyEntry({ nodeId: 'n4', status: 'failed', error: 'PROXY_TLS_FAILED' }, 1000);
  const idle = outcomeToLatencyEntry({ nodeId: 'n5', status: 'cancelled' }, 1000);

  assert.equal(fast.status, 'ok');
  assert.equal(fast.ms, 142);
  assert.equal(getLatencyTone(fast), 'good');
  assert.equal(getLatencyTone(slow), 'slow');
  assert.equal(getLatencyTone(timedOut), 'error');
  assert.equal(getLatencyTone(failed), 'error');
  assert.equal(getLatencyTone(idle), 'idle');

  assert.equal(isLatencyTimedOutOrFailed(timedOut), true);
  assert.equal(isLatencyTimedOutOrFailed(failed), true);
  assert.equal(isLatencyTimedOutOrFailed(fast), false);
  assert.equal(isLatencyEntryFresh(fast, 1000 + 30_000), true);
  assert.equal(isLatencyEntryFresh(fast, 1000 + 70_000), false);

  const ordered = [failed, idle, slow, timedOut, fast].sort(compareLatencyEntries);
  assert.deepEqual(
    ordered.map((entry) => entry.status === 'ok' ? `${entry.ms}ms` : entry.status),
    ['142ms', '600ms', 'idle', 'timeout', 'failed'],
  );

  // Legacy round-trip compatibility
  const legacyOk = latencyEntryToLegacyState(fast);
  assert.deepEqual(legacyOk, { status: 'success', value: { latencyMs: 142, checkedAt: 1000 } });
  const roundTrip = legacyStateToLatencyEntry(legacyOk);
  assert.deepEqual(roundTrip, fast);

  const legacyTimeout = latencyEntryToLegacyState(timedOut);
  assert.equal(legacyTimeout?.status, 'error');
  assert.equal(legacyStateToLatencyEntry(legacyTimeout).status, 'timeout');
});

test('catalogVisibleGroups and catalogSelectors place visible select groups ahead of policy and hidden groups', () => {
  const visible = catalogVisibleGroups(sampleSource);
  assert.deepEqual(
    visible.map((g) => g.id),
    ['g-select-1', 'g-select-2', 'g-fallback'],
  );

  const all = catalogVisibleGroups(sampleSource, true);
  assert.deepEqual(
    all.map((g) => g.id),
    ['g-select-1', 'g-select-2', 'g-fallback', 'g-select-hidden', 'g-auto-hidden'],
  );

  const partitioned = catalogPartitionGroups(sampleSource);
  assert.deepEqual(partitioned.visible.map((g) => g.id), ['g-select-1', 'g-select-2', 'g-fallback']);
  assert.deepEqual(partitioned.hidden.map((g) => g.id), ['g-select-hidden', 'g-auto-hidden']);

  const selectors = catalogSelectors(sampleSource, 'n1', {});
  assert.deepEqual(selectors.map((g) => g.id), ['g-select-1', 'g-select-2', 'g-select-hidden']);
});

test('useProxyLatency streams batch progress, defers sortRevision until completion, and isolates single-node tests', async () => {
  const listenerBox: { current: ((event: { payload: ProxyLatencyProgressEvent }) => void) | null } = { current: null };
  let unlistenCalls = 0;
  const cancelledBatchIds: string[] = [];
  const batchDeferred = deferred<any>();
  const singleDeferred = deferred<any>();
  const batchRequests: Array<{ sourceId: string; batchId: string; nodeIds?: string[]; groupName?: string; concurrency?: number }> = [];
  let capturedBatchId = '';

  const harness = loadHookModule(
    new URL('../components/codex/useProxyLatency.ts', import.meta.url),
    {
      '@tauri-apps/api/event': {
        listen: async (_eventName: string, handler: (event: { payload: ProxyLatencyProgressEvent }) => void) => {
          listenerBox.current = handler;
          return () => {
            unlistenCalls += 1;
            listenerBox.current = null;
          };
        },
      },
      '../../services/codexProxyCatalogService': {
        batchLatencyProxyCatalog: async (req: { sourceId: string; batchId: string; nodeIds?: string[]; groupName?: string; concurrency?: number }) => {
          batchRequests.push(req);
          if (req.nodeIds?.length === 1 && req.concurrency === 1) {
            return singleDeferred.promise;
          }
          capturedBatchId = req.batchId;
          return batchDeferred.promise;
        },
        cancelBatchLatencyProxyCatalog: async (batchId: string) => {
          cancelledBatchIds.push(batchId);
          return true;
        },
        catalogErrorKey: (e: unknown) => `err:${String(e)}`,
        catalogLatencyCandidates: () => ['n1', 'n2', 'n3'],
      },
      '../../services/codexProxyEngineService': {
        preflightCodexProxyEngine: async () => ({ status: 'ready' }),
      },
      '../../utils/codexProxyLatency': await import('./codexProxyLatency'),
    },
    { window: {} },
  );

  let state = harness.render(() => harness.exports.useProxyLatency(sampleSource));
  assert.equal(state.running, false);
  assert.equal(state.sortRevision, 0);

  // Start batch test
  const batchPromise = state.testBatch('src-1', ['n1', 'n2', 'n3']);
  await settlePromises();
  state = harness.flushPending() ?? state;

  assert.equal(state.running, true);
  assert.equal(state.progress.total, 3);
  assert.equal(state.entries.n1.status, 'queued');
  assert.equal(state.entries.n2.status, 'queued');
  assert.equal(state.entries.n3.status, 'queued');
  assert.equal(state.sortRevision, 0, 'sortRevision must not change when batch starts');
  assert.ok(listenerBox.current, 'must subscribe to codex-proxy-latency-progress');

  // Stream partial progress chunk: n1 finishes ok, n2 times out
  listenerBox.current({
    payload: {
      batchId: capturedBatchId,
      sourceId: 'src-1',
      completed: 2,
      total: 3,
      done: false,
      cancelled: false,
      results: [
        { nodeId: 'n1', status: 'ok', latencyMs: 88 },
        { nodeId: 'n2', status: 'timeout' },
      ],
    },
  });
  state = harness.flushPending() ?? state;
  assert.equal(state.running, true);
  assert.equal(state.progress.completed, 2);
  assert.equal(state.entries.n1.status, 'ok');
  assert.equal(state.entries.n1.ms, 88);
  assert.equal(state.entries.n2.status, 'timeout');
  assert.equal(state.entries.n3.status, 'queued');
  assert.equal(state.sortRevision, 0, 'sortRevision must stay frozen during active streaming batch');

  // Single-node test on n2 during active batch uses pooled batchLatencyProxyCatalog without cancelling batch or wiping n1
  const singlePromise = state.testSingleNode('src-1', 'n2');
  await settlePromises();
  state = harness.flushPending() ?? state;
  assert.equal(cancelledBatchIds.length, 0, 'testSingleNode must not cancel active batch');
  assert.equal(state.entries.n2.status, 'testing');
  assert.equal(state.entries.n1.ms, 88, 'other results must remain untouched');
  assert.equal(batchRequests.length, 2);
  assert.deepEqual(Array.from(batchRequests[1].nodeIds ?? []), ['n2']);
  assert.notEqual(batchRequests[1].batchId, capturedBatchId, 'single-node test must use its own isolated batchId');

  singleDeferred.resolve({
    batchId: batchRequests[1].batchId,
    sourceId: 'src-1',
    total: 1,
    completed: 1,
    okCount: 1,
    timeoutCount: 0,
    failedCount: 0,
    cancelled: false,
    results: [{ nodeId: 'n2', status: 'ok', latencyMs: 120, checkedAt: 5000 }],
  });
  const singleEntry: ProxyNodeLatencyEntry = await singlePromise;
  state = harness.flushPending() ?? state;
  assert.equal(singleEntry.status, 'ok');
  assert.equal(singleEntry.ms, 120);
  assert.equal(state.entries.n2.ms, 120);
  assert.equal(state.running, true, 'batch must still be running');
  assert.equal(state.sortRevision, 0, 'single-node completion must not bump sortRevision mid-click');

  // Complete batch
  batchDeferred.resolve({
    batchId: capturedBatchId,
    sourceId: 'src-1',
    total: 3,
    completed: 3,
    okCount: 2,
    timeoutCount: 1,
    failedCount: 0,
    cancelled: false,
    results: [{ nodeId: 'n3', status: 'ok', latencyMs: 210 }],
  });
  await batchPromise;
  await settlePromises();
  state = harness.flushPending() ?? state;
  assert.equal(state.running, false);
  assert.equal(state.progress.completed, 3);
  assert.equal(state.entries.n3.ms, 210);
  assert.equal(state.sortRevision, 1, 'sortRevision increments once when batch completes');
  assert.equal(unlistenCalls, 1);

  harness.unmount();
});

test('useProxyLatency cancelBatch cancels backend batch and resets pending queued nodes to idle', async () => {
  const cancelledBatchIds: string[] = [];
  const batchDeferred = deferred<any>();
  let capturedBatchId = '';

  const harness = loadHookModule(
    new URL('../components/codex/useProxyLatency.ts', import.meta.url),
    {
      '@tauri-apps/api/event': {
        listen: async () => {
          throw new Error('non-tauri preview');
        },
      },
      '../../services/codexProxyCatalogService': {
        batchLatencyProxyCatalog: async (req: { batchId: string }) => {
          capturedBatchId = req.batchId;
          return batchDeferred.promise;
        },
        cancelBatchLatencyProxyCatalog: async (batchId: string) => {
          cancelledBatchIds.push(batchId);
          return true;
        },
        measureProxyLatency: async () => ({ latencyMs: 50, checkedAt: 100 }),
        catalogErrorKey: (e: unknown) => `err:${String(e)}`,
        catalogLatencyCandidates: () => ['n1', 'n2'],
      },
      '../../services/codexProxyEngineService': {
        preflightCodexProxyEngine: async () => ({ status: 'ready' }),
      },
      '../../utils/codexProxyEnginePrerequisite': {
        proxyEnginePrerequisiteKey: () => null,
      },
      '../../utils/codexProxyLatency': await import('./codexProxyLatency'),
    },
    { window: {} },
  );

  let state = harness.render(() => harness.exports.useProxyLatency(sampleSource));
  void state.testBatch('src-1', ['n1', 'n2']);
  await settlePromises();
  state = harness.flushPending() ?? state;
  assert.equal(state.running, true);
  assert.equal(state.entries.n1.status, 'queued');
  assert.equal(state.entries.n2.status, 'queued');

  state.cancelBatch();
  state = harness.flushPending() ?? state;
  assert.equal(state.running, false);
  assert.deepEqual(cancelledBatchIds, [capturedBatchId]);
  assert.equal(state.entries.n1.status, 'idle');
  assert.equal(state.entries.n2.status, 'idle');

  batchDeferred.resolve({
    batchId: capturedBatchId,
    sourceId: 'src-1',
    total: 2,
    completed: 0,
    okCount: 0,
    timeoutCount: 0,
    failedCount: 0,
    cancelled: true,
    results: [],
  });
  await settlePromises();
  harness.unmount();
});

test('codexProxyCatalogService wraps local file preview/import, batch latency, and TUN IPC commands', async () => {
  const calls: Array<{ cmd: string; args: unknown }> = [];
  const svcHarness = loadHookModule(
    new URL('../services/codexProxyCatalogService.ts', import.meta.url),
    {
      '@tauri-apps/api/core': {
        invoke: async (cmd: string, args?: unknown) => {
          calls.push({ cmd, args });
          if (cmd === 'codex_proxy_catalog_import_file') {
            return { catalog: { sources: [sampleSource] }, warnings: ['w1'], skippedCount: 2 };
          }
          if (cmd === 'codex_proxy_tun_diagnostics' || cmd === 'codex_proxy_tun_bypass_set') {
            return {
              tunDetected: true,
              tunAdapters: ['FlClash'],
              activePhysicalNic: { name: 'Ethernet', description: 'Intel', ifIndex: 7, gateway: '192.168.1.1' },
              systemProxy: '127.0.0.1:7890',
              configuredMode: 'auto',
              effectiveMode: 'physical_nic',
              flclashBypassRules: ['PROCESS-NAME,cockpit-tools.exe,DIRECT'],
            };
          }
          if (cmd === 'codex_proxy_catalog_batch_latency_cancel') return true;
          return { structured: true, rows: [], valid: 1, invalid: 0, duplicates: 0 };
        },
      },
      '../utils/codexProxyEnginePrerequisite': await import('./codexProxyEnginePrerequisite'),
    },
  );

  await svcHarness.exports.previewProxyCatalogFile('E:\\Downloads\\profile.yaml');
  const imported = await svcHarness.exports.importProxyCatalog('req-1', 'MyCfg', 'E:\\Downloads\\profile.yaml', 'manual', {
    protocol: 'socks5',
    format: 'auto',
    skipInvalid: true,
    skipDuplicates: true,
    fallbackName: 'List',
    localFilePath: 'E:\\Downloads\\profile.yaml',
    persistPath: true,
  });
  assert.equal(imported.sources.length, 1);
  assert.equal(imported.skippedCount, 2);

  await svcHarness.exports.cancelBatchLatencyProxyCatalog('batch-1');
  const diag = await svcHarness.exports.getProxyTunDiagnostics(true);
  assert.equal(diag.tunDetected, true);
  assert.equal(diag.activePhysicalNic?.name, 'Ethernet');
  await svcHarness.exports.setProxyTunBypassMode('physical_nic');

  assert.deepEqual(
    calls.map((c) => c.cmd),
    [
      'codex_proxy_catalog_preview_file',
      'codex_proxy_catalog_import_file',
      'codex_proxy_catalog_batch_latency_cancel',
      'codex_proxy_tun_diagnostics',
      'codex_proxy_tun_bypass_set',
    ],
  );
  assert.deepEqual(JSON.parse(JSON.stringify(calls[3].args)), { forceRefresh: true });
  assert.deepEqual(JSON.parse(JSON.stringify(calls[4].args)), { mode: 'physical_nic' });
});

test('ProxyTunStatusBanner renders isolated, chain, and quiet TUN states cleanly', async () => {
  const { createElement } = await import('react');
  const { renderToStaticMarkup } = await import('react-dom/server');
  const catalogSvc = await import('../services/codexProxyCatalogService');
  const makeBannerHarness = (diag: any) => loadHookModule(
    new URL('../components/codex/ProxyTunStatusBanner.tsx', import.meta.url),
    {
      'react-i18next': {
        useTranslation: () => ({
          t: (_key: string, fallback?: string | Record<string, unknown>, vars?: Record<string, unknown>) => {
            const template = typeof fallback === 'string' ? fallback : _key;
            const params = typeof fallback === 'object' ? fallback : vars;
            if (!params) return template;
            return template.replace(/\{\{(\w+)\}\}/g, (_, k) => String(params[k] ?? ''));
          },
        }),
      },
      '@tauri-apps/plugin-clipboard-manager': { writeText: async () => {} },
      '../../services/codexProxyCatalogService': {
        ...catalogSvc,
        getProxyTunDiagnostics: async () => diag,
        setProxyTunBypassMode: async (mode: string) => ({ ...diag, configuredMode: mode, effectiveMode: mode }),
      },
    },
    { window: {} },
  );

  // Isolated state
  const h1 = makeBannerHarness({
    tunDetected: true,
    tunAdapters: ['FlClash'],
    activePhysicalNic: { name: 'Wi-Fi', description: 'Intel Wi-Fi', ifIndex: 5, gateway: '192.168.1.1' },
    systemProxy: '127.0.0.1:7890',
    configuredMode: 'auto',
    effectiveMode: 'physical_nic',
    flclashBypassRules: ['PROCESS-NAME,cockpit-tools.exe,DIRECT'],
  });
  h1.render(() => h1.exports.ProxyTunStatusBanner({}));
  await settlePromises();
  const tree1 = h1.flushPending();
  const html1 = renderToStaticMarkup(tree1 ?? createElement('div'));
  assert.match(html1, /is-isolated/);
  assert.match(html1, /Wi-Fi/);
  h1.unmount();

  // Chain mode warning state
  const h2 = makeBannerHarness({
    tunDetected: true,
    tunAdapters: ['FlClash'],
    activePhysicalNic: { name: 'Wi-Fi', description: 'Intel Wi-Fi', ifIndex: 5, gateway: '192.168.1.1' },
    systemProxy: null,
    configuredMode: 'follow_system',
    effectiveMode: 'follow_system',
    flclashBypassRules: ['PROCESS-NAME,cockpit-tools.exe,DIRECT'],
  });
  h2.render(() => h2.exports.ProxyTunStatusBanner({}));
  await settlePromises();
  const tree2 = h2.flushPending();
  const html2 = renderToStaticMarkup(tree2 ?? createElement('div'));
  assert.match(html2, /is-chain/);
  h2.unmount();
});

test('CodexProxyResourceNodes renders FlClash grid, group tabs, region chips, local-file hint, and live progress bar for 150 nodes', async () => {
  const { createElement } = await import('react');
  const { renderToStaticMarkup } = await import('react-dom/server');
  const { createInstance } = await import('i18next');
  const { I18nextProvider } = await import('react-i18next');
  const { CodexProxyResourceNodes } = await import('../components/codex/CodexProxyResourceNodes');
  const en = (await import('../locales/en-US.json')).default;

  const manyNodes = Array.from({ length: 150 }, (_, idx) => ({
    id: `node-${idx}`,
    name: idx % 3 === 0 ? `🇭🇰 HK-${idx}` : idx % 3 === 1 ? `🇯🇵 JP-${idx}` : `🇺🇸 US-${idx}`,
    protocol: idx % 2 === 0 ? 'vless' : 'anytls',
    supported: true,
    error: null,
  }));
  const largeSource: ProxyCatalogSource = {
    ...sampleSource,
    nodes: manyNodes,
    groups: [
      mkGroup('g-sel', '𝑭𝑰𝑵𝑨𝑳', 'select', manyNodes.slice(0, 10).map((n) => n.name), false),
      mkGroup('g-hid', 'Auto-HK', 'url-test', manyNodes.slice(0, 5).map((n) => n.name), true),
    ],
  };

  const i18n = createInstance();
  await i18n.init({ lng: 'en', resources: { en: { translation: en } } });
  const html = renderToStaticMarkup(
    createElement(
      I18nextProvider,
      { i18n },
      createElement(CodexProxyResourceNodes, {
        source: largeSource,
        itemId: 'node-0',
        busy: false,
        onChoose: () => {},
        latency: {
          results: {},
          entries: {
            'node-0': { status: 'ok', ms: 120, error: null, updatedAt: 1000 },
            'node-1': { status: 'ok', ms: 780, error: null, updatedAt: 1000 },
            'node-2': { status: 'timeout', ms: null, error: 'PROXY_PROBE_TIMEOUT', updatedAt: 1000 },
          },
          progress: { running: true, batchId: 'b1', sourceId: 'src-1', completed: 42, total: 150 },
          sortRevision: 0,
          running: true,
          total: 150,
          completed: 42,
          errorKey: '',
          measure: () => {},
          cancel: () => {},
        },
      }),
    ),
  );

  assert.match(html, /profile\.yaml/);
  assert.match(html, /𝑭𝑰𝑵𝑨𝑳/);
  assert.match(html, /42 \/ 150/);
  assert.match(html, /is-good/);
  assert.match(html, /is-slow/);
  assert.match(html, /is-error/);
  assert.match(html, /120 ms/);
  assert.match(html, /780 ms/);
  assert.match(html, /codex-resource-nodes-more/);
});

test('useProxyLatency testSingleNode uses warm batchLatencyProxyCatalog with resolved groupName and ignores stale overlaps', async () => {
  const singleDeferred = deferred<any>();
  const batchDeferred = deferred<any>();
  const batchCalls: Array<{ sourceId: string; nodeIds?: string[]; groupName?: string; concurrency?: number }> = [];

  const harness = loadHookModule(
    new URL('../components/codex/useProxyLatency.ts', import.meta.url),
    {
      '@tauri-apps/api/event': {
        listen: async () => () => {},
      },
      '../../services/codexProxyCatalogService': {
        batchLatencyProxyCatalog: async (req: { sourceId: string; batchId: string; nodeIds?: string[]; groupName?: string; concurrency?: number }) => {
          batchCalls.push({
            sourceId: req.sourceId,
            nodeIds: req.nodeIds,
            groupName: req.groupName,
            concurrency: req.concurrency,
          });
          if (batchCalls.length === 1) return singleDeferred.promise;
          return batchDeferred.promise;
        },
        cancelBatchLatencyProxyCatalog: async () => true,
        catalogErrorKey: (e: unknown) => `err:${String(e)}`,
        catalogLatencyCandidates: () => ['n1', 'n2'],
      },
      '../../services/codexProxyEngineService': {
        preflightCodexProxyEngine: async () => ({ status: 'ready' }),
      },
      '../../utils/codexProxyLatency': await import('./codexProxyLatency'),
    },
    { window: {} },
  );

  let state = harness.render(() => harness.exports.useProxyLatency(sampleSource));
  const pending = state.testSingleNode('src-1', 'n1', { groupId: 'g-select-1' });
  await settlePromises();
  state = harness.flushPending() ?? state;

  assert.equal(state.entries.n1?.status, 'testing', 'entries.n1 must show testing immediately');
  assert.equal(state.results.n1?.status, 'running', 'results.n1 must show running immediately');
  assert.equal(state.running, false, 'single-node test must not set batch running=true');
  assert.deepEqual(JSON.parse(JSON.stringify(batchCalls)), [
    { sourceId: 'src-1', nodeIds: ['n1'], groupName: '𝑭𝑰𝑵𝑨𝑳', concurrency: 1 },
  ]);

  // Starting a batch while single-node is still in flight supersedes the earlier single-node check.
  const batchPromise = state.testBatch('src-1', ['n1', 'n2'], '𝑭𝑰𝑵𝑨𝑳');
  await settlePromises();
  state = harness.flushPending() ?? state;

  batchDeferred.resolve({
    batchId: 'b-new',
    sourceId: 'src-1',
    total: 2,
    completed: 2,
    okCount: 2,
    timeoutCount: 0,
    failedCount: 0,
    cancelled: false,
    results: [
      { nodeId: 'n1', status: 'ok', latencyMs: 63, checkedAt: 9000 },
      { nodeId: 'n2', status: 'ok', latencyMs: 118, checkedAt: 9000 },
    ],
  });
  await batchPromise;
  await settlePromises();
  state = harness.flushPending() ?? state;

  // Late failure from the superseded single-node call must NOT overwrite the newer batch result.
  singleDeferred.reject(new Error('PROXY_PROBE_FAILED'));
  const late = await pending;
  await settlePromises();
  state = harness.flushPending() ?? state;

  assert.equal(late, null);
  assert.equal(state.entries.n1?.status, 'ok');
  assert.equal(state.entries.n1?.ms, 63);
  assert.deepEqual(state.results.n1, { status: 'success', value: { latencyMs: 63, checkedAt: 9000 } });
  harness.unmount();
});

test('catalogErrorKey and proxyErrorKey map local-file, storage, Fake-IP, and probe errors cleanly', async () => {
  const { catalogErrorKey } = await import('../services/codexProxyCatalogService');
  const { proxyErrorKey } = await import('../services/codexAccountProxyService');

  assert.equal(catalogErrorKey('CATALOG_FILE_NOT_FOUND'), 'codexProxy.errorFileNotFound');
  assert.equal(catalogErrorKey('CATALOG_FILE_READ'), 'codexProxy.errorFileRead');
  assert.equal(catalogErrorKey('CATALOG_STORAGE'), 'codexProxy.errorStorage');
  assert.equal(catalogErrorKey('PROXY_FAKE_IP_BLOCKED'), 'codexProxy.errorFakeIpBlocked');
  assert.equal(catalogErrorKey('PROXY_CONNECT_FAILED'), 'codexProxy.errorConnectFailed');
  assert.equal(catalogErrorKey('PROXY_RESOURCE_SELECTION_REQUIRED'), 'codexProxy.errorSelectionRequired');
  assert.equal(catalogErrorKey('SUBSCRIPTION_ITEM_LIMIT_TRUNCATED'), 'codexProxy.warningItemLimitTruncated');
  assert.equal(catalogErrorKey('PROXY_PROBE_RESPONSE'), 'codex.proxy.probeFailed');

  assert.equal(proxyErrorKey('PROXY_FAKE_IP_BLOCKED'), 'codexProxy.errorFakeIpBlocked');
  assert.equal(proxyErrorKey('PROXY_CONNECT_FAILED'), 'codexProxy.errorConnectFailed');
  assert.equal(proxyErrorKey('CATALOG_STORAGE'), 'codexProxy.errorStorage');
});

test('defaultProxySelections handles native Clash profiles with empty or stale select groups without blocking probe/save', async () => {
  const { defaultProxySelections } = await import('./codexProxySelection');
  const nativeSource: ProxyCatalogSource = {
    ...sampleSource,
    nativeProfile: true,
    groups: [
      mkGroup('g-main', '良心云', 'select', ['🇭🇰 HK-01', '🇯🇵 JP-01'], false),
      { ...mkGroup('g-stale', 'StaleSel', 'select', ['🇯🇵 JP-01'], false), nativeSelection: 'Removed Node' },
      mkGroup('g-empty', 'EmptyFilter', 'select', [], true),
    ],
  };

  assert.deepEqual(defaultProxySelections(nativeSource, 'n1', {}), {
    'g-main': '🇭🇰 HK-01',
    'g-stale': '🇯🇵 JP-01',
  });
  assert.equal(
    defaultProxySelections(nativeSource, 'n1', { 'g-main': 'NonExistent' }),
    null,
    'explicit invalid member must still be rejected',
  );
});

test('CodexProxyResourceForm local file tab uses Choose File label instead of Choose Folder', async () => {
  const { renderToStaticMarkup } = await import('react-dom/server');
  const zh = (await import('../locales/zh-CN.json')).default as Record<string, any>;
  const lookup = (key: string, fallback?: string) => {
    const val = key.split('.').reduce<any>((acc, part) => (acc && typeof acc === 'object' ? acc[part] : undefined), zh);
    return typeof val === 'string' ? val : (fallback ?? key);
  };

  const formHarness = loadHookModule(
    new URL('../components/codex/CodexProxyResourceForm.tsx', import.meta.url),
    {
      'react-dom': { createPortal: (tree: unknown) => tree },
      'react-i18next': { useTranslation: () => ({ t: lookup }) },
      '@tauri-apps/plugin-dialog': { open: async () => null },
      '@tauri-apps/api/webview': { getCurrentWebview: () => ({ onDragDropEvent: async () => () => {} }) },
      '../../hooks/useDurableUiSetting': { useDurableUiSetting: () => 'socks5' },
      '../../utils/durableUiSettings': { previewDurableUiSetting: () => {} },
      '../../hooks/useModalFocusTrap': { useModalFocusTrap: () => {} },
      '../../hooks/useModalScrollLock': { useModalScrollLock: () => {} },
      '../../hooks/useEscClose': { useEscCloseTopmost: () => {} },
      '../SingleSelectDropdown': { SingleSelectDropdown: () => null },
      '../../services/codexProxyCatalogService': await import('../services/codexProxyCatalogService'),
    },
    { window: {}, document: { body: {} } },
  );

  // Switch to Local File tab and render markup with zh-CN translations
  formHarness.render(() =>
    formHarness.exports.CodexProxyResourceForm({
      busy: false,
      error: '',
      onSubmit: () => {},
      onClose: () => {},
      onEdit: () => {},
    }),
  );
  const findElements = (node: any): any[] => {
    if (!node || typeof node !== 'object') return [];
    if (Array.isArray(node)) return node.flatMap(findElements);
    return [node, ...findElements(node.props?.children)];
  };
  const initialTree = findElements(formHarness.flush());
  const tabs = initialTree.filter((el) => el.type === 'button' && el.props?.role === 'tab');
  assert.equal(tabs.length, 3);
  tabs[1].props.onClick(); // switch to 'file' tab
  const fileTree = formHarness.flush();
  const html = renderToStaticMarkup(fileTree);

  // File path browse button says 选择文件 while Resource Directory keeps 选择目录
  assert.match(html, /文件路径/);
  assert.match(html, /选择文件/);
  assert.match(html, /资源目录/);
  assert.match(html, /选择目录/);
  formHarness.unmount();
});

