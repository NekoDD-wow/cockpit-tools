import assert from 'node:assert/strict';
import test from 'node:test';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { createInstance } from 'i18next';
import { I18nextProvider } from 'react-i18next';
import { loadHookModule } from '../../../tests/helpers/reactHookHarness';
import {
  buildNodeOccupancyMap,
  buildOneToOneDistribution,
  drawerLatencyTone,
  filterAndSortDrawerNodes,
  getNodeOccupants,
  matchRegionFilter,
  partitionDrawerGroups,
  ProxySelectorDrawer,
  resolveDrawerGroupNodes,
  type DrawerLatencyController,
  type ProxySelectorDrawerProps,
} from './ProxySelectorDrawer';
import * as catalogService from '../../services/codexProxyCatalogService';
import * as pickerModel from '../../utils/codexProxyPickerModel';
import type { ProxyCatalogGroup, ProxyCatalogNode, ProxyCatalogSource } from '../../services/codexProxyCatalogService';
import type { LatencyState } from '../../utils/codexProxyLatency';
import en from '../../locales/en-US.json';

function elements(tree: any): any[] {
  if (!tree || typeof tree !== 'object') return [];
  if (Array.isArray(tree)) return tree.flatMap(elements);
  return [tree, ...elements(tree.props?.children)];
}

const makeNode = (id: string, name: string, protocol = 'vless', extra: Partial<ProxyCatalogNode> = {}): ProxyCatalogNode => ({
  id, name, protocol, supported: true, error: null, ...extra,
});

const makeGroup = (id: string, name: string, kind: string, members: string[], extra: Partial<ProxyCatalogGroup> = {}): ProxyCatalogGroup => ({
  id, name, kind, members, supported: true, error: null, ...extra,
});

const sampleNodes: ProxyCatalogNode[] = [
  makeNode('hk-1', '🇭🇰 香港 IEPL 01', 'vless', { udp: true }),
  makeNode('hk-2', '香港 02 AnyTLS', 'anytls'),
  makeNode('jp-1', '🇯🇵 日本 东京 01', 'hysteria2', { udp: true }),
  makeNode('us-1', '🇺🇸 美国 洛杉矶 01', 'trojan'),
  makeNode('sg-1', '🇸🇬 新加坡 01', 'vmess'),
  makeNode('tw-1', '🇹🇼 台湾 台北 01', 'vless'),
  makeNode('kr-1', '🇰🇷 韩国 首尔 01', 'vless'),
  makeNode('gb-1', '🇬🇧 UK London 01', 'ss'),
  makeNode('de-1', '🇩🇪 DE Frankfurt 01', 'vless'),
  makeNode('bad-1', 'Unsupported Node', 'snell', { supported: false, error: 'PROXY_UNSUPPORTED_OPTION' }),
];

const sampleSource: ProxyCatalogSource = {
  id: 'src-1',
  name: 'Global Config',
  kind: 'subscription',
  localFilePath: 'E:\\Downloads\\全局配置.yaml',
  revision: 'rev-1',
  updatedAt: 0,
  lastAttemptAt: null,
  autoUpdate: false,
  error: null,
  default: null,
  defaultInvalidated: false,
  nodes: sampleNodes,
  groups: [
    makeGroup('g-auto-hk', '𝑨𝒖𝒕𝒐 香港', 'url-test', ['🇭🇰 香港 IEPL 01', '香港 02 AnyTLS'], { hidden: true }),
    makeGroup('g-final', '𝑭𝑰𝑵𝑨𝑳', 'select', ['𝑨𝒖𝒕𝒐 香港', '🇯🇵 日本 东京 01', '🇺🇸 美国 洛杉矶 01']),
    makeGroup('g-ai', '𝑨𝑰-𝑶𝒏𝒍𝒚', 'select', ['🇺🇸 美国 洛杉矶 01', '🇯🇵 日本 东京 01', '🇸🇬 新加坡 01']),
    makeGroup('g-fallback', 'Fallback Pool', 'fallback', ['🇸🇬 新加坡 01', '🇹🇼 台湾 台北 01']),
  ],
};

const baseLatency: DrawerLatencyController = {
  results: {
    'hk-1': { status: 'success', value: { latencyMs: 85, checkedAt: 1000 } },
    'hk-2': { status: 'success', value: { latencyMs: 740, checkedAt: 1000 } },
    'jp-1': { status: 'error', error: 'PROXY_PROBE_TIMEOUT' },
    'us-1': { status: 'success', value: { latencyMs: 180, checkedAt: 1000 } },
    'sg-1': { status: 'success', value: { latencyMs: 1350, checkedAt: 1000 } },
  },
  running: false,
  total: 0,
  completed: 0,
  errorKey: '',
  measure: () => {},
  cancel: () => {},
};

async function renderDrawerHtml(overrides: Partial<ProxySelectorDrawerProps> = {}) {
  const i18n = createInstance();
  await i18n.init({ lng: 'en', resources: { en: { translation: en } } });
  return renderToStaticMarkup(
    createElement(
      I18nextProvider,
      { i18n },
      createElement(ProxySelectorDrawer, {
        title: 'alice@example.com',
        subtitle: 'Global Config · 🇭🇰 香港 IEPL 01',
        platformBadge: 'Codex',
        modes: [
          { id: 'follow', label: 'Default' },
          { id: 'independent', label: 'Proxy Node' },
          { id: 'disabled', label: 'Direct' },
        ],
        activeMode: 'independent',
        onModeChange: () => {},
        onClose: () => {},
        sources: [sampleSource],
        sourceId: 'src-1',
        itemId: 'hk-1',
        groupId: 'g-final',
        selections: {},
        onSourceChange: () => {},
        onSelectItem: () => {},
        latency: baseLatency,
        nodeOccupancy: {
          'src-1:hk-1': ['alice@example.com', 'bob@example.com'],
          'us-1': ['carol@example.com'],
        },
        currentAccountLabel: 'alice@example.com',
        canSave: true,
        onSave: () => {},
        accountNav: {
          index: 1,
          total: 5,
          hasPrev: true,
          hasNext: true,
          onPrev: () => {},
          onNext: () => {},
        },
        ...overrides,
      }),
    ),
  );
}

test('ProxySelectorDrawer renders slide-over structure, SMP Unicode groups, region chips, occupancy pills and latency tones', async () => {
  const html = await renderDrawerHtml();
  assert.match(html, /proxy-drawer-panel/);
  assert.match(html, /alice@example\.com/);
  assert.match(html, /2 \/ 5/);
  assert.match(html, /𝑭𝑰𝑵𝑨𝑳/);
  assert.match(html, /𝑨𝑰-𝑶𝒏𝒍𝒚/);
  assert.match(html, /Hidden \(1\)/);
  assert.match(html, /All Nodes/);
  assert.match(html, /🇭🇰/);
  assert.match(html, /🇯🇵/);
  assert.match(html, /🇺🇸/);
  assert.match(html, /2 accounts/);
  assert.match(html, /85 ms/);
  assert.match(html, /proxy-drawer-latency-btn is-good/);
  assert.match(html, /740 ms/);
  assert.match(html, /proxy-drawer-latency-btn is-slow/);
  assert.match(html, /proxy-drawer-latency-btn is-error/);
  assert.match(html, /UDP/);
});

test('drawerLatencyTone applies FlClash thresholds (<600 good, 600-1200 slow, >1200 or error red)', () => {
  assert.equal(drawerLatencyTone(undefined), 'idle');
  assert.equal(drawerLatencyTone({ status: 'queued' }), 'queued');
  assert.equal(drawerLatencyTone({ status: 'running' }), 'running');
  assert.equal(drawerLatencyTone({ status: 'success', value: { latencyMs: 120, checkedAt: 1 } }), 'good');
  assert.equal(drawerLatencyTone({ status: 'success', value: { latencyMs: 599, checkedAt: 1 } }), 'good');
  assert.equal(drawerLatencyTone({ status: 'success', value: { latencyMs: 600, checkedAt: 1 } }), 'slow');
  assert.equal(drawerLatencyTone({ status: 'success', value: { latencyMs: 1200, checkedAt: 1 } }), 'slow');
  assert.equal(drawerLatencyTone({ status: 'success', value: { latencyMs: 1201, checkedAt: 1 } }), 'error');
  assert.equal(drawerLatencyTone({ status: 'error', error: 'PROXY_PROBE_TIMEOUT' }), 'error');
});

test('matchRegionFilter accurately classifies all 8 regions without false positives', () => {
  assert.equal(matchRegionFilter('🇭🇰 香港 IEPL 01', 'HK'), true);
  assert.equal(matchRegionFilter('HKG-01', 'HK'), true);
  assert.equal(matchRegionFilter('🇯🇵 成田空港', 'HK'), false);
  assert.equal(matchRegionFilter('🇯🇵 成田空港', 'JP'), true);
  assert.equal(matchRegionFilter('TW-Taipei-02', 'TW'), true);
  assert.equal(matchRegionFilter('TPE-01', 'TW'), true);
  assert.equal(matchRegionFilter('平台默认节点', 'TW'), false);
  assert.equal(matchRegionFilter('🇯🇵 Tokyo NRT', 'JP'), true);
  assert.equal(matchRegionFilter('Singapore-SG01', 'SG'), true);
  assert.equal(matchRegionFilter('SIN-01', 'SG'), true);
  assert.equal(matchRegionFilter('Business 01', 'SG'), false);
  assert.equal(matchRegionFilter('Los Angeles US03', 'US'), true);
  assert.equal(matchRegionFilter('USA-01', 'US'), true);
  assert.equal(matchRegionFilter('🇰🇷 Busan 01', 'US'), false);
  assert.equal(matchRegionFilter('🇰🇷 Busan 01', 'KR'), true);
  assert.equal(matchRegionFilter('Seoul KR-01', 'KR'), true);
  assert.equal(matchRegionFilter('ICN-01', 'KR'), true);
  assert.equal(matchRegionFilter('London UK-02', 'GB'), true);
  assert.equal(matchRegionFilter('LHR-01', 'GB'), true);
  assert.equal(matchRegionFilter('Frankfurt DE-01', 'DE'), true);
  assert.equal(matchRegionFilter('FRA-03', 'DE'), true);
  assert.equal(matchRegionFilter('🇫🇷 France 01', 'DE'), false);
  assert.equal(matchRegionFilter('Claude Code Node', 'DE'), false);
});

test('partitionDrawerGroups puts visible select groups first and separates hidden groups', () => {
  const { visibleGroups, hiddenGroups } = partitionDrawerGroups(sampleSource.groups);
  assert.deepEqual(visibleGroups.map((g) => g.id), ['g-final', 'g-ai', 'g-fallback']);
  assert.deepEqual(hiddenGroups.map((g) => g.id), ['g-auto-hk']);
});

test('resolveDrawerGroupNodes resolves direct leaves, child groups, and BFS descendant leaves', () => {
  const resolved = resolveDrawerGroupNodes(sampleSource, 'g-final');
  assert.deepEqual(resolved.childGroups.map((g) => g.id), ['g-auto-hk']);
  // Direct leaves first (jp-1, us-1), then descendant leaves from g-auto-hk (hk-1, hk-2).
  assert.deepEqual(resolved.leafNodes.map((n) => n.id), ['jp-1', 'us-1', 'hk-1', 'hk-2']);
});

test('filterAndSortDrawerNodes supports multi-term AND search, region filter, and delay sorting', () => {
  const multi = filterAndSortDrawerNodes({
    nodes: sampleNodes,
    query: '香港 anytls',
    region: 'all',
    hideTimeout: false,
    unusedOnly: false,
    sort: 'default',
    results: baseLatency.results,
    sourceId: 'src-1',
  });
  assert.deepEqual(multi.map((n) => n.id), ['hk-2']);

  const byRegion = filterAndSortDrawerNodes({
    nodes: sampleNodes,
    query: '',
    region: 'HK',
    hideTimeout: false,
    unusedOnly: false,
    sort: 'default',
    results: baseLatency.results,
    sourceId: 'src-1',
  });
  assert.deepEqual(byRegion.map((n) => n.id), ['hk-1', 'hk-2']);

  const byDelay = filterAndSortDrawerNodes({
    nodes: sampleNodes.slice(0, 6),
    query: '',
    region: 'all',
    hideTimeout: false,
    unusedOnly: false,
    sort: 'delay',
    results: baseLatency.results,
    sourceId: 'src-1',
  });
  // Tested healthy ascending (hk-1:85, us-1:180, hk-2:740, sg-1:1350) -> untested (tw-1) -> error/timeout (jp-1).
  assert.deepEqual(byDelay.map((n) => n.id), ['hk-1', 'us-1', 'hk-2', 'sg-1', 'tw-1', 'jp-1']);
});

test('hideTimeout hides timed-out/failed nodes while ALWAYS preserving the currently selected node', () => {
  const results: Record<string, LatencyState> = {
    'hk-1': { status: 'success', value: { latencyMs: 60, checkedAt: 1 } },
    'jp-1': { status: 'error', error: 'PROXY_PROBE_TIMEOUT' },
    'us-1': { status: 'error', error: 'PROXY_PROBE_FAILED' },
  };
  const filtered = filterAndSortDrawerNodes({
    nodes: sampleNodes.slice(0, 4),
    query: '',
    region: 'all',
    hideTimeout: true,
    unusedOnly: false,
    sort: 'default',
    results,
    selectedNodeId: 'jp-1',
    sourceId: 'src-1',
  });
  assert.deepEqual(filtered.map((n) => n.id), ['hk-1', 'hk-2', 'jp-1']);
});

test('unusedOnly filters out nodes assigned to other accounts while keeping current account and selected node visible', () => {
  const occupancy = buildNodeOccupancyMap([
    { label: 'alice@example.com', sourceId: 'src-1', itemId: 'hk-1' },
    { label: 'bob@example.com', sourceId: 'src-1', itemId: 'hk-2' },
    { label: 'carol@example.com', sourceId: 'src-1', itemId: 'jp-1' },
  ]);
  assert.deepEqual(getNodeOccupants(occupancy, 'src-1', 'hk-2'), ['bob@example.com']);

  const filtered = filterAndSortDrawerNodes({
    nodes: sampleNodes.slice(0, 4),
    query: '',
    region: 'all',
    hideTimeout: false,
    unusedOnly: true,
    sort: 'default',
    results: {},
    selectedNodeId: 'jp-1',
    sourceId: 'src-1',
    nodeOccupancy: occupancy,
    currentAccountLabel: 'alice@example.com',
  });
  // hk-1 is occupied ONLY by alice (currentAccountLabel) -> kept
  // hk-2 is occupied by bob -> hidden
  // jp-1 is occupied by carol BUT is currently selectedNodeId -> kept
  // us-1 is unoccupied -> kept
  assert.deepEqual(filtered.map((n) => n.id), ['hk-1', 'jp-1', 'us-1']);
});

test('buildOneToOneDistribution assigns unique lowest-latency healthy unused nodes without IP collision', () => {
  const occupancy = buildNodeOccupancyMap([
    { label: 'existing@example.com', sourceId: 'src-1', itemId: 'hk-1' }, // already occupied (even though fastest!)
  ]);
  const results: Record<string, LatencyState> = {
    'hk-1': { status: 'success', value: { latencyMs: 30, checkedAt: 1 } },
    'hk-2': { status: 'success', value: { latencyMs: 240, checkedAt: 1 } },
    'jp-1': { status: 'error', error: 'PROXY_PROBE_TIMEOUT' }, // timed out -> excluded
    'us-1': { status: 'success', value: { latencyMs: 110, checkedAt: 1 } },
    'sg-1': { status: 'success', value: { latencyMs: 160, checkedAt: 1 } },
  };
  const candidates = [
    sampleNodes[0], // hk-1 (occupied)
    sampleNodes[1], // hk-2 (240ms, unused)
    sampleNodes[2], // jp-1 (timeout)
    sampleNodes[3], // us-1 (110ms, unused)
    sampleNodes[4], // sg-1 (160ms, unused)
    sampleNodes[9], // bad-1 (unsupported)
  ];

  const plan = buildOneToOneDistribution(['acct-1', 'acct-2', 'acct-3', 'acct-4'], candidates, results, 'src-1', occupancy);
  assert.equal(plan.healthyUnusedCount, 3);
  assert.deepEqual(
    plan.assignments.map((a) => [a.accountId, a.node.id, a.latencyMs]),
    [
      ['acct-1', 'us-1', 110],
      ['acct-2', 'sg-1', 160],
      ['acct-3', 'hk-2', 240],
    ],
  );
  assert.deepEqual(plan.unassignedAccountIds, ['acct-4']);
});

test('interactive drawer: clicking latency badge tests single node without selecting it, and Save stays enabled while testing', () => {
  const selectedCalls: unknown[][] = [];
  const singleTested: unknown[][] = [];
  const batchTested: unknown[][] = [];
  let saved = 0;
  let cancelled = 0;

  const h = loadHookModule(new URL('./ProxySelectorDrawer.tsx', import.meta.url), {
    'react-dom': { createPortal: (tree: unknown) => tree },
    'react-i18next': { useTranslation: () => ({ t: (key: string, fallback?: string) => (typeof fallback === 'string' ? fallback : key) }) },
    '../../services/codexProxyCatalogService': catalogService,
    '../../utils/codexProxyPickerModel': pickerModel,
    '../../hooks/useEscClose': { useEscCloseTopmost: () => {} },
    '../../hooks/useModalScrollLock': { useModalScrollLock: () => {} },
    '../../hooks/useModalFocusTrap': { useModalFocusTrap: () => {} },
    '../ModalErrorMessage': { ModalErrorMessage: () => null },
    './CodexProxySelectionIssues': { CodexProxySelectionIssues: () => null },
  }, { document: { body: {} } });

  const runningLatency: DrawerLatencyController = {
    ...baseLatency,
    running: true,
    completed: 142,
    total: 316,
    testSingleNode: async (srcId, nodeId, opts) => {
      singleTested.push([srcId, nodeId, opts]);
      return null;
    },
    testBatch: async (srcId, nodeIds, groupName, opts) => {
      batchTested.push([srcId, nodeIds, groupName, opts]);
      return null;
    },
    cancelBatch: () => { cancelled += 1; },
    cancel: () => { cancelled += 1; },
  };

  h.render(() => h.exports.ProxySelectorDrawer({
    title: 'alice@example.com',
    onClose: () => {},
    sources: [sampleSource],
    sourceId: 'src-1',
    itemId: 'hk-1',
    groupId: '',
    selections: {},
    onSourceChange: () => {},
    onSelectItem: (...args: unknown[]) => selectedCalls.push(args),
    latency: runningLatency,
    canSave: true,
    onSave: () => { saved += 1; },
  }));

  const tree = elements(h.flush());

  // Inline progress bar displays 142 / 316 while running
  const progress = tree.find((el) => el.props?.className === 'proxy-drawer-progress-label');
  assert.ok(progress, 'progress label should render during active latency test');
  assert.equal(progress.props.children.join(''), '142 / 316');

  // Clicking a node's latency badge calls testSingleNode without selecting the node
  const latencyBtns = tree.filter((el) => el.type === 'button' && String(el.props?.className).includes('proxy-drawer-latency-btn'));
  assert.ok(latencyBtns.length >= 2);
  let stopped = false;
  latencyBtns[1].props.onClick({ stopPropagation: () => { stopped = true; } });
  assert.equal(stopped, true);
  assert.equal(selectedCalls.length, 0, 'clicking latency badge must not select the node');
  assert.equal(singleTested.length, 1);
  assert.equal(singleTested[0][0], 'src-1');
  assert.equal(singleTested[0][1], 'hk-2');

  // Keyboard Enter/Space originating on child latency button must NOT select the card
  const nodeCards = tree.filter((el) => el.props?.role === 'option');
  assert.ok(nodeCards.length >= 2);
  let childDefaultPrevented = false;
  nodeCards[1].props.onKeyDown({
    key: 'Enter',
    target: { tagName: 'BUTTON' },
    currentTarget: { tagName: 'DIV' },
    preventDefault: () => { childDefaultPrevented = true; },
  });
  assert.equal(childDefaultPrevented, false);
  assert.equal(selectedCalls.length, 0, 'Enter on child latency button must not select the card');

  // Keyboard Enter directly on the node card selects it
  const cardTarget = { tagName: 'DIV' };
  let cardDefaultPrevented = false;
  nodeCards[1].props.onKeyDown({
    key: 'Enter',
    target: cardTarget,
    currentTarget: cardTarget,
    preventDefault: () => { cardDefaultPrevented = true; },
  });
  assert.equal(cardDefaultPrevented, true);
  assert.equal(selectedCalls.length, 1);
  assert.equal(selectedCalls[0][0], 'hk-2');

  // Save button MUST remain enabled while latency.running is true, and cancels latency on click
  const saveBtn = tree.find((el) => el.type === 'button' && el.props?.className === 'btn btn-primary');
  assert.ok(saveBtn);
  assert.equal(saveBtn.props.disabled, false, 'Save button must NEVER be disabled while latency.running is true');
  saveBtn.props.onClick();
  assert.equal(cancelled, 1, 'Save should cancel active latency sweep');
  assert.equal(saved, 1, 'Save callback must run immediately');

  // Stop button cancels active batch test cleanly
  const stopBtn = tree.find((el) => el.type === 'button' && String(el.props?.className).includes('proxy-drawer-speedtest-btn'));
  assert.ok(stopBtn);
  stopBtn.props.onClick();
  assert.equal(cancelled, 2, 'Stop button should invoke cancelBatch');

  h.unmount();
});

test('interactive batch drawer: clicking Auto 1-to-1 passes filtered unused plan without IP collision', () => {
  const distributed: unknown[][] = [];
  const h = loadHookModule(new URL('./ProxySelectorDrawer.tsx', import.meta.url), {
    'react-dom': { createPortal: (tree: unknown) => tree },
    'react-i18next': { useTranslation: () => ({ t: (key: string, fallback?: string) => (typeof fallback === 'string' ? fallback : key) }) },
    '../../services/codexProxyCatalogService': catalogService,
    '../../utils/codexProxyPickerModel': pickerModel,
    '../../hooks/useEscClose': { useEscCloseTopmost: () => {} },
    '../../hooks/useModalScrollLock': { useModalScrollLock: () => {} },
    '../../hooks/useModalFocusTrap': { useModalFocusTrap: () => {} },
    '../ModalErrorMessage': { ModalErrorMessage: () => null },
    './CodexProxySelectionIssues': { CodexProxySelectionIssues: () => null },
  }, { document: { body: {} } });

  h.render(() => h.exports.ProxySelectorDrawer({
    title: 'Batch Assign',
    batchBadge: '2 accounts selected',
    onClose: () => {},
    sources: [sampleSource],
    sourceId: 'src-1',
    itemId: 'us-1',
    groupId: '',
    selections: {},
    onSourceChange: () => {},
    onSelectItem: () => {},
    latency: baseLatency,
    nodeOccupancy: { 'src-1:hk-1': ['occupied@example.com'] },
    batch: {
      accountCount: 2,
      accountIds: ['acct-a', 'acct-b'],
      canAssignAll: true,
      onAssignAll: () => {},
      onDistributeOneToOne: (plan: unknown, gid: string) => distributed.push([plan, gid]),
      onSetAllDirect: () => {},
      onClearAll: () => {},
    },
  }));

  const tree = elements(h.flush());
  const autoBtn = tree.find((el) => el.type === 'button' && String(el.props?.className).includes('proxy-drawer-batch-btn-auto'));
  assert.ok(autoBtn, 'Auto 1-to-1 button should exist');
  assert.equal(autoBtn.props.disabled, false);
  autoBtn.props.onClick();
  assert.equal(distributed.length, 1);
  const plan = distributed[0][0] as { assignments: Array<{ accountId: string; node: { id: string } }> };
  // hk-1 is occupied, jp-1 is timed out -> fastest healthy unused nodes are us-1 (180ms) and hk-2 (740ms)
  assert.deepEqual(
    Array.from(plan.assignments, (a) => `${a.accountId}:${a.node.id}`),
    ['acct-a:us-1', 'acct-b:hk-2'],
  );
  h.unmount();
});

test('batch mode renders selected account badge and triggers 1-to-1 distribution plan', async () => {
  const html = await renderDrawerHtml({
    batchBadge: '3 accounts selected',
    batch: {
      accountCount: 3,
      accountIds: ['a1', 'a2', 'a3'],
      canAssignAll: true,
      onAssignAll: () => {},
      onDistributeOneToOne: () => {},
      onSetAllDirect: () => {},
      onClearAll: () => {},
    },
  });
  assert.match(html, /3 accounts selected/);
  assert.match(html, /Auto 1-to-1/);
  assert.match(html, /Set All Direct/);
  assert.match(html, /Clear Proxy/);
  assert.match(html, /Assign All to Selected/);
});

test('interactive drawer passes groupId and groupName for single-node test and resets stale browsing group after refresh', () => {
  const singleTested: unknown[][] = [];
  const batchTested: unknown[][] = [];

  const h = loadHookModule(new URL('./ProxySelectorDrawer.tsx', import.meta.url), {
    'react-dom': { createPortal: (tree: unknown) => tree },
    'react-i18next': { useTranslation: () => ({ t: (key: string, fallback?: string) => (typeof fallback === 'string' ? fallback : key) }) },
    '../../services/codexProxyCatalogService': catalogService,
    '../../utils/codexProxyPickerModel': pickerModel,
    '../../hooks/useEscClose': { useEscCloseTopmost: () => {} },
    '../../hooks/useModalScrollLock': { useModalScrollLock: () => {} },
    '../../hooks/useModalFocusTrap': { useModalFocusTrap: () => {} },
    '../ModalErrorMessage': { ModalErrorMessage: () => null },
    './CodexProxySelectionIssues': { CodexProxySelectionIssues: () => null },
  }, { document: { body: {} } });

  const latencyController: DrawerLatencyController = {
    ...baseLatency,
    testSingleNode: async (srcId, nodeId, opts) => {
      singleTested.push([srcId, nodeId, opts]);
      return null;
    },
    testBatch: async (srcId, nodeIds, groupName, opts) => {
      batchTested.push([srcId, nodeIds, groupName, opts]);
      return null;
    },
  };

  let currentSource = sampleSource;
  h.render(() => h.exports.ProxySelectorDrawer({
    title: 'alice@example.com',
    onClose: () => {},
    sources: [currentSource],
    sourceId: 'src-1',
    itemId: '',
    groupId: 'g-ai',
    selections: {},
    onSourceChange: () => {},
    onSelectItem: () => {},
    latency: latencyController,
  }));

  const firstTree = elements(h.flush());
  const firstLatencyBtns = firstTree.filter((el) => el.type === 'button' && String(el.props?.className).includes('proxy-drawer-latency-btn'));
  assert.ok(firstLatencyBtns.length > 0);
  firstLatencyBtns[0].props.onClick({ stopPropagation: () => {} });
  assert.equal(singleTested.length, 1);
  assert.deepEqual(JSON.parse(JSON.stringify(singleTested[0][2])), {
    groupId: 'g-ai',
    groupName: '𝑨𝑰-𝑶𝒏𝒍𝒚',
  });

  // Simulate an in-place refresh (same sourceId, new revision) that removes group g-ai
  currentSource = {
    ...sampleSource,
    revision: 'rev-2',
    groups: sampleSource.groups.filter((g) => g.id !== 'g-ai'),
  };
  h.flush();
  const afterResetTree = elements(h.flush());
  const speedtestBtn = afterResetTree.find((el) => el.type === 'button' && String(el.props?.className).includes('proxy-drawer-speedtest-btn'));
  assert.ok(speedtestBtn);
  speedtestBtn.props.onClick();
  assert.equal(batchTested.length, 1);
  assert.equal(batchTested[0][2], '𝑭𝑰𝑵𝑨𝑳', 'stale removed browsingGroupId should fall back to first visible group');
  assert.deepEqual(JSON.parse(JSON.stringify(batchTested[0][3])), { groupId: 'g-final' });

  h.unmount();
});
