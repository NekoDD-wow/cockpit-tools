import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { Activity, Check, RefreshCw, ShieldCheck } from 'lucide-react';
import type { AntigravityProxyView, antigravityProxyApi } from '../../services/antigravityProxyService';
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
import { proxySummary } from '../../utils/codexProxyPresentation';
import { CodexProxyResources } from '../codex/CodexProxyResources';
import { useProxyLatency } from '../codex/useProxyLatency';
import {
  ProxySelectorDrawer,
  type NodeOccupancyMap,
  type ProxyDrawerAccountNav,
  type ProxyDrawerModeOption,
} from './ProxySelectorDrawer';
import type { CodexProxyProbeResult } from '../../services/codexAccountProxyService';
import '../../styles/pages/codex-proxy-accounts.css';
import '../../styles/pages/codex-proxy-drawer.css';

type ProxyAccountBindingApi = Pick<typeof antigravityProxyApi, 'get' | 'bind' | 'clear'>;

export function PlatformAccountProxyDialog({
  accountId,
  accountName,
  api,
  onSaved,
  onClose,
  onGoResources,
  antigravity = false,
  platformBadge,
  accountNav,
  nodeOccupancy,
}: {
  accountId: string;
  accountName: string;
  api: ProxyAccountBindingApi;
  onSaved(view: AntigravityProxyView): void;
  onClose(): void;
  onGoResources?(): void;
  antigravity?: boolean;
  platformBadge?: ReactNode;
  accountNav?: ProxyDrawerAccountNav;
  nodeOccupancy?: NodeOccupancyMap;
}) {
  const { t } = useTranslation();
  const translate = useRef(t);
  translate.current = t;
  const [view, setView] = useState<AntigravityProxyView | null>(null);
  const [catalog, setCatalog] = useState<ProxyCatalog>({ sources: [] });
  const [loading, setLoading] = useState(true);
  const [revision, setRevision] = useState(0);
  const [catalogLoading, setCatalogLoading] = useState(true);
  const [catalogError, setCatalogError] = useState('');
  const [catalogRevision, setCatalogRevision] = useState(0);
  const [mode, setMode] = useState<'follow' | 'independent'>('follow');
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

  const restored = useMemo(() => restoreExitChoice(catalog, view?.binding), [catalog, view?.binding]);
  const choice = draft ?? restored;
  const sources = useMemo(() => catalog.sources.filter(proxySourceInspectable), [catalog]);
  const activeSource = useMemo(
    () => sources.find((entry) => entry.id === choice.sourceId) ?? sources[0],
    [sources, choice.sourceId],
  );
  const source = catalog.sources.find((entry) => entry.id === choice.sourceId);
  const selections = source ? defaultProxySelections(source, choice.itemId, choice.selections) : null;
  const latency = useProxyLatency(activeSource);
  const bound = Boolean(view?.binding || view?.legacyBound || view?.error);
  const unchanged = Boolean(view?.binding) && !view?.error && sameExitChoice(restored, choice);
  const locked = loading || busy || pending;
  // NEVER block Save while latency.running is true!
  const canSave = Boolean(view) && !locked && (
    mode === 'follow'
      ? bound
      : !catalogLoading && !catalogError && selections !== null && (!unchanged || draft !== null)
  );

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
    void api.get(accountId).then((saved) => {
      if (!current) return;
      setView(saved);
      onSaved(saved);
      setMode(saved.binding || saved.legacyBound || saved.error ? 'independent' : 'follow');
      setDraft(null);
    }).catch((caught) => {
      if (current) setError(translate.current(catalogErrorKey(caught)));
    }).finally(() => {
      if (current) setLoading(false);
    });
    return () => { current = false; };
  }, [accountId, api, revision, onSaved]);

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

  const reloadResources = () => {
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
      const updated = await api.bind(accountId, targetSourceId, nextItemId, resolved, nextGroupId);
      if (live.current) {
        setView(updated);
        onSaved(updated);
        setDraft(null);
        setSavedNotice(t('codex.proxy.saved'));
      }
    } catch (caught) {
      if (live.current) setError(t(catalogErrorKey(caught)));
    } finally {
      operation.current = false;
      if (live.current) setBusy(false);
    }
  }, [activeSource, select, loading, pending, catalog.sources, latency, api, accountId, onSaved, t]);

  const submit = async () => {
    if (!canSave || operation.current) return;
    operation.current = true;
    setBusy(true);
    setError('');
    setSavedNotice('');
    latency.cancel();
    try {
      const updated = mode === 'follow'
        ? await api.clear(accountId)
        : await api.bind(accountId, choice.sourceId, choice.itemId, selections!, choice.groupId);
      onSaved(updated);
      if (live.current) onClose();
    } catch (caught) {
      if (live.current) setError(t(catalogErrorKey(caught)));
    } finally {
      operation.current = false;
      if (live.current) setBusy(false);
    }
  };

  const probe = async () => {
    if (operation.current || !selections || !source) return;
    operation.current = true;
    setBusy(true);
    setTesting(true);
    setError('');
    setResult(null);
    latency.cancel();
    const id = safeRandomUuid();
    requestId.current = id;
    try {
      const checked = await probeProxyCatalog(id, source.id, choice.itemId, selections);
      if (live.current) setResult(checked);
    } catch (caught) {
      if (live.current) setError(t(catalogErrorKey(caught)));
    } finally {
      requestId.current = null;
      operation.current = false;
      if (live.current) {
        setBusy(false);
        setTesting(false);
      }
    }
  };

  const subtitle = view?.binding
    ? proxySummary(view.binding)
    : view?.legacyBound
      ? t('codex.proxy.legacyBoundHint')
      : t('proxyManagement.inheritsPlatform');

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
  ], [t, locked]);

  const customBody = loading ? (
    <p role="status">{t('common.loading')}</p>
  ) : !view ? (
    <button type="button" className="btn btn-secondary" onClick={() => setRevision((value) => value + 1)}>
      {t('common.retry')}
    </button>
  ) : resources ? (
    <>
      <button type="button" className="btn btn-secondary compact" onClick={() => { setResources(false); reloadResources(); }}>
        {t('common.back')}
      </button>
      <CodexProxyResources
        onBindingsChanged={async () => reloadResources()}
        onCatalogChange={setCatalog}
        onAssign={(sourceId, itemId, selected, groupId, next) => {
          setCatalog(next);
          setMode('independent');
          setDraft({ sourceId, itemId, selections: selected, groupId });
          setResources(false);
        }}
      />
    </>
  ) : mode === 'follow' ? (
    <div className="codex-proxy-account-follow-preview">
      <ShieldCheck size={21} />
      <div>
        <span>{t('proxyManagement.platformProxy')}</span>
        <strong>{t('proxyManagement.inheritsPlatformHint')}</strong>
      </div>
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
      {antigravity && mode === 'independent' && (
        <p className="codex-proxy-page-note">{t('antigravity.proxy.quotaHint')}</p>
      )}
      {antigravity && <p className="codex-proxy-page-note">{t('antigravity.proxy.restartHint')}</p>}
      <p className="codex-proxy-page-note">{t('codex.proxy.unified.restartHint')}</p>
      {antigravity && <p className="codex-proxy-page-note">{t('antigravity.proxy.hostHint')}</p>}
    </>
  ) : undefined;

  const extraActions = !loading && view && !resources && mode === 'independent' && sources.length > 0 ? (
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
      <button
        type="button"
        className="btn btn-secondary compact"
        disabled={locked}
        onClick={() => (onGoResources ? onGoResources() : setResources(true))}
      >
        {t('codex.proxy.manager.proxies')}
      </button>
    </>
  ) : undefined;

  return (
    <ProxySelectorDrawer
      title={accountName}
      subtitle={subtitle}
      platformBadge={platformBadge}
      accountNav={accountNav}
      modes={!loading && view && !resources ? modeOptions : undefined}
      activeMode={mode}
      onModeChange={(next) => {
        setMode(next as 'follow' | 'independent');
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
      customBody={customBody}
      bodyFooter={bodyFooter}
      sources={sources}
      catalogLoading={catalogLoading}
      catalogError={catalogError ? t(catalogError) : ''}
      onRetryCatalog={() => setCatalogRevision((value) => value + 1)}
      onGoResources={() => (onGoResources ? onGoResources() : setResources(true))}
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
      nodeOccupancy={nodeOccupancy}
      currentAccountLabel={accountName}
      selectionBusy={busy}
      footerSummary={mode === 'follow' ? t('proxyManagement.inheritsPlatform') : undefined}
      instantApplySupported={!loading && Boolean(view) && !resources && mode === 'independent'}
      instantApply={instantApply}
      onInstantApplyChange={setInstantApply}
      canSave={!resources && canSave}
      saving={busy}
      onSave={!resources ? () => void submit() : undefined}
      extraActions={extraActions}
    />
  );
}
