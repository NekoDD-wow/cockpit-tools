import { useCallback, useEffect, useRef, useState } from 'react';
import { writeText } from '@tauri-apps/plugin-clipboard-manager';
import { Check, ChevronDown, Copy, Network, RefreshCw, ShieldAlert, ShieldCheck } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import {
  catalogErrorKey,
  getProxyTunDiagnostics,
  setProxyTunBypassMode,
  type ProxyTunBypassMode,
  type ProxyTunDiagnostics,
} from '../../services/codexProxyCatalogService';
import '../../styles/pages/codex-proxy-tun.css';

export interface ProxyTunStatusBannerProps {
  className?: string;
  compact?: boolean;
  onModeChanged?: (diagnostics: ProxyTunDiagnostics) => void;
}

const DEFAULT_BYPASS_RULES = [
  'PROCESS-NAME,cockpit-tools.exe,DIRECT',
  'PROCESS-NAME,antigravity-cockpit-tools.exe,DIRECT',
  'PROCESS-NAME,mihomo.exe,DIRECT',
];

const TUN_MODES: readonly { value: ProxyTunBypassMode; labelKey: string; fallback: string }[] = [
  { value: 'auto', labelKey: 'codexProxy.tunModeAuto', fallback: '自动隔离 (推荐)' },
  { value: 'physical_nic', labelKey: 'codexProxy.tunModePhysicalNic', fallback: '强制物理网卡直出' },
  { value: 'follow_system', labelKey: 'codexProxy.tunModeFollowSystem', fallback: '跟随系统/TUN' },
];

async function copyRulesText(text: string): Promise<void> {
  try {
    await writeText(text);
    return;
  } catch {
    // Fall back to browser clipboard API outside Tauri runtime.
  }
  if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
    await navigator.clipboard.writeText(text);
    return;
  }
  throw new Error('CLIPBOARD_UNAVAILABLE');
}

function normalizeTunMode(mode: string | undefined | null): ProxyTunBypassMode {
  if (mode === 'physical_nic' || mode === 'follow_system') return mode;
  return 'auto';
}

/**
 * Live FlClash / Windows TUN coexistence banner.
 * Displays detected TUN adapters, physical NIC isolation status, mode switching, and copyable bypass rules.
 */
export function ProxyTunStatusBanner({ className = '', compact = false, onModeChanged }: ProxyTunStatusBannerProps) {
  const { t } = useTranslation();
  const [diagnostics, setDiagnostics] = useState<ProxyTunDiagnostics | null>(null);
  const [loading, setLoading] = useState(false);
  const [savingMode, setSavingMode] = useState<ProxyTunBypassMode | null>(null);
  const [expanded, setExpanded] = useState(false);
  const [copied, setCopied] = useState(false);
  const [error, setError] = useState('');
  const mounted = useRef(true);
  const copyTimer = useRef<ReturnType<typeof setTimeout> | null>(null);

  const load = useCallback(async (forceRefresh = false) => {
    if (typeof window === 'undefined') return;
    setLoading(true);
    setError('');
    try {
      const next = await getProxyTunDiagnostics(forceRefresh);
      if (mounted.current) {
        setDiagnostics(next);
      }
    } catch (caught) {
      if (mounted.current && forceRefresh) {
        setError(t(catalogErrorKey(caught)));
      }
    } finally {
      if (mounted.current) setLoading(false);
    }
  }, [t]);

  useEffect(() => {
    mounted.current = true;
    void load(false);
    return () => {
      mounted.current = false;
      if (copyTimer.current) clearTimeout(copyTimer.current);
    };
  }, [load]);

  const handleModeChange = async (mode: ProxyTunBypassMode) => {
    if (savingMode || loading) return;
    setSavingMode(mode);
    setError('');
    try {
      const updated = await setProxyTunBypassMode(mode);
      if (mounted.current) {
        setDiagnostics(updated);
        onModeChanged?.(updated);
      }
    } catch (caught) {
      if (mounted.current) {
        setError(t(catalogErrorKey(caught)));
      }
    } finally {
      if (mounted.current) setSavingMode(null);
    }
  };

  const handleCopyRules = async () => {
    const rules = (diagnostics?.flclashBypassRules?.length ? diagnostics.flclashBypassRules : DEFAULT_BYPASS_RULES).join('\n');
    try {
      await copyRulesText(rules);
      if (!mounted.current) return;
      setCopied(true);
      if (copyTimer.current) clearTimeout(copyTimer.current);
      copyTimer.current = setTimeout(() => {
        if (mounted.current) setCopied(false);
      }, 2400);
    } catch {
      if (mounted.current) {
        setError(t('codexProxy.tunCopyFailed', '复制失败，请手动选中下方规则文本复制'));
      }
    }
  };

  if (!diagnostics && !loading && !error) {
    return null;
  }

  const configuredMode = normalizeTunMode(diagnostics?.configuredMode);
  const effectiveMode = diagnostics?.effectiveMode ?? configuredMode;
  const tunDetected = Boolean(diagnostics?.tunDetected);
  const nicName = diagnostics?.activePhysicalNic?.name ?? '';
  const bypassActive = Boolean(
    diagnostics?.activePhysicalNic &&
      effectiveMode !== 'follow_system' &&
      (tunDetected || configuredMode === 'physical_nic'),
  );

  const tone: 'is-isolated' | 'is-chain' | 'is-quiet' = tunDetected
    ? bypassActive
      ? 'is-isolated'
      : 'is-chain'
    : configuredMode === 'physical_nic' && nicName
      ? 'is-isolated'
      : 'is-quiet';

  const statusPillLabel = tunDetected
    ? bypassActive
      ? t('codexProxy.tunPillIsolated', 'TUN 已隔离')
      : t('codexProxy.tunPillChain', 'TUN 链式')
    : t('codexProxy.tunPillQuiet', 'TUN 共存');

  const headline = !diagnostics
    ? t('codexProxy.tunChecking', '正在检测本地 TUN / 物理网卡状态…')
    : tunDetected
      ? bypassActive
        ? t(
            'codexProxy.tunDetectedBypassed',
            '检测到 FlClash/TUN 模式 · 已自动通过物理网卡 ({{nic}}) + DoH 隔离，互不冲突',
            { nic: nicName },
          )
        : effectiveMode === 'follow_system' || configuredMode === 'follow_system'
          ? t(
              'codexProxy.tunDetectedChain',
              '检测到 FlClash/TUN 模式 · 当前跟随系统/TUN 链式出站（节点连接将经由系统 TUN 转发，可能影响独立 IP 隔离）',
            )
          : t(
              'codexProxy.tunDetectedNoNic',
              '检测到 TUN 虚拟网卡，但未识别到可用物理网卡，当前暂回退系统路由',
            )
      : configuredMode === 'physical_nic' && nicName
        ? t('codexProxy.tunQuietForcedNic', '未检测到活跃 TUN · 已强制绑定物理网卡 ({{nic}}) 直出', { nic: nicName })
        : t('codexProxy.tunNotDetected', '未检测到活跃 FlClash/TUN 网卡 · 代理节点正常直连出站');

  const rulesList = diagnostics?.flclashBypassRules?.length ? diagnostics.flclashBypassRules : DEFAULT_BYPASS_RULES;

  return (
    <section
      className={`proxy-tun-banner ${tone}${compact ? ' is-compact' : ''}${expanded ? ' is-expanded' : ''}${className ? ` ${className}` : ''}`}
      aria-label={t('codexProxy.tunBannerAria', 'FlClash 与 TUN 共存状态')}
    >
      <div className="proxy-tun-banner-head">
        <div className="proxy-tun-banner-summary">
          <span className="proxy-tun-status-pill">
            <span className="proxy-tun-status-dot" aria-hidden="true" />
            {tone === 'is-isolated' ? (
              <ShieldCheck size={13} aria-hidden="true" />
            ) : tone === 'is-chain' ? (
              <ShieldAlert size={13} aria-hidden="true" />
            ) : (
              <Network size={13} aria-hidden="true" />
            )}
            <span>{statusPillLabel}</span>
          </span>
          <p className="proxy-tun-banner-text">{headline}</p>
        </div>
        <div className="proxy-tun-banner-actions">
          <button
            type="button"
            className="proxy-tun-icon-btn"
            disabled={loading || !!savingMode}
            title={t('codexProxy.tunRefresh', '重新检测网卡与 TUN 状态')}
            aria-label={t('codexProxy.tunRefresh', '重新检测网卡与 TUN 状态')}
            onClick={() => void load(true)}
          >
            <RefreshCw size={13} className={loading ? 'loading-spinner' : undefined} aria-hidden="true" />
            <span>{t('common.refresh')}</span>
          </button>
          <button
            type="button"
            className="proxy-tun-icon-btn"
            aria-expanded={expanded}
            onClick={() => setExpanded((prev) => !prev)}
          >
            <span>{expanded ? t('codexProxy.tunCollapse', '收起') : t('codexProxy.tunDetails', '详情与策略')}</span>
            <ChevronDown size={13} className="proxy-tun-chevron" aria-hidden="true" />
          </button>
        </div>
      </div>

      {expanded && (
        <div className="proxy-tun-banner-body">
          {diagnostics && (
            <div className="proxy-tun-meta-grid">
              <div className="proxy-tun-meta-item">
                <span className="proxy-tun-meta-label">{t('codexProxy.tunAdaptersLabel', '检测到的 TUN 网卡')}</span>
                <span className="proxy-tun-meta-value">
                  {diagnostics.tunAdapters.length > 0
                    ? diagnostics.tunAdapters.join(', ')
                    : t('codexProxy.tunNoneDetected', '未检测到')}
                </span>
              </div>
              <div className="proxy-tun-meta-item">
                <span className="proxy-tun-meta-label">{t('codexProxy.tunPhysicalNicLabel', '物理出站网卡')}</span>
                <span className="proxy-tun-meta-value">
                  {diagnostics.activePhysicalNic?.name ?? t('codexProxy.tunNoneDetected', '未检测到')}
                </span>
                {diagnostics.activePhysicalNic && (
                  <span className="proxy-tun-meta-sub">
                    {[
                      diagnostics.activePhysicalNic.gateway ? `GW ${diagnostics.activePhysicalNic.gateway}` : '',
                      `IF #${diagnostics.activePhysicalNic.ifIndex}`,
                    ]
                      .filter(Boolean)
                      .join(' · ')}
                  </span>
                )}
              </div>
              <div className="proxy-tun-meta-item">
                <span className="proxy-tun-meta-label">{t('codexProxy.tunSystemProxyLabel', '系统代理')}</span>
                <span className="proxy-tun-meta-value">
                  {diagnostics.systemProxy || t('codexProxy.tunSystemProxyOff', '未开启')}
                </span>
              </div>
            </div>
          )}

          <div className="proxy-tun-controls">
            <div
              className="proxy-tun-mode-group"
              role="radiogroup"
              aria-label={t('codexProxy.tunModeSelectorLabel', 'TUN 共存隔离模式')}
            >
              {TUN_MODES.map((option) => {
                const active = configuredMode === option.value;
                return (
                  <button
                    key={option.value}
                    type="button"
                    role="radio"
                    aria-checked={active}
                    className={`proxy-tun-mode-btn${active ? ' is-active' : ''}`}
                    disabled={loading || !!savingMode}
                    onClick={() => void handleModeChange(option.value)}
                  >
                    {savingMode === option.value && <RefreshCw size={12} className="loading-spinner" aria-hidden="true" />}
                    <span>{t(option.labelKey, option.fallback)}</span>
                  </button>
                );
              })}
            </div>

            <button
              type="button"
              className={`proxy-tun-copy-btn${copied ? ' is-copied' : ''}`}
              onClick={() => void handleCopyRules()}
            >
              {copied ? <Check size={13} aria-hidden="true" /> : <Copy size={13} aria-hidden="true" />}
              <span>
                {copied
                  ? t('codexProxy.tunRulesCopied', '已复制分流规则')
                  : t('codexProxy.tunCopyFlClashRules', '复制 FlClash 进程分流规则')}
              </span>
            </button>
          </div>

          <p className="proxy-tun-note">
            {configuredMode === 'follow_system'
              ? t(
                  'codexProxy.tunModeFollowHint',
                  '链式模式适合本地网络无法直连代理节点的环境；节点连接会经过系统代理或 FlClash TUN 转发。',
                )
              : t(
                  'codexProxy.tunModeBypassHint',
                  '物理网卡隔离模式通过绑定真实网卡 + DoH 解析节点域名，避免被 FlClash TUN / Fake-IP 劫持造成双层代理或测速超时。',
                )}
          </p>

          <pre className="proxy-tun-rules-preview">{rulesList.join('\n')}</pre>
        </div>
      )}

      {error && (
        <p className="proxy-tun-error" role="alert">
          {error}
        </p>
      )}
    </section>
  );
}
