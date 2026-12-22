import type { TFunction } from 'i18next';
import { proxyEnginePrerequisiteKey } from './codexProxyEnginePrerequisite';

function normalizeErrorCode(error: unknown): string {
  return String(error ?? '')
    .replace(/^Error:\s*/, '')
    .replace(/^Account error:\s*/, '')
    .trim();
}

const PROXY_LAUNCH_ERROR_KEYS: Record<string, string> = {
  PROXY_NODE_STALE: 'codexProxy.errorNodeStale',
  CLIENT_PROXY_STALE: 'codexProxy.errorNodeStale',
  ANTIGRAVITY_PROXY_STALE: 'codexProxy.errorNodeStale',
  PROXY_ACCOUNT_STALE: 'codexProxy.errorNodeStale',
  PROXY_NOT_FOUND: 'codexProxy.errorNodeStale',
  PROXY_RESOURCE_INVALID: 'codexProxy.errorNodeStale',
  UNIFIED_PROXY_STALE: 'codexProxy.errorUnifiedStale',
  UNIFIED_PROXY_INVALID: 'codexProxy.errorUnifiedStale',
  CATALOG_NOT_FOUND: 'codexProxy.errorUnifiedStale',
  CATALOG_CHANGED: 'codexProxy.errorUnifiedStale',
  PROXY_NODE_UNREACHABLE: 'codexProxy.errorNodeUnreachable',
  PROXY_PROBE_FAILED: 'codexProxy.errorNodeUnreachable',
  PROXY_PROBE_RESPONSE: 'codexProxy.errorNodeUnreachable',
  PROXY_CLIENT_FAILED: 'codexProxy.errorNodeUnreachable',
  PROXY_PROBE_TIMEOUT: 'codexProxy.errorLaunchTimeout',
  PROXY_ENGINE_START_FAILED: 'codexProxy.errorEngineStartFailed',
  PROXY_ENGINE_STOPPED: 'codexProxy.errorEngineStartFailed',
  PROXY_ENGINE_STOP_FAILED: 'codexProxy.errorEngineStartFailed',
  PROXY_ENGINE_CONFIG_INVALID: 'codex.proxy.catalog.reasonInvalid',
  PROXY_DNS_FAILED: 'codex.proxy.catalog.errorDns',
  PROXY_TLS_FAILED: 'codex.proxy.catalog.errorTls',
  PROXY_HANDSHAKE_FAILED: 'codex.proxy.catalog.errorHandshake',
  PROXY_CONNECTION_REFUSED: 'codex.proxy.catalog.errorRefused',
  PROXY_CONNECT_TIMEOUT: 'codex.proxy.catalog.errorConnectTimeout',
  PROXY_ECH_DNS: 'codex.proxy.catalog.errorEchDns',
  PROXY_INTERFACE_FAILED: 'codex.proxy.catalog.errorInterface',
  PROXY_NETWORK_INVALID: 'codex.proxy.catalog.errorInterface',
  PROXY_TARGET_FAILED: 'codex.proxy.catalog.errorTarget',
  PROXY_FAKE_IP_BLOCKED: 'codexProxy.errorFakeIpBlocked',
  PROXY_CONNECT_FAILED: 'codexProxy.errorConnectFailed',
  PROXY_RESOURCE_SELECTION_REQUIRED: 'codexProxy.errorSelectionRequired',
  PROXY_INVALID_URL: 'codex.proxy.invalidUrl',
  PROXY_UNSUPPORTED_PROTOCOL: 'codex.proxy.unsupportedProtocol',
  PROXY_UNSUPPORTED_OPTION: 'codex.proxy.unsupportedProtocol',
  PROXY_ENTRY_PORT_UNAVAILABLE: 'codex.launchErrors.proxyEntryFailed',
  PROXY_RUNTIME_NOT_READY: 'codex.launchErrors.proxyEntryFailed',
  PROXY_RUNTIME_FAILED: 'codex.proxy.runtimeReadFailed',
  PROXY_RUNTIME_READ_TIMEOUT: 'codex.proxy.runtimeReadFailed',
  PROXY_STATUS_FAILED: 'codex.proxy.runtimeReadFailed',
  PROXY_RUNTIME_LIMIT: 'codex.proxy.runtimeBusy',
  PROXY_RUNTIME_BUSY: 'codex.proxy.runtimeBusy',
  PROXY_RUNTIME_STARTING: 'codex.proxy.runtimeBusy',
  PROXY_RUNTIME_CAPACITY: 'codex.proxy.runtimeCapacity',
  PROXY_BINDING_CHANGED: 'codex.proxy.saveFailed',
  UNIFIED_PROXY_STORAGE: 'codex.proxy.unified.errorRead',
  UNIFIED_PROXY_LOADING: 'codex.proxy.unified.errorRead',
  UNIFIED_PROXY_TIMEOUT: 'codex.proxy.unified.errorTimeout',
  CATALOG_STORAGE: 'codexProxy.errorStorage',
};

const EDITABLE_PROXY_LAUNCH_ERROR_KEYS = new Set([
  'codexProxy.errorNodeStale',
  'codexProxy.errorUnifiedStale',
  'codexProxy.errorNodeUnreachable',
  'codexProxy.errorLaunchTimeout',
  'codexProxy.errorEngineStartFailed',
  'codex.proxy.engine.startFailed',
  'codex.proxy.engine.missing',
  'codex.proxy.engine.version',
  'codex.proxy.engine.timeout',
  'codexProxy.errorFakeIpBlocked',
  'codexProxy.errorConnectFailed',
  'codexProxy.errorSelectionRequired',
  'codex.launchErrors.proxyEntryFailed',
  'codex.proxy.invalidUrl',
  'codex.proxy.unsupportedProtocol',
  'codex.proxy.sourceUnavailable',
  'codex.proxy.boundAccountUnavailable',
  'codex.proxy.boundProxyUnavailable',
  'codex.proxy.runtimeReadFailed',
  'codex.proxy.catalog.reasonInvalid',
  'codex.proxy.catalog.errorDns',
  'codex.proxy.catalog.errorTls',
  'codex.proxy.catalog.errorHandshake',
  'codex.proxy.catalog.errorRefused',
  'codex.proxy.catalog.errorConnectTimeout',
  'codex.proxy.catalog.errorEchDns',
  'codex.proxy.catalog.errorInterface',
  'codex.proxy.catalog.errorTarget',
]);

/** Map any backend launch-time proxy error code to a localized i18n key. */
export function proxyLaunchErrorKey(error: unknown): string | null {
  const code = normalizeErrorCode(error);
  if (!code) return null;
  const prerequisite = proxyEnginePrerequisiteKey(code);
  if (prerequisite) return prerequisite;
  if (Object.prototype.hasOwnProperty.call(PROXY_LAUNCH_ERROR_KEYS, code)) {
    return PROXY_LAUNCH_ERROR_KEYS[code];
  }
  return null;
}

/** Return a clear localized message when the error is a known proxy launch failure, or null otherwise. */
export function formatProxyLaunchError(t: TFunction, error: unknown): string | null {
  const key = proxyLaunchErrorKey(error);
  return key ? t(key) : null;
}

/** Whether the user should be offered a direct "Edit Proxy" action for this launch error. */
export function isEditableProxyLaunchError(error: unknown): boolean {
  const key = proxyLaunchErrorKey(error);
  return Boolean(key && EDITABLE_PROXY_LAUNCH_ERROR_KEYS.has(key));
}
