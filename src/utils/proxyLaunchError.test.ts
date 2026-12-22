import assert from 'node:assert/strict';
import test from 'node:test';
import type { TFunction } from 'i18next';
import {
  formatProxyLaunchError,
  isEditableProxyLaunchError,
  proxyLaunchErrorKey,
} from './proxyLaunchError.ts';
import { codexLaunchCanEditProxy, codexLaunchErrorKey } from './codexLaunchProgress.ts';

test('proxyLaunchErrorKey maps stale, unreachable, timeout, engine, and transport errors cleanly', () => {
  assert.equal(proxyLaunchErrorKey('PROXY_NODE_STALE'), 'codexProxy.errorNodeStale');
  assert.equal(proxyLaunchErrorKey('ANTIGRAVITY_PROXY_STALE'), 'codexProxy.errorNodeStale');
  assert.equal(proxyLaunchErrorKey('PROXY_ACCOUNT_STALE'), 'codexProxy.errorNodeStale');
  assert.equal(proxyLaunchErrorKey('CLIENT_PROXY_STALE'), 'codexProxy.errorNodeStale');
  assert.equal(proxyLaunchErrorKey('PROXY_NOT_FOUND'), 'codexProxy.errorNodeStale');
  assert.equal(proxyLaunchErrorKey('UNIFIED_PROXY_STALE'), 'codexProxy.errorUnifiedStale');
  assert.equal(proxyLaunchErrorKey('PROXY_NODE_UNREACHABLE'), 'codexProxy.errorNodeUnreachable');
  assert.equal(proxyLaunchErrorKey('PROXY_PROBE_TIMEOUT'), 'codexProxy.errorLaunchTimeout');
  assert.equal(proxyLaunchErrorKey('PROXY_ENGINE_START_FAILED'), 'codex.proxy.engine.startFailed');
  assert.equal(proxyLaunchErrorKey('PROXY_ENGINE_STOPPED'), 'codexProxy.errorEngineStartFailed');
  assert.equal(proxyLaunchErrorKey('PROXY_DNS_FAILED'), 'codex.proxy.catalog.errorDns');
  assert.equal(proxyLaunchErrorKey('PROXY_TLS_FAILED'), 'codex.proxy.catalog.errorTls');
  assert.equal(proxyLaunchErrorKey('PROXY_HANDSHAKE_FAILED'), 'codex.proxy.catalog.errorHandshake');
  assert.equal(proxyLaunchErrorKey('PROXY_CONNECTION_REFUSED'), 'codex.proxy.catalog.errorRefused');
  assert.equal(proxyLaunchErrorKey('PROXY_CONNECT_FAILED'), 'codexProxy.errorConnectFailed');
  assert.equal(proxyLaunchErrorKey('PROXY_FAKE_IP_BLOCKED'), 'codexProxy.errorFakeIpBlocked');
  assert.equal(proxyLaunchErrorKey('Error: PROXY_NODE_UNREACHABLE'), 'codexProxy.errorNodeUnreachable');
  assert.equal(proxyLaunchErrorKey('Account error: PROXY_NODE_STALE'), 'codexProxy.errorNodeStale');
  assert.equal(proxyLaunchErrorKey('unrelated error'), null);
});

test('formatProxyLaunchError localizes known proxy errors and returns null for unrelated errors', () => {
  const t = ((key: string) => `localized:${key}`) as TFunction;
  assert.equal(
    formatProxyLaunchError(t, new Error('PROXY_NODE_UNREACHABLE')),
    'localized:codexProxy.errorNodeUnreachable',
  );
  assert.equal(
    formatProxyLaunchError(t, 'PROXY_ACCOUNT_STALE'),
    'localized:codexProxy.errorNodeStale',
  );
  assert.equal(
    formatProxyLaunchError(t, 'UNIFIED_PROXY_STALE'),
    'localized:codexProxy.errorUnifiedStale',
  );
  assert.equal(formatProxyLaunchError(t, 'some random launch failure'), null);
});

test('codex launch progress maps invalid/unreachable proxy codes and enables Edit Proxy action', () => {
  const cases: Array<[string, string]> = [
    ['PROXY_NODE_STALE', 'codexProxy.errorNodeStale'],
    ['UNIFIED_PROXY_STALE', 'codexProxy.errorUnifiedStale'],
    ['PROXY_NODE_UNREACHABLE', 'codexProxy.errorNodeUnreachable'],
    ['PROXY_PROBE_TIMEOUT', 'codexProxy.errorLaunchTimeout'],
    ['PROXY_ENGINE_START_FAILED', 'codex.proxy.engine.startFailed'],
    ['PROXY_ENGINE_STOPPED', 'codexProxy.errorEngineStartFailed'],
    ['PROXY_DNS_FAILED', 'codex.proxy.catalog.errorDns'],
    ['PROXY_TLS_FAILED', 'codex.proxy.catalog.errorTls'],
    ['PROXY_HANDSHAKE_FAILED', 'codex.proxy.catalog.errorHandshake'],
    ['PROXY_CONNECTION_REFUSED', 'codex.proxy.catalog.errorRefused'],
    ['PROXY_FAKE_IP_BLOCKED', 'codexProxy.errorFakeIpBlocked'],
    ['PROXY_CONNECT_FAILED', 'codexProxy.errorConnectFailed'],
    ['CLIENT_PROXY_STALE', 'codex.proxy.sourceUnavailable'],
  ];

  for (const [code, expectedKey] of cases) {
    assert.equal(codexLaunchErrorKey(code), expectedKey, `codexLaunchErrorKey(${code})`);
    assert.equal(codexLaunchCanEditProxy(code), true, `codexLaunchCanEditProxy(${code})`);
    assert.equal(isEditableProxyLaunchError(code), true, `isEditableProxyLaunchError(${code})`);
  }

  assert.equal(codexLaunchCanEditProxy('CODEX_SWITCH_BINDING_FAILED'), false);
  assert.equal(codexLaunchCanEditProxy('unrelated error'), false);
});
