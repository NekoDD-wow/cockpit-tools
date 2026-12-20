import assert from 'node:assert/strict';
import test from 'node:test';
import { loadHookModule } from '../../tests/helpers/reactHookHarness';
import type { useAccountStore } from '../stores/useAccountStore';
import type { Account } from '../types/account';
import {
  ANTIGRAVITY_OFFLINE_FROZEN_ACCOUNT_CODE,
  ANTIGRAVITY_OFFLINE_NO_ACTIVE_ACCOUNT_CODE,
  formatAntigravityOfflineErrorMessage,
  isAntigravityOfflineFrozenError,
  refreshAntigravityAccountBatch,
  shouldSkipAntigravitySilentBackgroundRefresh,
} from './account';

const FROZEN_RPC_ERROR =
  'Account error: ANTIGRAVITY_OFFLINE_FROZEN_ACCOUNT: 纯离线模式已冻结其他账号的旧额度请求，仅支持通过官方本地 RPC 刷新当前活跃账号';
const NO_ACTIVE_RPC_ERROR =
  'Account error: ANTIGRAVITY_OFFLINE_NO_ACTIVE_ACCOUNT: 纯离线模式下未检测到匹配的当前官方活跃账号，请先启动官方客户端';

const sampleAccount: Account = {
  id: 'ag-active',
  email: 'active@example.test',
  created_at: 0,
  last_used: 0,
  token: {
    access_token: '',
    refresh_token: '',
    expiry_timestamp: 0,
    expires_in: 0,
    token_type: 'Bearer',
  },
  quota: {
    models: [],
    last_updated: 100,
    is_forbidden: true,
  },
  quota_error: {
    message: 'stale legacy error',
    timestamp: 100,
  },
};

function createTestAccountStore(
  fetchAccountQuota: (id: string) => Promise<Account>,
) {
  const { exports } = loadHookModule(
    new URL('../stores/useAccountStore.ts', import.meta.url),
    {
      '../services/accountService': { fetchAccountQuota },
    },
    { localStorage: { getItem: () => null, setItem: () => {} } },
  );
  const store: typeof useAccountStore = exports.useAccountStore;
  let fetchAccountsCalls = 0;
  let fetchCurrentAccountCalls = 0;
  store.setState({
    accounts: [sampleAccount],
    fetchAccounts: async () => {
      fetchAccountsCalls++;
    },
    fetchCurrentAccount: async () => {
      fetchCurrentAccountCalls++;
    },
  });
  return {
    store,
    getFetchAccountsCalls: () => fetchAccountsCalls,
    getFetchCurrentAccountCalls: () => fetchCurrentAccountCalls,
  };
}

test('isAntigravityOfflineFrozenError detects frozen account errors across string, Error, and object shapes', () => {
  assert.equal(isAntigravityOfflineFrozenError(FROZEN_RPC_ERROR), true);
  assert.equal(isAntigravityOfflineFrozenError(new Error(FROZEN_RPC_ERROR)), true);
  assert.equal(isAntigravityOfflineFrozenError({ message: `${ANTIGRAVITY_OFFLINE_FROZEN_ACCOUNT_CODE}: frozen` }), true);

  assert.equal(isAntigravityOfflineFrozenError(NO_ACTIVE_RPC_ERROR), false);
  assert.equal(
    isAntigravityOfflineFrozenError(NO_ACTIVE_RPC_ERROR, { includeNoActiveAccount: true }),
    true,
  );
  assert.equal(
    isAntigravityOfflineFrozenError(new Error(ANTIGRAVITY_OFFLINE_NO_ACTIVE_ACCOUNT_CODE), {
      includeNoActiveAccount: true,
    }),
    true,
  );

  assert.equal(isAntigravityOfflineFrozenError(new Error('403 Forbidden')), false);
  assert.equal(isAntigravityOfflineFrozenError('Network error: connection refused'), false);
  assert.equal(isAntigravityOfflineFrozenError(null), false);
  assert.equal(isAntigravityOfflineFrozenError(undefined), false);
  assert.equal(isAntigravityOfflineFrozenError({}), false);
});

test('formatAntigravityOfflineErrorMessage strips Rust/code prefixes and provides clean fallbacks', () => {
  assert.equal(
    formatAntigravityOfflineErrorMessage(FROZEN_RPC_ERROR),
    '纯离线模式已冻结其他账号的旧额度请求，仅支持通过官方本地 RPC 刷新当前活跃账号',
  );
  assert.equal(
    formatAntigravityOfflineErrorMessage(new Error(NO_ACTIVE_RPC_ERROR)),
    '纯离线模式下未检测到匹配的当前官方活跃账号，请先启动官方客户端',
  );
  assert.equal(
    formatAntigravityOfflineErrorMessage(ANTIGRAVITY_OFFLINE_FROZEN_ACCOUNT_CODE),
    '纯离线模式已冻结其他账号的旧额度请求，仅支持通过官方本地 RPC 刷新当前活跃账号',
  );
  assert.equal(
    formatAntigravityOfflineErrorMessage(ANTIGRAVITY_OFFLINE_NO_ACTIVE_ACCOUNT_CODE),
    '纯离线模式下未检测到匹配的当前官方活跃账号，请先启动官方客户端',
  );
});

test('shouldSkipAntigravitySilentBackgroundRefresh skips only Antigravity platforms when offline mode is enabled', () => {
  assert.equal(shouldSkipAntigravitySilentBackgroundRefresh('antigravity', true), true);
  assert.equal(shouldSkipAntigravitySilentBackgroundRefresh('antigravity_ide', true), true);
  assert.equal(shouldSkipAntigravitySilentBackgroundRefresh('antigravity', false), false);
  assert.equal(shouldSkipAntigravitySilentBackgroundRefresh('antigravity_ide', false), false);
  assert.equal(shouldSkipAntigravitySilentBackgroundRefresh('codex', true), false);
  assert.equal(shouldSkipAntigravitySilentBackgroundRefresh('claude_manager', true), false);
  assert.equal(shouldSkipAntigravitySilentBackgroundRefresh(null, true), false);
});

test('refreshAntigravityAccountBatch ignores frozen non-active accounts when active account succeeds', async () => {
  const result = await refreshAntigravityAccountBatch(
    ['current', 'recommended'],
    async (id) => {
      if (id === 'recommended') {
        throw new Error(FROZEN_RPC_ERROR);
      }
      return { id };
    },
    { includeNoActiveAccount: true },
  );

  assert.deepEqual(result, {
    succeeded: 1,
    failed: 0,
    frozen: 1,
    firstError: undefined,
    firstFrozenMessage:
      '纯离线模式已冻结其他账号的旧额度请求，仅支持通过官方本地 RPC 刷新当前活跃账号',
  });
});

test('refreshAntigravityAccountBatch tracks all-frozen groups cleanly without counting failures', async () => {
  const result = await refreshAntigravityAccountBatch(
    ['other-1', 'other-2', 'other-3'],
    async () => {
      throw FROZEN_RPC_ERROR;
    },
    { includeNoActiveAccount: true },
  );

  assert.deepEqual(result, {
    succeeded: 0,
    failed: 0,
    frozen: 3,
    firstError: undefined,
    firstFrozenMessage:
      '纯离线模式已冻结其他账号的旧额度请求，仅支持通过官方本地 RPC 刷新当前活跃账号',
  });
});

test('refreshAntigravityAccountBatch surfaces real RPC failures while skipping frozen accounts', async () => {
  const result = await refreshAntigravityAccountBatch(
    ['other-1', 'active', 'other-2'],
    async (id) => {
      if (id === 'active') {
        throw new Error('官方本地 RPC 刷新失败: connection refused');
      }
      throw new Error(FROZEN_RPC_ERROR);
    },
    { includeNoActiveAccount: true },
  );

  assert.equal(result.succeeded, 0);
  assert.equal(result.failed, 1);
  assert.equal(result.frozen, 2);
  assert.equal(result.firstError, '官方本地 RPC 刷新失败: connection refused');
  assert.equal(
    result.firstFrozenMessage,
    '纯离线模式已冻结其他账号的旧额度请求，仅支持通过官方本地 RPC 刷新当前活跃账号',
  );
});

test('refreshAntigravityAccountBatch respects includeNoActiveAccount option', async () => {
  const strict = await refreshAntigravityAccountBatch(['a'], async () => {
    throw new Error(NO_ACTIVE_RPC_ERROR);
  });
  assert.equal(strict.failed, 1);
  assert.equal(strict.frozen, 0);

  const lenient = await refreshAntigravityAccountBatch(
    ['a'],
    async () => {
      throw new Error(NO_ACTIVE_RPC_ERROR);
    },
    { includeNoActiveAccount: true },
  );
  assert.equal(lenient.failed, 0);
  assert.equal(lenient.frozen, 1);
  assert.equal(
    lenient.firstFrozenMessage,
    '纯离线模式下未检测到匹配的当前官方活跃账号，请先启动官方客户端',
  );
});

test('useAccountStore.refreshQuota skips full reload churn on offline frozen and no-active errors', async () => {
  for (const errorMessage of [FROZEN_RPC_ERROR, NO_ACTIVE_RPC_ERROR]) {
    const { store, getFetchAccountsCalls, getFetchCurrentAccountCalls } = createTestAccountStore(
      async () => {
        throw new Error(errorMessage);
      },
    );

    await assert.rejects(
      () => store.getState().refreshQuota('ag-other'),
      (err: unknown) => isAntigravityOfflineFrozenError(err, { includeNoActiveAccount: true }),
    );
    assert.equal(getFetchAccountsCalls(), 0);
    assert.equal(getFetchCurrentAccountCalls(), 0);
  }
});

test('useAccountStore.refreshQuota still reloads accounts on unexpected non-frozen errors', async () => {
  const { store, getFetchAccountsCalls, getFetchCurrentAccountCalls } = createTestAccountStore(
    async () => {
      throw new Error('invalid_grant');
    },
  );

  await assert.rejects(() => store.getState().refreshQuota(sampleAccount.id), /invalid_grant/);
  assert.equal(getFetchAccountsCalls(), 1);
  assert.equal(getFetchCurrentAccountCalls(), 1);
});

test('useAccountStore.refreshQuota updates active account cleanly when official local RPC clears stale errors', async () => {
  const refreshedAccount: Account = {
    ...sampleAccount,
    quota: {
      models: [],
      last_updated: 300,
      is_forbidden: false,
      quota_data_stale: false,
      quota_summary_groups: [
        {
          id: 'claude',
          name: 'Claude',
          windows: [{ id: 'primary', period: '5h', percentage: 92 }],
        },
      ],
    },
    quota_error: undefined,
  };
  const { store, getFetchAccountsCalls, getFetchCurrentAccountCalls } = createTestAccountStore(
    async () => refreshedAccount,
  );

  await store.getState().refreshQuota(sampleAccount.id);
  const updated = store.getState().accounts[0];
  assert.equal(updated.quota_error, undefined);
  assert.equal(updated.quota?.is_forbidden, false);
  assert.equal(updated.quota?.quota_summary_groups?.[0]?.windows[0]?.percentage, 92);
  assert.equal(getFetchAccountsCalls(), 0);
  assert.equal(getFetchCurrentAccountCalls(), 1);
});
