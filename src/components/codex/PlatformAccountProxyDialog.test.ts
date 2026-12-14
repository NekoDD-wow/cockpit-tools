import assert from 'node:assert/strict';
import test from 'node:test';
import { deferred, loadHookModule, settlePromises } from '../../../tests/helpers/reactHookHarness';
import type { AntigravityProxyView } from '../../services/antigravityProxyService';
import type { ProxyCatalog } from '../../services/codexProxyCatalogService';

const emptyCatalog: ProxyCatalog = { sources: [] };
const sampleCatalog: ProxyCatalog = {
  sources: [{
    id: 'source-1', name: 'Airport', kind: 'subscription', revision: '1', updatedAt: 0, lastAttemptAt: null,
    autoUpdate: false, error: null, default: null, defaultInvalidated: false, groups: [],
    nodes: [{ id: 'node-hk', name: 'HK 01', protocol: 'vless', supported: true, error: null }],
  }],
};
const saved = { legacyBound: true } as AntigravityProxyView;
const cleared = { legacyBound: false } as AntigravityProxyView;

function makeDialog(getCatalog: () => Promise<ProxyCatalog>, options: { latencyRunning?: boolean; view?: AntigravityProxyView } = {}) {
  const calls: string[] = [];
  const latencySources: Array<string | undefined> = [];
  let latencyCancelled = 0;
  const harness = loadHookModule(new URL('./PlatformAccountProxyDialog.tsx', import.meta.url), {
    'react-i18next': { useTranslation: () => ({ t: (key: string) => key }) },
    '../codex/CodexProxyResources': { CodexProxyResources: 'proxy-resources' },
    './ProxySelectorDrawer': { ProxySelectorDrawer: 'proxy-selector-drawer' },
    '../../services/codexProxyCatalogService': {
      getProxyCatalog: getCatalog,
      catalogErrorKey: () => 'common.error',
      cancelProxyCatalog: async () => {},
      probeProxyCatalog: async () => ({ protocol: 'vless', ip: '1.2.3.4', latencyMs: 50, checkedAt: 0 }),
    },
    '../codex/useProxyLatency': {
      useProxyLatency: (src: { id?: string } | undefined) => {
        latencySources.push(src?.id);
        return {
          results: {},
          running: Boolean(options.latencyRunning),
          total: options.latencyRunning ? 100 : 0,
          completed: options.latencyRunning ? 20 : 0,
          errorKey: '',
          measure() {},
          cancel() { latencyCancelled += 1; },
        };
      },
    },
  });
  const props = {
    accountId: 'account-1',
    accountName: 'Test account',
    api: {
      get: async () => { calls.push('get'); return options.view ?? saved; },
      clear: async (id: string) => { calls.push(`clear:${id}`); return cleared; },
      bind: async (...args: unknown[]) => {
        calls.push(`bind:${args[0]}:${args[1]}:${args[2]}`);
        return { accountId: 'account-1', binding: { protocol: 'vless', sourceId: 'source-1', itemId: 'node-hk', name: 'HK 01' }, error: null, legacyBound: false } as AntigravityProxyView;
      },
    },
    onSaved() {},
    onClose() { calls.push('close'); },
  };
  harness.render(() => harness.exports.PlatformAccountProxyDialog(props));
  const drawer = () => harness.flush();
  return { calls, harness, drawer, latencyCancelled: () => latencyCancelled, latencySources };
}

for (const outcome of ['pending', 'failed'] as const) {
  test(`a ${outcome} proxy catalog still allows clearing an account binding`, async () => {
    const catalog = deferred<ProxyCatalog>();
    const { calls, harness, drawer } = makeDialog(() => catalog.promise);
    if (outcome === 'failed') catalog.reject(new Error('catalog unavailable'));
    await settlePromises();
    const first = drawer();
    assert.equal(first.type, 'proxy-selector-drawer');
    assert.equal(first.props.modes.length, 2);
    assert.equal(first.props.modes[0].disabled, false);
    first.props.onModeChange('follow');
    const updated = drawer();
    assert.equal(updated.props.canSave, true);
    updated.props.onSave();
    await settlePromises();
    assert.deepEqual(calls, ['get', 'clear:account-1', 'close']);
    if (outcome === 'pending') catalog.resolve(emptyCatalog);
    harness.unmount();
  });
}

test('retrying the catalog keeps the loaded binding and the chosen mode', async (t) => {
  const retry = deferred<ProxyCatalog>();
  let reads = 0;
  const { calls, harness, drawer } = makeDialog(() => {
    reads += 1;
    return reads === 1 ? Promise.reject(new Error('catalog unavailable')) : retry.promise;
  });
  t.after(harness.unmount);
  await settlePromises();
  const initial = drawer();
  assert.ok(initial.props.catalogError);
  initial.props.onRetryCatalog();
  drawer().props.onModeChange('follow');
  retry.resolve(emptyCatalog);
  await settlePromises();
  assert.equal(drawer().props.activeMode, 'follow');
  assert.equal(reads, 2);
  assert.deepEqual(calls, ['get']);
});

test('non-blocking Save stays enabled while latency tests are running and cancels latency on submit', async () => {
  const { calls, harness, drawer, latencyCancelled } = makeDialog(() => Promise.resolve(sampleCatalog), { latencyRunning: true });
  await settlePromises();
  const first = drawer();
  first.props.onSourceChange('source-1');
  drawer().props.onSelectItem('node-hk', '', {});
  const ready = drawer();
  assert.equal(ready.props.canSave, true, 'Save must NOT be disabled while latency.running is true');
  ready.props.onSave();
  await settlePromises();
  assert.ok(latencyCancelled() >= 1);
  assert.deepEqual(calls, ['get', 'bind:account-1:source-1:node-hk', 'close']);
  harness.unmount();
});

test('instant apply persists immediately without closing the drawer', async () => {
  const { calls, harness, drawer } = makeDialog(() => Promise.resolve(sampleCatalog));
  await settlePromises();
  drawer().props.onSourceChange('source-1');
  drawer().props.onSelectItem('node-hk', '', {}, { instant: true });
  await settlePromises();
  assert.deepEqual(calls, ['get', 'bind:account-1:source-1:node-hk']);
  harness.unmount();
});

test('stale binding falls back to first inspectable source for useProxyLatency so first click never wipes latency cache', async () => {
  const staleView = {
    accountId: 'account-1',
    binding: { protocol: 'vless', sourceId: 'deleted-source', itemId: 'missing-node', name: 'Old' },
    error: 'CATALOG_NOT_FOUND',
    legacyBound: false,
  } as AntigravityProxyView;
  const { harness, drawer, latencySources } = makeDialog(() => Promise.resolve(sampleCatalog), { view: staleView });
  await settlePromises();
  drawer();
  const afterLoadSource = latencySources[latencySources.length - 1];
  assert.equal(afterLoadSource, 'source-1', 'useProxyLatency should already bind to fallback sources[0] on stale binding');
  drawer().props.onSelectItem('node-hk', '', {});
  drawer();
  const afterClickSource = latencySources[latencySources.length - 1];
  assert.equal(afterClickSource, 'source-1', 'first node click must keep the same source identity for useProxyLatency');
  harness.unmount();
});
