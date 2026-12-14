import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Activity, Check, Eye, EyeOff, Lock, RefreshCw, ShieldCheck } from 'lucide-react';
import type { Account } from '../../types/account';
import { SingleSelectDropdown } from '../SingleSelectDropdown';
import { antigravityProxyApi, type AntigravityProxyExitSummary, type AntigravityProxyView } from '../../services/antigravityProxyService';
import { useAntigravityProxyStore } from '../../stores/useAntigravityProxyStore';
import {
  cancelProxyCatalog,
  catalogErrorKey,
  getProxyCatalog,
  probeProxyCatalog,
  type ProxyCatalog,
  type ProxyCatalogSelections,
} from '../../services/codexProxyCatalogService';
import { safeRandomUuid } from '../../utils/codexProxyLatency';
import { restoreExitChoice, sameExitChoice, type CodexProxyExitChoice } from '../../utils/codexProxyDraft';
import { defaultProxySelections, sourceDefaultDraft } from '../../utils/codexProxySelection';
import { proxySourceInspectable } from '../../utils/codexProxyPickerModel';
import { emptyProxyForm, proxyFormUrl, proxySummary, type ProxyFormDraft } from '../../utils/codexProxyPresentation';
import { CodexProxyResources } from '../codex/CodexProxyResources';
import { useProxyLatency } from '../codex/useProxyLatency';
import { useCodexProxyAccountName } from '../codex/useCodexProxyExitEditor';
import {
  buildNodeOccupancyMap,
  ProxySelectorDrawer,
  useProxyNodeOccupancy,
  type NodeOccupancyEntry,
  type NodeOccupancyMap,
  type ProxyDrawerAccountNav,
  type ProxyDrawerModeOption,
} from '../codex/ProxySelectorDrawer';
import type { CodexProxyProbeResult } from '../../services/codexAccountProxyService';
import '../../styles/pages/codex-proxy-accounts.css';
import '../../styles/pages/codex-proxy-drawer.css';

type ExitMode = 'follow' | 'independent' | 'disabled';
type ExitSource = 'resource' | 'direct';
const PROTOCOLS = ['http', 'https', 'socks5', 'socks5h'];
const normalizeHost = (value: string) => value.trim().replace(/^\[|\]$/g, '').toLowerCase();

function antigravityErrorKey(error: unknown): string {
  const code = String(error).replace(/^Error:\s*/, '');
  if (code === 'ANTIGRAVITY_PROXY_DIRECT_INVALID') return 'antigravity.proxy.invalidUrl';
  if (code === 'ANTIGRAVITY_PROXY_DIRECT_AUTH_INVALID') return 'antigravity.proxy.directAuthRequired';
  if (code === 'ANTIGRAVITY_PROXY_ENTRY_UNAVAILABLE') return 'antigravity.proxy.entryUnavailable';
  if (code === 'ANTIGRAVITY_PROXY_STALE') return 'codex.proxy.unified.errorStale';
  return catalogErrorKey(error);
}

function formFromSummary(summary: AntigravityProxyExitSummary | null | undefined): ProxyFormDraft {
  if (!summary) return emptyProxyForm();
  return {
    protocol: (summary.protocol || 'http').toLowerCase(),
    host: summary.server ?? '',
    port: summary.port ? String(summary.port) : '',
    username: '',
    password: '',
  };
}

/** FlClash-style slide-over drawer for Antigravity accounts (resource grid + authenticated direct form). */
export function AntigravityProxyAccountDialog({
  account,
  onClose,
  onGoResources,
  accountNav,
  nodeOccupancy,
}: {
  account: Account;
  onClose(): void;
  onGoResources?(): void;
  accountNav?: ProxyDrawerAccountNav;
  nodeOccupancy?: NodeOccupancyMap;
}) {
  const { t } = useTranslation();
  const translate = useRef(t);
  translate.current = t;
  const accept = useAntigravityProxyStore((state) => state.accept);
  const storeViews = useAntigravityProxyStore((state) => state.views);
  const workspaceOccupancy = useProxyNodeOccupancy();
  const [view, setView] = useState<AntigravityProxyView | null>(null);
  const [catalog, setCatalog] = useState<ProxyCatalog>({ sources: [] });
  const [catalogError, setCatalogError] = useState('');
  const [catalogLoading, setCatalogLoading] = useState(true);
  const [catalogRevision, setCatalogRevision] = useState(0);
  const [loading, setLoading] = useState(true);
  const [revision, setRevision] = useState(0);
  const [mode, setMode] = useState<ExitMode>('follow');
  const [source, setSource] = useState<ExitSource>('resource');
  const [form, setForm] = useState<ProxyFormDraft>(emptyProxyForm);
  const [clearAuth, setClearAuth] = useState(false);
  const [showPassword, setShowPassword] = useState(false);
  const [draft, setDraft] = useState<CodexProxyExitChoice | null>(null);
  const [busy, setBusy] = useState(false);
  const [testing, setTesting] = useState(false);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState('');
  const [savedNotice, setSavedNotice] = useState('');
  const [instantApply, setInstantApply] = useState(false);
  const [resources, setResources] = useState(false);
  const [result, setResult] = useState<CodexProxyProbeResult | null>(null);
  const live = useRef(false);
  const operation = useRef(false);
  const requestId = useRef<string | null>(null);
  const displayName = useCodexProxyAccountName();

  const restored = useMemo(() => restoreExitChoice(catalog, view?.binding), [catalog, view?.binding]);
  const choice = draft ?? restored;
  const sources = useMemo(() => catalog.sources.filter(proxySourceInspectable), [catalog]);
  const activeSource = useMemo(
    () => sources.find((entry) => entry.id === choice.sourceId) ?? sources[0],
    [sources, choice.sourceId],
  );
  const catalogSource = catalog.sources.find((entry) => entry.id === choice.sourceId);
  const selections = catalogSource ? defaultProxySelections(catalogSource, choice.itemId, choice.selections) : null;
  const latency = useProxyLatency(activeSource);

  const savedSummary = (view?.direct ? view?.binding : view?.legacy) as AntigravityProxyExitSummary | null | undefined;
  const savedHasAuth = Boolean(savedSummary?.hasAuth);
  const sameSavedHost = Boolean(savedSummary?.server) && normalizeHost(form.host) === normalizeHost(savedSummary?.server ?? '');
  const reusableAuth = savedHasAuth && sameSavedHost && !clearAuth;
  const directUrl = proxyFormUrl(form);
  const directDirty = form.protocol !== (savedSummary?.protocol ?? '').toLowerCase()
    || normalizeHost(form.host) !== normalizeHost(savedSummary?.server ?? '')
    || form.port.trim() !== (savedSummary?.port ? String(savedSummary.port) : '')
    || (savedHasAuth && sameSavedHost && clearAuth)
    || Boolean(form.username) || Boolean(form.password);
  const keepPassword = reusableAuth && !form.password;
  const canSaveDirect = Boolean(directUrl) && (directDirty || !view?.direct);
  const unchanged = Boolean(view?.binding) && !view?.error && !view?.direct && sameExitChoice(restored, choice);
  // NEVER block Save or controls while latency.running is true!
  const locked = loading || busy || pending;
  const canRestore = Boolean(view?.binding || view?.legacyBound || view?.error || view?.disabled);
  const canSave = Boolean(view) && !locked && (
    mode === 'follow' ? canRestore
      : mode === 'disabled' ? !view?.disabled
        : source === 'direct' ? canSaveDirect
          : !catalogLoading && !catalogError && selections !== null && (!unchanged || draft !== null)
  );

  // Compute occupancy from Antigravity store (fallback when mounted outside CodexProxyWorkspace).
  const effectiveOccupancy = useMemo(() => {
    if (nodeOccupancy) return nodeOccupancy;
    if (workspaceOccupancy) return workspaceOccupancy;
    const entries: NodeOccupancyEntry[] = [];
    for (const [id, entry] of Object.entries(storeViews ?? {})) {
      if (!entry?.binding?.itemId || entry.disabled) continue;
      entries.push({
        label: id,
        sourceId: entry.binding.sourceId,
        itemId: entry.binding.itemId,
      });
    }
    return buildNodeOccupancyMap(entries);
  }, [nodeOccupancy, workspaceOccupancy, storeViews]);

  useEffect(() => {
    live.current = true;
    return () => {
      live.current = false;
      if (requestId.current) void cancelProxyCatalog(requestId.current).catch(() => {});
    };
  }, []);

  useEffect(() => {
    let current = true;
    setLoading(true);
    setView(null);
    setError('');
    setSavedNotice('');
    setResult(null);
    void antigravityProxyApi.get(account.id).then((saved) => {
      if (!current) return;
      setView(saved);
      accept(saved);
      setMode(saved.disabled ? 'disabled' : saved.binding || saved.legacyBound || saved.error ? 'independent' : 'follow');
      setSource(saved.direct ? 'direct' : 'resource');
      setForm(formFromSummary(saved.direct ? saved.binding : saved.legacy));
      setClearAuth(false);
      setDraft(null);
    }).catch((caught) => {
      if (current) setError(translate.current(antigravityErrorKey(caught)));
    }).finally(() => {
      if (current) setLoading(false);
    });
    return () => { current = false; };
  }, [account.id, revision, accept]);

  useEffect(() => {
    let current = true;
    setCatalogLoading(true);
    setCatalogError('');
    void getProxyCatalog().then((next) => {
      if (current) setCatalog(next);
    }).catch((caught) => {
      if (current) setCatalogError(catalogErrorKey(caught));
    }).finally(() => {
      if (current) setCatalogLoading(false);
    });
    return () => { current = false; };
  }, [catalogRevision]);

  const openResources = () => (onGoResources ? onGoResources() : setResources(true));
  const reloadResources = () => {
    setResources(false);
    setRevision((value) => value + 1);
    setCatalogRevision((value) => value + 1);
  };

  const select = useCallback((next: CodexProxyExitChoice) => {
    if (operation.current) return;
    setDraft(next);
    setResult(null);
    setError('');
    setSavedNotice('');
  }, []);

  const handleSelectItem = useCallback(async (
    nextItemId: string,
    nextGroupId: string,
    nextSelections?: ProxyCatalogSelections,
    options?: { instant?: boolean },
  ) => {
    const targetSourceId = activeSource?.id || '';
    const nextChoice: CodexProxyExitChoice = {
      sourceId: targetSourceId,
      itemId: nextItemId,
      groupId: nextGroupId,
      selections: nextSelections ?? {},
    };
    select(nextChoice);

    if (!options?.instant || operation.current || loading || pending) return;
    const targetSource = catalog.sources.find((entry) => entry.id === targetSourceId);
    if (!targetSource) return;
    const resolved = defaultProxySelections(targetSource, nextItemId, nextChoice.selections);
    if (resolved === null) return;

    operation.current = true;
    setBusy(true);
    setError('');
    latency.cancel();
    try {
      const updated = await antigravityProxyApi.bind(account.id, targetSourceId, nextItemId, resolved, nextGroupId);
      accept(updated);
      if (live.current) {
        setView(updated);
        setDraft(null);
        setSavedNotice(t('codex.proxy.saved'));
      }
    } catch (caught) {
      if (live.current) setError(t(antigravityErrorKey(caught)));
    } finally {
      operation.current = false;
      if (live.current) setBusy(false);
    }
  }, [activeSource, select, loading, pending, catalog.sources, latency, account.id, accept, t]);

  const submit = async () => {
    if (!canSave || operation.current) return;
    operation.current = true;
    setBusy(true);
    setError('');
    setSavedNotice('');
    latency.cancel();
    try {
      const updated = mode === 'follow' ? await antigravityProxyApi.clear(account.id)
        : mode === 'disabled' ? await antigravityProxyApi.setMode(account.id, true)
          : source === 'direct' ? await antigravityProxyApi.bindDirect(account.id, directUrl!, keepPassword)
            : await antigravityProxyApi.bind(account.id, choice.sourceId, choice.itemId, selections!, choice.groupId);
      accept(updated);
      if (live.current) onClose();
    } catch (caught) {
      if (live.current) setError(t(antigravityErrorKey(caught)));
    } finally {
      operation.current = false;
      if (live.current) setBusy(false);
    }
  };

  const probe = async () => {
    if (operation.current || !selections || !catalogSource) return;
    operation.current = true;
    setBusy(true);
    setTesting(true);
    setError('');
    setResult(null);
    latency.cancel();
    const id = safeRandomUuid();
    requestId.current = id;
    try {
      const checked = await probeProxyCatalog(id, catalogSource.id, choice.itemId, selections);
      if (live.current) setResult(checked);
    } catch (caught) {
      if (live.current) setError(t(antigravityErrorKey(caught)));
    } finally {
      requestId.current = null;
      operation.current = false;
      if (live.current) {
        setBusy(false);
        setTesting(false);
      }
    }
  };

  const subtitle = view?.disabled ? t('codex.proxy.modeDisabled')
    : view?.binding ? proxySummary(view.binding)
      : view?.legacyBound ? t('codex.proxy.legacyBoundHint')
        : t('codex.proxy.modeDefault');
  const migrate = () => { setMode('independent'); setSource('direct'); setClearAuth(false); setError(''); };
  const accountLabel = displayName({ id: account.id, email: account.email, account_name: account.name });

  const modeOptions = useMemo<ProxyDrawerModeOption[]>(() => [
    {
      id: 'follow',
      label: t('proxyManagement.inheritsPlatform'),
      hint: t('proxyManagement.inheritsPlatformHint'),
      disabled: locked,
    },
    {
      id: 'independent',
      label: t('codex.proxy.modeIndependent'),
      hint: t('antigravity.proxy.independentHint'),
      disabled: locked,
    },
    {
      id: 'disabled',
      label: t('codex.proxy.modeDisabled'),
      hint: t('codex.proxy.disabledHint'),
      disabled: locked,
    },
  ], [t, locked]);

  const banner = !loading && view && !resources ? (
    <>
      {view.legacyBound && (
        <div className="codex-proxy-account-follow-preview">
          <Lock size={18} />
          <div>
            <span>{t('antigravity.proxy.legacyNotice')}</span>
            <button type="button" className="btn btn-secondary compact" onClick={migrate}>
              {t('antigravity.proxy.legacyMigrate')}
            </button>
          </div>
        </div>
      )}
      {mode === 'independent' && (
        <div className="ag-proxy-source-tabs" role="tablist" aria-label={t('antigravity.proxy.sourceLabel')}>
          {(['resource', 'direct'] as const).map((value) => (
            <button
              type="button"
              key={value}
              role="tab"
              aria-selected={source === value}
              className={`btn btn-secondary compact${source === value ? ' active' : ''}`}
              disabled={locked}
              onClick={() => { setSource(value); setError(''); setResult(null); }}
            >
              {t(value === 'resource' ? 'antigravity.proxy.sourceResource' : 'antigravity.proxy.sourceDirect')}
            </button>
          ))}
        </div>
      )}
    </>
  ) : undefined;

  const customBody = loading ? (
    <p role="status">{t('common.loading')}</p>
  ) : !view ? (
    <button type="button" className="btn btn-secondary" onClick={() => setRevision((value) => value + 1)}>
      {t('common.retry')}
    </button>
  ) : resources ? (
    <>
      <button type="button" className="btn btn-secondary compact" onClick={reloadResources}>
        {t('common.back')}
      </button>
      <CodexProxyResources
        onBindingsChanged={async () => { await useAntigravityProxyStore.getState().reload(); }}
        onCatalogChange={setCatalog}
        onAssign={(sourceId, itemId, selected, groupId, next) => {
          setCatalog(next);
          setMode('independent');
          setSource('resource');
          setDraft({ sourceId, itemId, selections: selected, groupId });
          setResources(false);
        }}
      />
    </>
  ) : mode === 'follow' ? (
    <div className="codex-proxy-account-follow-preview">
      <ShieldCheck size={21} />
      <div>
        <span>{t('settings.network.proxyTitle')}</span>
        <strong>{t('proxyManagement.inheritsPlatformHint')}</strong>
      </div>
    </div>
  ) : mode === 'disabled' ? (
    <div className="codex-proxy-account-follow-preview">
      <ShieldCheck size={21} />
      <div>
        <span>{t('codex.proxy.modeDisabled')}</span>
        <strong>{t('codex.proxy.disabledWarning')}</strong>
      </div>
    </div>
  ) : source === 'direct' ? (
    <div className="codex-proxy-account-choice">
      <label className="codex-proxy-field">
        <span>{t('codex.proxy.protocol')}</span>
        <SingleSelectDropdown
          value={form.protocol}
          disabled={locked}
          ariaLabel={t('codex.proxy.protocol')}
          options={PROTOCOLS.map((protocol) => ({ value: protocol, label: protocol.toUpperCase() }))}
          onChange={(protocol) => { setForm({ ...form, protocol }); setError(''); }}
        />
      </label>
      <div className="codex-proxy-direct-row">
        <label className="codex-proxy-field">
          <span>{t('codex.proxy.host')}</span>
          <input
            value={form.host}
            disabled={locked}
            spellCheck={false}
            placeholder="127.0.0.1"
            onChange={(event) => { setForm({ ...form, host: event.target.value }); setError(''); }}
          />
        </label>
        <label className="codex-proxy-field">
          <span>{t('codex.proxy.port')}</span>
          <input
            value={form.port}
            disabled={locked}
            inputMode="numeric"
            placeholder="8080"
            onChange={(event) => { setForm({ ...form, port: event.target.value.replace(/[^\d]/g, '') }); setError(''); }}
          />
        </label>
      </div>
      <div className="codex-proxy-direct-row">
        <label className="codex-proxy-field">
          <span>{t('codex.proxy.username')}</span>
          <input
            value={form.username}
            disabled={locked}
            spellCheck={false}
            autoComplete="off"
            placeholder={reusableAuth ? '••••••••' : ''}
            onChange={(event) => {
              const username = event.target.value;
              setForm({ ...form, username });
              if (username) setClearAuth(false);
              setError('');
            }}
          />
        </label>
        <label className="codex-proxy-field">
          <span>{t('codex.proxy.password')}</span>
          <span className="ag-proxy-password">
            <input
              type={showPassword ? 'text' : 'password'}
              value={form.password}
              disabled={locked}
              autoComplete="new-password"
              placeholder={reusableAuth ? '••••••••' : ''}
              onChange={(event) => {
                const password = event.target.value;
                setForm({ ...form, password });
                if (password) setClearAuth(false);
                setError('');
              }}
            />
            <button
              type="button"
              className="btn btn-secondary compact"
              disabled={locked}
              aria-label={t(showPassword ? 'antigravity.proxy.hidePassword' : 'antigravity.proxy.showPassword')}
              aria-pressed={showPassword}
              onClick={() => setShowPassword((value) => !value)}
            >
              {showPassword ? <EyeOff size={15} /> : <Eye size={15} />}
            </button>
          </span>
        </label>
      </div>
      {reusableAuth && (
        <div className="codex-proxy-account-check-actions">
          <span className="codex-proxy-page-note">{t('antigravity.proxy.directAuthSaved')}</span>
          <button
            type="button"
            className="btn btn-secondary compact"
            disabled={locked}
            onClick={() => { setClearAuth(true); setForm({ ...form, username: '', password: '' }); setError(''); }}
          >
            {t('common.clear')}
          </button>
        </div>
      )}
      {form.password && !form.username && (
        <p className="codex-proxy-page-note" role="alert">{t('antigravity.proxy.directAuthRequired')}</p>
      )}
      <p className="codex-proxy-page-note">{t('antigravity.proxy.directHint')}</p>
    </div>
  ) : undefined;

  const bodyFooter = !loading && view && !resources ? (
    <>
      {result && (
        <output className="codex-proxy-check-result" aria-live="polite">
          <ShieldCheck size={18} />
          <div>
            <strong>{t('codex.proxy.testPassed')}</strong>
            <span>{result.protocol} · {result.ip} · {result.latencyMs} ms</span>
            <span>{t('codex.proxy.draftTested')}</span>
          </div>
        </output>
      )}
      {mode === 'independent' && <p className="codex-proxy-page-note">{t('antigravity.proxy.quotaHint')}</p>}
      <p className="codex-proxy-page-note">{t('antigravity.proxy.restartHint')}</p>
      <p className="codex-proxy-page-note">{t('codex.proxy.unified.restartHint')}</p>
      <p className="codex-proxy-page-note">{t('antigravity.proxy.hostHint')}</p>
    </>
  ) : undefined;

  const extraActions = !loading && view && !resources && mode === 'independent' && source === 'resource' && sources.length > 0 ? (
    <>
      <button type="button" className="btn btn-secondary compact" disabled={locked || selections === null} onClick={() => void probe()}>
        {testing ? <RefreshCw size={14} className="loading-spinner" /> : <Activity size={14} />}
        {t(testing ? 'codex.proxy.testing' : 'codex.proxy.test')}
      </button>
      {testing && (
        <button
          type="button"
          className="btn btn-secondary compact"
          onClick={() => { if (requestId.current) void cancelProxyCatalog(requestId.current).catch(() => {}); }}
        >
          {t('codex.proxy.cancelCheck')}
        </button>
      )}
      <button type="button" className="btn btn-secondary compact" disabled={locked} onClick={openResources}>
        {t('codex.proxy.manager.proxies')}
      </button>
    </>
  ) : undefined;

  const footerSummary = mode === 'follow'
    ? t('proxyManagement.inheritsPlatform')
    : mode === 'disabled'
      ? t('codex.proxy.modeDisabled')
      : source === 'direct'
        ? (form.host ? `${form.protocol.toUpperCase()} · ${form.host}${form.port ? `:${form.port}` : ''}` : t('antigravity.proxy.sourceDirect'))
        : undefined;

  return (
    <ProxySelectorDrawer
      title={accountLabel}
      subtitle={subtitle}
      platformBadge="Antigravity"
      accountNav={accountNav}
      modes={!loading && view && !resources ? modeOptions : undefined}
      activeMode={mode}
      onModeChange={(next) => {
        setMode(next as ExitMode);
        setResult(null);
        setError('');
        setSavedNotice('');
        latency.cancel();
      }}
      onClose={onClose}
      closeDisabled={busy || pending}
      errorMessage={error || (view?.error ? t('codex.proxy.unified.errorStale') : '')}
      statusNotice={
        savedNotice
          ? <><Check size={14} /><span>{savedNotice}</span></>
          : result
            ? <><ShieldCheck size={14} /><span>{t('codex.proxy.testPassed')} · {result.protocol} · {result.ip} · {result.latencyMs} ms</span></>
            : undefined
      }
      banner={banner}
      customBody={customBody}
      bodyFooter={bodyFooter}
      sources={sources}
      catalogLoading={catalogLoading}
      catalogError={catalogError ? t(catalogError) : ''}
      onRetryCatalog={() => setCatalogRevision((value) => value + 1)}
      onGoResources={openResources}
      sourceId={choice.sourceId}
      itemId={choice.itemId}
      groupId={choice.groupId}
      selections={choice.selections}
      onSourceChange={(sourceId) => {
        const preset = sourceDefaultDraft(catalog.sources.find((entry) => entry.id === sourceId));
        select({
          sourceId,
          itemId: preset?.itemId ?? '',
          groupId: preset?.groupId ?? '',
          selections: preset?.selections ?? {},
        });
      }}
      onSelectItem={(nextId, nextGroup, nextSels, opts) => {
        void handleSelectItem(nextId, nextGroup, nextSels, opts);
      }}
      onCatalogChange={setCatalog}
      onPendingChange={setPending}
      latency={latency}
      nodeOccupancy={effectiveOccupancy}
      currentAccountLabel={accountLabel}
      selectionBusy={busy}
      footerSummary={footerSummary}
      instantApplySupported={!loading && Boolean(view) && !resources && mode === 'independent' && source === 'resource'}
      instantApply={instantApply}
      onInstantApplyChange={setInstantApply}
      canSave={!resources && canSave}
      saving={busy}
      onSave={!resources ? () => void submit() : undefined}
      extraActions={extraActions}
    />
  );
}
