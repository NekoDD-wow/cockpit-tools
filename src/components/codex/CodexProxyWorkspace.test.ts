import assert from 'node:assert/strict';
import test from 'node:test';
import { loadHookModule } from '../../../tests/helpers/reactHookHarness';
import type { ProxyAccountPlatform } from '../../utils/proxyManagementNavigation';
import { buildNodeOccupancyMap } from './ProxySelectorDrawer';

function elements(node: any): any[] {
  if (Array.isArray(node)) return node.flatMap(elements);
  return node?.props ? [node, ...elements(node.props.children)] : [];
}

function workspace(
  platform?: ProxyAccountPlatform,
  accountId?: string,
  extra: { accounts?: any[]; agViews?: Record<string, any>; providerViews?: Record<string, Record<string, any>> } = {},
) {
  const shared = {
    'react-i18next': { useTranslation: () => ({ t: (key: string) => key }) },
    '../../utils/proxyManagementNavigation': { PROXY_ACCOUNT_PLATFORMS: ['codex', 'antigravity', 'cursor'] },
    './useCodexProxyExitEditor': { useCodexProxyAccountName: () => (acct: any) => acct?.email ?? acct?.id ?? String(acct) },
    '../SingleSelectDropdown': { SingleSelectDropdown: 'platform-select' },
  };
  const panel = loadHookModule(new URL('./ProxyManagementSections.tsx', import.meta.url), {
    ...shared,
    '../PlatformProxySettings': {},
    '../antigravity/AntigravityProxyAccountDialog': {},
    './CodexProxyAccountsPage': { CodexProxyAccountsPage: 'codex-accounts' },
    './ProviderProxyAccounts': { ProviderProxyAccounts: 'provider-accounts' },
    './CodexProxyWorkspaceContext': {},
    './CodexProxyDirectHosts': {},
    '../../stores/useAccountStore': {},
    '../../stores/useAntigravityProxyStore': {},
    '../../utils/account': {},
    '../../utils/platformMeta': { getPlatformLabel: String, renderPlatformIcon: () => null },
    '../../utils/codexProxyPresentation': {},
  });
  let section = platform ? 'accounts' : 'resources';
  const h = loadHookModule(new URL('./CodexProxyWorkspace.tsx', import.meta.url), {
    ...shared,
    './ProxyManagementSections': panel.exports,
    './ProxyTunStatusBanner': { ProxyTunStatusBanner: 'tun-status-banner' },
    './ProxySelectorDrawer': {
      buildNodeOccupancyMap,
      ProxyNodeOccupancyProvider: 'occupancy-provider',
    },
    '../../stores/useAntigravityProxyStore': {
      useAntigravityProxyStore: (selector: any) => selector({ views: extra.agViews ?? {} }),
    },
    '../../stores/useProviderAccountProxyStore': {
      useProviderAccountProxyStore: (selector: any) => selector({ views: extra.providerViews ?? {} }),
    },
    '../../stores/useAccountStore': {
      useAccountStore: (selector: any) => selector({ accounts: [] }),
    },
    './CodexProxyWorkspaceContext': { useCodexProxyWorkspace: () => ({
      section, accounts: extra.accounts ?? [], traffic: { ready: false }, goSection: (id: string) => { section = id; },
    }) },
    './codexProxySections': {
      PROXY_SECTION_IDS: ['resources', 'accounts'],
      PROXY_SECTION_ICONS: { resources: 'i', accounts: 'i' },
      PROXY_SECTION_COMPONENTS: { resources: 'resources', settings: 'settings', logs: 'logs' },
      PROXY_DIAGNOSTIC_IDS: ['settings', 'logs'],
      PROXY_SECTION_LABEL_KEYS: { resources: 'resources', accounts: 'accounts', settings: 'settings', logs: 'logs' },
    },
    './CodexAccountPlanBadge': {},
    '../../utils/codexAccountProxy': { canUseCodexAccountProxy: () => true },
    '../../utils/codexProxyTraffic': {},
  });
  h.render(() => h.exports.CodexProxyWorkspace({ platform, accountId }));
  return {
    tree() {
      return elements(h.flush());
    },
    click(label: string) {
      const buttons = elements(h.flush()).filter((node) => node.type === 'button').reverse();
      const target = buttons.find(({ props }) =>
        props.children === label || (Array.isArray(props.children) && props.children.includes(label))
        || elements(props.children).some((child) => child.props.children === label));
      assert.ok(target, `missing button: ${label}`);
      target.props.onClick();
      h.flush();
    },
    accounts() {
      const entry = elements(h.flush()).find((node) => node.type === panel.exports.ProxyPlatformAccounts);
      assert.ok(entry);
      const items = elements(panel.render(() => entry.type(entry.props)));
      return {
        select: items.find((node) => node.type === 'platform-select').props,
        provider: items.find((node) => node.type === 'provider-accounts')?.props,
      };
    },
  };
}

test('proxy account platform survives diagnostics, its return button, and primary tab navigation', () => {
  const page = workspace();
  page.click('accounts');
  assert.equal(page.accounts().select.value, 'codex');
  page.accounts().select.onChange('cursor');
  page.click('codex.proxy.manager.tools');
  page.click('logs');
  page.click('accounts');
  assert.equal(page.accounts().provider.platform, 'cursor');
  page.click('resources');
  page.click('accounts');
  assert.equal(page.accounts().select.value, 'cursor');
});

test('a new shortcut targets only its own platform and account, independently of previous visits', () => {
  const page = workspace('cursor', 'deep-link');
  assert.equal(page.accounts().provider.accountId, 'deep-link');
  page.accounts().select.onChange('antigravity');
  page.click('codex.proxy.manager.tools');
  page.click('codex.proxy.manager.tools');
  assert.equal(page.accounts().select.value, 'antigravity');
  page.accounts().select.onChange('cursor');
  assert.equal(page.accounts().provider.accountId, 'deep-link');
  const other = workspace('antigravity', 'another-account');
  other.accounts().select.onChange('cursor');
  assert.equal(other.accounts().provider.accountId, undefined);
});

test('workspace mounts ProxyTunStatusBanner and provides live cross-account nodeOccupancy', () => {
  const page = workspace('codex', undefined, {
    accounts: [
      { id: 'c1', email: 'alice@example.com', egress_proxy: { sourceId: 'sub1', itemId: 'hk-1', protocol: 'vless' } },
      { id: 'c2', email: 'disabled@example.com', egress_proxy_disabled: true, egress_proxy: { sourceId: 'sub1', itemId: 'hk-1', protocol: 'vless' } },
    ],
    agViews: {
      ag1: { accountId: 'ag1', binding: { sourceId: 'sub1', itemId: 'hk-1', protocol: 'vless' }, disabled: false },
    },
    providerViews: {
      cursor: { cur1: { accountId: 'cur1', binding: { sourceId: 'sub1', itemId: 'jp-1', protocol: 'trojan' }, disabled: false } },
    },
  });
  const nodes = page.tree();
  assert.ok(nodes.some((node) => node.type === 'tun-status-banner'), 'ProxyTunStatusBanner must be mounted');
  const provider = nodes.find((node) => node.type === 'occupancy-provider');
  assert.ok(provider, 'ProxyNodeOccupancyProvider must wrap workspace');
  assert.deepEqual(provider.props.value['sub1:hk-1'], ['alice@example.com', 'ag1']);
  assert.deepEqual(provider.props.value['sub1:jp-1'], ['cursor:cur1']);
});
