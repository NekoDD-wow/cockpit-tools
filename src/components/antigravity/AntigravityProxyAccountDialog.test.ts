import assert from 'node:assert/strict';
import test from 'node:test';
import { deferred, loadHookModule, settlePromises } from '../../../tests/helpers/reactHookHarness';
import { restoreExitChoice, sameExitChoice } from '../../utils/codexProxyDraft';
import { defaultProxySelections, sourceDefaultDraft } from '../../utils/codexProxySelection';
import type { AntigravityProxyView } from '../../services/antigravityProxyService';
import type { ProxyCatalog } from '../../services/codexProxyCatalogService';
import { emptyProxyForm, proxyFormUrl } from '../../utils/codexProxyPresentation';
import { buildNodeOccupancyMap } from '../codex/ProxySelectorDrawer';

function elements(value: any): any[] {
  if (Array.isArray(value)) return value.flatMap(elements);
  return value?.props ? [value, ...elements(value.props.children)] : [];
}

const catalog: ProxyCatalog = {
  sources: [{
    id: 'source', name: 'Shared', kind: 'manual', revision: '1', updatedAt: 0,
    lastAttemptAt: null, autoUpdate: false, error: null, default: null, defaultInvalidated: false,
    groups: [], nodes: [{ id: 'node', name: 'Hong Kong', protocol: 'http', supported: true, error: null }],
  }],
};
const saved = (accountId = 'a'): AntigravityProxyView => ({
  accountId, binding: null, error: null, legacyBound: false, disabled: false, direct: false, legacy: null,
});

function setup(options: {
  read?: Promise<AntigravityProxyView>;
  catalog?: ProxyCatalog;
  catalogRequest?: Promise<ProxyCatalog>;
  bind?: Promise<AntigravityProxyView>;
  latencyRunning?: boolean;
} = {}) {
  const noop = () => {};
  const accepted: AntigravityProxyView[] = [];
  const accept = (view: AntigravityProxyView) => accepted.push(view);
  const writes: unknown[][] = [];
  let closed = 0;
  const t = (key: string) => key;
  const imports: Record<string, unknown> = {
    'react-i18next': { useTranslation: () => ({ t }) },
    '../../services/antigravityProxyService': {
      antigravityProxyApi: {
        get: () => options.read ?? Promise.resolve(saved()),
        bind: (...args: unknown[]) => { writes.push(args); return options.bind ?? Promise.resolve(saved()); },
        clear: (...args: unknown[]) => { writes.push(['clear', ...args]); return Promise.resolve(saved()); },
        bindDirect: (...args: unknown[]) => { writes.push(['direct', ...args]); return Promise.resolve(saved()); },
        setMode: (...args: unknown[]) => { writes.push(['mode', ...args]); return Promise.resolve(saved()); },
      },
    },
    '../../stores/useAntigravityProxyStore': {
      useAntigravityProxyStore: Object.assign(
        (selector: any) => selector({ accept, views: {} }),
        { getState: () => ({ reload: async () => {} }) },
      ),
    },
    '../../services/codexProxyCatalogService': {
      getProxyCatalog: async () => options.catalogRequest ?? options.catalog ?? catalog,
      catalogErrorKey: () => 'safe-error',
      cancelProxyCatalog: async () => {},
    },
    '../../utils/codexProxyDraft': { restoreExitChoice, sameExitChoice },
    '../../utils/codexProxySelection': { defaultProxySelections, sourceDefaultDraft },
    '../../utils/codexProxyPickerModel': { proxySourceInspectable: () => true },
    '../../utils/codexProxyPresentation': { emptyProxyForm, proxySummary: () => 'Saved node', proxyFormUrl },
    '../codex/useProxyLatency': {
      useProxyLatency: () => ({
        results: {},
        running: Boolean(options.latencyRunning),
        total: options.latencyRunning ? 50 : 0,
        completed: options.latencyRunning ? 10 : 0,
        errorKey: '',
        measure: noop,
        cancel: noop,
      }),
    },
    '../codex/useCodexProxyExitEditor': { useCodexProxyAccountName: () => () => 'Account' },
    '../codex/ProxySelectorDrawer': {
      ProxySelectorDrawer: 'ProxySelectorDrawer',
      buildNodeOccupancyMap,
      useProxyNodeOccupancy: () => undefined,
    },
    '../SingleSelectDropdown': { SingleSelectDropdown: 'SingleSelectDropdown' },
    '../codex/CodexProxyResources': { CodexProxyResources: 'CodexProxyResources' },
  };
  const h = loadHookModule(new URL('./AntigravityProxyAccountDialog.tsx', import.meta.url), imports);
  h.render(() => h.exports.AntigravityProxyAccountDialog({ account: { id: 'a', email: 'a@example.invalid' }, onClose: () => closed++ }));
  const drawer = () => h.flush();
  const bannerTree = () => elements(drawer().props.banner);
  const bodyTree = () => elements(drawer().props.customBody);
  return {
    h, drawer, bannerTree, bodyTree, writes, accepted, closed: () => closed,
    setMode: (mode: string) => { drawer().props.onModeChange(mode); h.flush(); },
    selectNode: (id: string, groupId = '') => { drawer().props.onSelectItem(id, groupId, {}); h.flush(); },
    canSave: () => drawer().props.canSave,
    save: () => drawer().props.onSave?.(),
  };
}

test('independent mode uses ProxySelectorDrawer; choosing is only a draft until Save', async () => {
  const d = setup(); await settlePromises(); d.h.flush();
  d.setMode('independent');
  assert.equal(d.drawer().type, 'ProxySelectorDrawer');
  assert.equal(d.drawer().props.customBody, undefined);
  d.selectNode('node', '');
  assert.equal(d.writes.length, 0);
  assert.equal(d.canSave(), true);
  await d.save(); await settlePromises();
  assert.deepEqual(d.writes[0], ['a', 'source', 'node', {}, '']);
  assert.equal(d.closed(), 1); d.h.unmount();
});

test('empty shared catalog leads to the existing resource manager, not a URL input', async () => {
  const d = setup({ catalog: { sources: [] } }); await settlePromises(); d.h.flush();
  d.setMode('independent');
  assert.equal(d.drawer().props.sources.length, 0);
  d.drawer().props.onGoResources(); d.h.flush();
  assert.ok(d.bodyTree().some((node) => node.type === 'CodexProxyResources'));
  assert.equal(d.bodyTree().some((node) => node.type === 'input'), false);
  d.h.unmount();
});

test('a read completing after unmount cannot publish to the account cache', async () => {
  const read = deferred<AntigravityProxyView>(); const d = setup({ read: read.promise }); d.h.unmount();
  read.resolve(saved()); await settlePromises(); assert.equal(d.accepted.length, 0);
});

test('explicitly reselecting the saved node can refresh its frozen snapshot', async () => {
  const existing = { ...saved(), binding: { protocol: 'http', sourceId: 'source', itemId: 'node', name: 'Hong Kong' } };
  const d = setup({ read: Promise.resolve(existing) }); await settlePromises(); d.h.flush();
  assert.equal(d.canSave(), false);
  d.selectNode('node', '');
  assert.equal(d.canSave(), true);
  d.save(); await settlePromises();
  assert.equal(d.writes.length, 1); d.h.unmount();
});

test('following Settings clears only the Antigravity account binding', async () => {
  const d = setup({ read: Promise.resolve({ ...saved(), legacyBound: true }) }); await settlePromises(); d.h.flush();
  d.setMode('follow'); d.save(); await settlePromises();
  assert.deepEqual(d.writes, [['clear', 'a']]); d.h.unmount();
});

test('double Save submits once; failure preserves the selected draft and sanitizes errors', async () => {
  const result = deferred<AntigravityProxyView>(); const d = setup({ bind: result.promise });
  await settlePromises(); d.h.flush(); d.setMode('independent'); d.selectNode('node', '');
  const save = d.drawer().props.onSave; save(); save();
  assert.equal(d.writes.length, 1);
  result.reject(new Error('http://user:password@secret.invalid')); await settlePromises();
  assert.equal(d.drawer().props.itemId, 'node');
  assert.equal(d.closed(), 0);
  assert.equal(d.drawer().props.errorMessage, 'safe-error');
  d.h.unmount();
});

test('direct mode saves an authenticated address without requiring the engine', async () => {
  const d = setup(); await settlePromises(); d.h.flush();
  d.setMode('independent');
  const directTab = d.bannerTree().find((node) => node.type === 'button' && node.props.role === 'tab'
    && node.props.children === 'antigravity.proxy.sourceDirect');
  assert.ok(directTab); directTab.props.onClick(); d.h.flush();
  const inputs = () => d.bodyTree().filter((node) => node.type === 'input');
  assert.equal(inputs().length, 4);
  inputs()[0].props.onChange({ target: { value: '127.0.0.1' } }); d.h.flush();
  inputs()[1].props.onChange({ target: { value: '8080' } }); d.h.flush();
  inputs()[2].props.onChange({ target: { value: 'fixture' } }); d.h.flush();
  inputs()[3].props.onChange({ target: { value: 'p@ss word' } }); d.h.flush();
  assert.equal(d.canSave(), true);
  d.save(); await settlePromises();
  assert.deepEqual(d.writes[0], ['direct', 'a', 'http://fixture:p%40ss%20word@127.0.0.1:8080', false]);
  assert.equal(d.closed(), 1); d.h.unmount();
});

test('explicit no-proxy mode writes a tombstone distinct from following Settings', async () => {
  const d = setup(); await settlePromises(); d.h.flush();
  assert.equal(d.drawer().props.modes.length, 3);
  d.setMode('disabled');
  assert.equal(d.canSave(), true);
  d.save(); await settlePromises();
  assert.deepEqual(d.writes[0], ['mode', 'a', true]);
  d.h.unmount();
});

test('a saved direct binding never re-exposes credentials; blank fields keep the saved ones', async () => {
  const existing: AntigravityProxyView = {
    ...saved(), direct: true,
    binding: { protocol: 'SOCKS5', server: '127.0.0.1', port: 1080, hasAuth: true },
  };
  const d = setup({ read: Promise.resolve(existing) }); await settlePromises(); d.h.flush();
  assert.equal(d.canSave(), false);
  const inputs = () => d.bodyTree().filter((node) => node.type === 'input');
  assert.equal(inputs()[0].props.value, '127.0.0.1');
  assert.equal(inputs()[1].props.value, '1080');
  assert.equal(inputs()[2].props.value, '');
  assert.equal(inputs()[3].props.value, '');
  inputs()[1].props.onChange({ target: { value: '1081' } }); d.h.flush();
  assert.equal(d.canSave(), true);
  d.save(); await settlePromises();
  assert.deepEqual(d.writes[0], ['direct', 'a', 'socks5://127.0.0.1:1081', true]);
  d.h.unmount();
});

test('a username without password reuses the saved password; a lone password is rejected', async () => {
  const existing: AntigravityProxyView = {
    ...saved(), direct: true,
    binding: { protocol: 'HTTP', server: 'proxy.invalid', port: 3128, hasAuth: true },
  };
  const d = setup({ read: Promise.resolve(existing) }); await settlePromises(); d.h.flush();
  const inputs = () => d.bodyTree().filter((node) => node.type === 'input');
  inputs()[3].props.onChange({ target: { value: 'only-password' } }); d.h.flush();
  assert.equal(d.canSave(), false);
  assert.ok(d.bodyTree().some((node) => node.props.role === 'alert' && node.props.children === 'antigravity.proxy.directAuthRequired'));
  inputs()[3].props.onChange({ target: { value: '' } }); d.h.flush();
  inputs()[2].props.onChange({ target: { value: 'new-user' } }); d.h.flush();
  d.save(); await settlePromises();
  assert.deepEqual(d.writes[0], ['direct', 'a', 'http://new-user:@proxy.invalid:3128', true]);
  d.h.unmount();
});

test('migrating an unauthenticated legacy URL can be saved without edits', async () => {
  const legacy: AntigravityProxyView = {
    ...saved(), legacyBound: true,
    legacy: { protocol: 'HTTP', server: '10.0.0.2', port: 8080, hasAuth: false },
  };
  const d = setup({ read: Promise.resolve(legacy) }); await settlePromises(); d.h.flush();
  const migrate = d.bannerTree().find((node) => node.type === 'button' && node.props.children === 'antigravity.proxy.legacyMigrate');
  assert.ok(migrate); migrate.props.onClick(); d.h.flush();
  assert.equal(d.canSave(), true);
  d.save(); await settlePromises();
  assert.deepEqual(d.writes[0], ['direct', 'a', 'http://10.0.0.2:8080', false]);
  d.h.unmount();
});

test('password visibility toggles without leaving the form', async () => {
  const d = setup(); await settlePromises(); d.h.flush();
  d.setMode('independent');
  d.bannerTree().find((node) => node.type === 'button' && node.props.role === 'tab' && node.props.children === 'antigravity.proxy.sourceDirect').props.onClick();
  d.h.flush();
  const password = () => d.bodyTree().filter((node) => node.type === 'input')[3];
  const toggle = () => d.bodyTree().find((node) => node.type === 'button' && node.props['aria-pressed'] !== undefined);
  assert.equal(password().props.type, 'password');
  assert.equal(toggle().props['aria-label'], 'antigravity.proxy.showPassword');
  toggle().props.onClick(); d.h.flush();
  assert.equal(password().props.type, 'text');
  assert.equal(toggle().props['aria-label'], 'antigravity.proxy.hidePassword');
  d.h.unmount();
});

test('entry failures map to a dedicated message instead of a raw code', async () => {
  const failing = deferred<AntigravityProxyView>();
  const d = setup({ bind: failing.promise }); await settlePromises(); d.h.flush();
  d.setMode('independent'); d.selectNode('node', '');
  d.save();
  failing.reject('ANTIGRAVITY_PROXY_ENTRY_UNAVAILABLE'); await settlePromises(); d.h.flush();
  assert.equal(d.drawer().props.errorMessage, 'antigravity.proxy.entryUnavailable');
  d.h.unmount();
});

test('changing host disables credential reuse and Clear drops saved credentials on the same host', async () => {
  const existing: AntigravityProxyView = {
    ...saved(), direct: true,
    binding: { protocol: 'HTTP', server: '127.0.0.1', port: 8080, hasAuth: true },
  };
  const first = setup({ read: Promise.resolve(existing) }); await settlePromises(); first.h.flush();
  const inputs = () => first.bodyTree().filter((node) => node.type === 'input');
  inputs()[0].props.onChange({ target: { value: 'other.invalid' } }); first.h.flush();
  first.save(); await settlePromises();
  assert.deepEqual(first.writes[0], ['direct', 'a', 'http://other.invalid:8080', false]);
  first.h.unmount();

  const second = setup({ read: Promise.resolve(existing) }); await settlePromises(); second.h.flush();
  const clearBtn = second.bodyTree().find((node) => node.type === 'button' && node.props.children === 'common.clear');
  assert.ok(clearBtn);
  clearBtn.props.onClick(); second.h.flush();
  assert.equal(second.canSave(), true);
  second.save(); await settlePromises();
  assert.deepEqual(second.writes[0], ['direct', 'a', 'http://127.0.0.1:8080', false]);
  second.h.unmount();
});

test('a failed catalog request leaves account proxy recovery available', async () => {
  const catalogRequest = deferred<ProxyCatalog>();
  const d = setup({ read: Promise.resolve({ ...saved(), legacyBound: true }), catalogRequest: catalogRequest.promise });
  await settlePromises(); d.h.flush();
  catalogRequest.reject(new Error('catalog unavailable')); await settlePromises();
  d.setMode('follow');
  assert.equal(d.canSave(), true);
  d.save(); await settlePromises();
  assert.deepEqual(d.writes, [['clear', 'a']]);
  d.h.unmount();
});

test('non-blocking Save stays enabled while latency tests are running', async () => {
  const d = setup({ latencyRunning: true });
  await settlePromises(); d.h.flush();
  d.setMode('independent');
  d.selectNode('node', '');
  assert.equal(d.canSave(), true, 'Save must stay enabled during active latency checks');
  await d.save(); await settlePromises();
  assert.deepEqual(d.writes[0], ['a', 'source', 'node', {}, '']);
  assert.equal(d.closed(), 1);
  d.h.unmount();
});
