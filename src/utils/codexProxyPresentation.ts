import type { CodexAccount } from '../types/codex';

export interface ProxyFormDraft { protocol: string; host: string; port: string; username: string; password: string }
export const emptyProxyForm = (): ProxyFormDraft => ({ protocol: 'http', host: '', port: '', username: '', password: '' });

/** Never return userinfo, query parameters or embedded node credentials. */
export function proxySummary(summary: CodexAccount['egress_proxy']): string {
  if (!summary) return '';
  if (summary.name) return summary.sourceName ? `${summary.sourceName} · ${summary.name}` : summary.name;
  const protocol = summary.protocol.toUpperCase();
  const host = summary.server;
  if (!host) return protocol;
  const displayHost = host.includes(':') && !host.startsWith('[') ? `[${host}]` : host;
  return `${protocol} · ${displayHost}${summary.port ? `:${summary.port}` : ''}`;
}

export function proxyFormUrl(form: ProxyFormDraft): string | null {
  const host = form.host.trim();
  if (!['http', 'https', 'socks5', 'socks5h'].includes(form.protocol) || !host || /[\s\\/@?#]/.test(host)
    || !/^\d+$/.test(form.port) || Number(form.port) < 1 || Number(form.port) > 65535 || (form.password && !form.username)) return null;
  const address = host.includes(':') && !host.startsWith('[') ? `[${host}]` : host;
  try {
    const auth = form.username ? `${encodeURIComponent(form.username)}:${encodeURIComponent(form.password)}@` : '';
    const result = `${form.protocol}://${auth}${address}:${form.port}`;
    new URL(result);
    return result;
  } catch { return null; }
}

export const PROXY_IMPORT_MAX_BYTES = 16 * 1024 * 1024;

/** The subscription downloader takes the same HTTP(S) and SOCKS endpoints as a manual proxy. */
export function isSubscriptionProxy(input: string): boolean {
  try {
    const url = new URL(input);
    return ['http:', 'https:', 'socks5:', 'socks5h:'].includes(url.protocol)
      && !!url.hostname && (!url.protocol.startsWith('socks') || !!url.port) && url.port !== '0'
      && (!url.pathname || url.pathname === '/') && !url.search;
  } catch { return false; }
}

function isIpOrLocalHostname(hostname: string): boolean {
  const normalized = hostname.replace(/^\[|\]$/g, '').toLowerCase();
  if (normalized === 'localhost') return true;
  if (/^\d{1,3}(?:\.\d{1,3}){3}$/.test(normalized)) return true;
  return normalized.includes(':');
}

/**
 * Detect whether a single-line input is a subscription URL or manual proxy node/list.
 * Recognizes `clash://` / `clash-verge://` one-click links and root-path URLs such as
 * `https://sub.example.com/` as `'subscription'`, whereas explicit proxy endpoints like
 * `http://user:pass@1.2.3.4:8080` or `http://127.0.0.1:7890` remain `'manual'`.
 */
export function detectProxyInputKind(input: string): 'subscription' | 'manual' {
  const value = input.trim();
  if (!value || /[\r\n]/.test(value)) return 'manual';
  try {
    const u = new URL(value);
    if (u.protocol === 'clash:' || u.protocol === 'clash-verge:') return 'subscription';
    if (!['http:', 'https:'].includes(u.protocol) || !u.hostname) return 'manual';
    const hasPathOrQuery = u.pathname !== '/' || Boolean(u.search);
    if (hasPathOrQuery) return 'subscription';
    // Root path without query: treat credentialed endpoints or IP/explicit-port HTTP proxy endpoints as manual.
    if (u.username || u.password) return 'manual';
    if (u.port && isIpOrLocalHostname(u.hostname)) return 'manual';
    if (u.protocol === 'http:' && u.port && !value.endsWith('/')) return 'manual';
    return 'subscription';
  } catch {
    return 'manual';
  }
}

export type ProxyRegionId = 'all' | 'HK' | 'TW' | 'JP' | 'SG' | 'US' | 'KR' | 'UK' | 'DE';

export interface ProxyRegionChip {
  id: ProxyRegionId;
  flag: string;
  labelKey: string;
  fallbackLabel: string;
  pattern: RegExp | null;
}

export const PROXY_REGION_CHIPS: readonly ProxyRegionChip[] = [
  { id: 'all', flag: '', labelKey: 'codexProxy.regionAll', fallbackLabel: '全部', pattern: null },
  { id: 'HK', flag: '🇭🇰', labelKey: 'codexProxy.regionHK', fallbackLabel: 'HK', pattern: /🇭🇰|(?:^|[^A-Za-z])(?:HK|HKG)(?:$|[^A-Za-z])|香港|Hong\s*Kong/i },
  { id: 'TW', flag: '🇹🇼', labelKey: 'codexProxy.regionTW', fallbackLabel: 'TW', pattern: /🇹🇼|(?:^|[^A-Za-z])(?:TW|TPE)(?:$|[^A-Za-z])|台湾|台灣|台北|新北|彰化|Taiwan/i },
  { id: 'JP', flag: '🇯🇵', labelKey: 'codexProxy.regionJP', fallbackLabel: 'JP', pattern: /🇯🇵|(?:^|[^A-Za-z])(?:JP|JPN|NRT|KIX)(?:$|[^A-Za-z])|日本|东京|東京|大阪|埼玉|Japan|Tokyo|Osaka/i },
  { id: 'SG', flag: '🇸🇬', labelKey: 'codexProxy.regionSG', fallbackLabel: 'SG', pattern: /🇸🇬|(?:^|[^A-Za-z])(?:SG|SGP|SIN)(?:$|[^A-Za-z])|新加坡|狮城|獅城|Singapore/i },
  { id: 'US', flag: '🇺🇸', labelKey: 'codexProxy.regionUS', fallbackLabel: 'US', pattern: /🇺🇸|(?:^|[^A-Za-z])(?:US|USA)(?:$|[^A-Za-z])|美国|美國|洛杉矶|硅谷|圣何塞|西雅图|纽约|芝加哥|达拉斯|凤凰城|United\s*States|America|Los\s*Angeles|San\s*Jose|Seattle|New\s*York|Silicon/i },
  { id: 'KR', flag: '🇰🇷', labelKey: 'codexProxy.regionKR', fallbackLabel: 'KR', pattern: /🇰🇷|(?:^|[^A-Za-z])(?:KR|KOR|ICN)(?:$|[^A-Za-z])|韩国|韓國|首尔|首爾|春川|Korea|Seoul/i },
  { id: 'UK', flag: '🇬🇧', labelKey: 'codexProxy.regionUK', fallbackLabel: 'UK', pattern: /🇬🇧|(?:^|[^A-Za-z])(?:UK|GB|GBR|LHR)(?:$|[^A-Za-z])|英国|英國|伦敦|倫敦|United\s*Kingdom|Britain|London/i },
  { id: 'DE', flag: '🇩🇪', labelKey: 'codexProxy.regionDE', fallbackLabel: 'DE', pattern: /🇩🇪|(?:^|[^A-Za-z])(?:DE|DEU|FRA)(?:$|[^A-Za-z])|德国|德國|法兰克福|法蘭克福|Germany|Frankfurt/i },
] as const;

export function matchProxyRegion(name: string, region: ProxyRegionId): boolean {
  if (region === 'all') return true;
  const chip = PROXY_REGION_CHIPS.find((entry) => entry.id === region);
  return chip?.pattern ? chip.pattern.test(name) : true;
}

/** Multi-term AND search (FlClash pattern): every whitespace-separated term must match. */
export function matchesMultiTermSearch(haystack: string, query: string): boolean {
  const terms = query.trim().toLocaleLowerCase().split(/\s+/).filter(Boolean);
  if (terms.length === 0) return true;
  const lower = haystack.toLocaleLowerCase();
  return terms.every((term) => lower.includes(term));
}

/** Extract file basename safely across Windows (`\`) and POSIX (`/`) paths. */
export function extractFileBasename(filePath: string): string {
  const trimmed = filePath.trim();
  if (!trimmed) return '';
  const parts = trimmed.split(/[\\/]+/).filter(Boolean);
  return parts[parts.length - 1] ?? trimmed;
}
