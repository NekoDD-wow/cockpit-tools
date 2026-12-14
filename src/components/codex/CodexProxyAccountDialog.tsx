import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { useTranslation } from 'react-i18next';
import { isWindowsRuntime } from '../../utils/windowsOperationError';
import { isPlatformRuntimeSupported } from '../../utils/platformRuntimeSupport';
import { Activity, Check, RefreshCw, ShieldCheck, StickyNote, X } from 'lucide-react';
import type { CodexAccount } from '../../types/codex';
import { proxySummary } from '../../utils/codexProxyPresentation';
import { defaultProxySelections, sourceDefaultDraft } from '../../utils/codexProxySelection';
import { proxySourceInspectable } from '../../utils/codexProxyPickerModel';
import { executeProxyBatch, proxyBatchCompletedSuccessfully, type BatchBindResult } from '../../utils/codexProxyBatch';
import { summarizeProxyBatch, unifiedProxyActive } from '../../utils/codexProxyDraft';
import { proxyErrorKey } from '../../services/codexAccountProxyService';
import {
  bindProxyCatalog,
  catalogErrorKey,
  type ProxyCatalogSelections,
} from '../../services/codexProxyCatalogService';
import {
  applyCodexProxyAccountSnapshot,
  CODEX_API_SERVICE_PROXY_TARGET,
  getCodexProxyTarget,
  isCodexProxyTarget,
  updateCodexProxyAccount,
  type CodexProxyTargetAccount,
} from '../../services/codexProxyTargetService';
import { useCodexAccountStore } from '../../stores/useCodexAccountStore';
import { ModalErrorMessage } from '../ModalErrorMessage';
import { useEscCloseTopmost } from '../../hooks/useEscClose';
import { useModalScrollLock } from '../../hooks/useModalScrollLock';
import { useModalFocusTrap } from '../../hooks/useModalFocusTrap';
import { CodexProxyEnvEditor } from './CodexProxyEnvEditor';
import { CodexProxyCountryGuard } from './CodexProxyCountryGuard';
import { CodexProxyRecentRequests } from './CodexProxyRecentRequests';
import { CodexProxyRuntimeStatusPanel, useCodexProxyRuntimeStatus } from './CodexProxyRuntimeStatus';
import { CodexProxyActivityPanel } from './CodexProxyActivityPanel';
import { ProxyTunStatusBanner } from './ProxyTunStatusBanner';
import {
  ProxySelectorDrawer,
  type NodeOccupancyMap,
  type ProxyDrawerAccountNav,
  type ProxyDrawerModeOption,
} from './ProxySelectorDrawer';
import { useProxyLatency } from './useProxyLatency';
import { useCodexProxyAccountName, useCodexProxyExitEditor } from './useCodexProxyExitEditor';
import { useCodexProxyWorkspace } from './CodexProxyWorkspaceContext';
import '../../styles/pages/codex-proxy-accounts.css';
import '../../styles/pages/codex-proxy-resources.css';
import '../../styles/pages/codex-proxy-drawer.css';

type CodexDialogMode = 'follow' | 'independent' | 'disabled' | 'client';

/** An account's saved exit and its draft are kept separate until Save (or Instant Apply). */
export function CodexProxyAccountDialog({
  accountId,
  initialTab,
  initialMode,
  onResources,
  onClose,
  onApplied,
  accountNav,
  nodeOccupancy,
  platformBadge,
}: {
  accountId: string;
  initialTab: 'edit' | 'details';
  initialMode?: CodexDialogMode;
  onResources?: () => void;
  onClose: () => void;
  onApplied: (account: CodexAccount) => void;
  accountNav?: ProxyDrawerAccountNav;
  nodeOccupancy?: NodeOccupancyMap;
  platformBadge?: ReactNode;
}) {
  const { t } = useTranslation();
  const editor = useCodexProxyExitEditor(accountId);
  const { catalog, catalogLoading, catalogError, reloadCatalog, acceptCatalog, unified, unifiedErrorKey, reloadUnified, goSection } = useCodexProxyWorkspace();
  const resolveName = useCodexProxyAccountName();
  const supportsLaunchPolicy = isWindowsRuntime() || isPlatformRuntimeSupported('macos-only');
  const [tab, setTab] = useState(initialTab);
  const [mode, setMode] = useState<CodexDialogMode>(() =>
    initialMode ?? (editor.clientDefaults ? 'client' : editor.proxyDisabled ? 'disabled' : editor.bound ? 'independent' : 'follow'),
  );
  const [envRevision, setEnvRevision] = useState(0);
  const [envDirty, setEnvDirty] = useState(false);
  const [noteOpen, setNoteOpen] = useState(false);
  const [submitted, setSubmitted] = useState(false);
  const [catalogPending, setCatalogPending] = useState(false);
  const [instantApply, setInstantApply] = useState(false);
  const [instantSaving, setInstantSaving] = useState(false);
  const [instantError, setInstantError] = useState('');
  const [instantNotice, setInstantNotice] = useState('');

  const previousAccountId = useRef(accountId);
  const previousBusy = useRef(editor.busy);
  const applied = useRef(onApplied);
  applied.current = onApplied;
  const closeAfterSave = useRef(onClose);
  closeAfterSave.current = onClose;
  const liveAccountId = useRef(accountId);
  liveAccountId.current = accountId;

  const availableSources = useMemo(() => catalog.sources.filter(proxySourceInspectable), [catalog]);
  const activeSource = useMemo(
    () => availableSources.find((entry) => entry.id === editor.sourceId) ?? availableSources[0],
    [availableSources, editor.sourceId],
  );
  const latency = useProxyLatency(activeSource);
  const saving = editor.busy === 'save' || editor.busy === 'unbind' || instantSaving;
  const measuring = Boolean(editor.busy) || catalogPending || instantSaving;
  const runtime = useCodexProxyRuntimeStatus(accountId, editor.savedBinding, tab === 'edit' && editor.saved);
  const activeUnified = unifiedProxyActive(unified);
  const sharedLabel = unified?.binding ? [unified.binding.sourceName, unified.binding.name, unified.binding.selectedName].filter(Boolean).join(' · ') : '';
  const effectiveLabel = editor.clientDefaults ? t('codex.proxy.modeClient') : editor.proxyDisabled ? t('codex.proxy.modeDisabled') : editor.bound ? proxySummary(editor.savedBinding) : activeUnified ? sharedLabel : t('codex.proxy.modeDefault');
  const targetReady = Boolean(editor.account) && !(editor.account as CodexProxyTargetAccount)?.proxyTargetLoading && !(editor.account as CodexProxyTargetAccount)?.proxyTargetError;
  // NEVER block Save while latency.running is true!
  const canSave = targetReady && !measuring && (
    mode === 'client' ? !editor.clientDefaults
      : mode === 'disabled' ? !editor.proxyDisabled
        : mode === 'follow' ? (editor.bound || editor.proxyDisabled || editor.clientDefaults) && Boolean(unified) && !unifiedErrorKey
          : editor.selectionReady && !editor.saved
  );

  // Sync mode when switching accounts via Prev/Next without losing the latency cache.
  useEffect(() => {
    if (previousAccountId.current !== accountId) {
      previousAccountId.current = accountId;
      setSubmitted(false);
      setInstantError('');
      setInstantNotice('');
      setMode(editor.clientDefaults ? 'client' : editor.proxyDisabled ? 'disabled' : editor.bound ? 'independent' : 'follow');
    }
  }, [accountId, editor.clientDefaults, editor.proxyDisabled, editor.bound]);

  useEffect(() => {
    if ((previousBusy.current === 'save' || previousBusy.current === 'unbind') && !editor.busy && !editor.error && editor.account) {
      applied.current({
        ...editor.account,
        egress_proxy: editor.savedBinding,
        egress_proxy_disabled: editor.proxyDisabled,
        egress_proxy_client_defaults: editor.clientDefaults,
      });
      closeAfterSave.current();
    }
    previousBusy.current = editor.busy;
  }, [editor.account, editor.busy, editor.error, editor.savedBinding, editor.proxyDisabled, editor.clientDefaults]);

  const chooseMode = useCallback((nextId: string) => {
    const next = nextId as CodexDialogMode;
    setMode(next);
    setSubmitted(false);
    setInstantError('');
    setInstantNotice('');
    editor.select({ sourceId: editor.sourceId, itemId: editor.itemId, groupId: editor.groupId, selections: editor.selections });
  }, [editor]);

  const submit = useCallback(() => {
    setSubmitted(true);
    setInstantError('');
    setInstantNotice('');
    if (mode === 'independent') editor.save();
    else editor.unbind(mode === 'disabled', mode === 'client');
  }, [mode, editor]);

  const chooseSource = useCallback((id: string) => {
    const preset = sourceDefaultDraft(catalog.sources.find((entry) => entry.id === id));
    editor.select({ sourceId: id, itemId: preset?.itemId ?? '', groupId: preset?.groupId ?? '', selections: preset?.selections ?? {} });
    setSubmitted(false);
    setInstantError('');
    setInstantNotice('');
  }, [catalog.sources, editor]);

  const handleSelectItem = useCallback(async (
    nextItemId: string,
    nextGroupId: string,
    nextSelections?: ProxyCatalogSelections,
    options?: { instant?: boolean },
  ) => {
    const targetSourceId = activeSource?.id || '';
    const resolvedInputSelections = nextSelections ?? {};
    setSubmitted(false);
    setInstantError('');
    setInstantNotice('');
    editor.select({
      sourceId: targetSourceId,
      itemId: nextItemId,
      groupId: nextGroupId,
      selections: resolvedInputSelections,
    });

    if (!options?.instant || !targetReady || instantSaving) return;
    const source = catalog.sources.find((entry) => entry.id === targetSourceId);
    if (!source) return;
    const resolved = defaultProxySelections(source, nextItemId, resolvedInputSelections);
    if (resolved === null) return;

    const targetAccountId = accountId;
    setInstantSaving(true);
    try {
      const updated = await bindProxyCatalog(targetAccountId, targetSourceId, nextItemId, resolved, nextGroupId);
      applyCodexProxyAccountSnapshot(updated);
      applied.current(updated);
      if (liveAccountId.current === targetAccountId) {
        setInstantNotice(t('codex.proxy.saved'));
      }
    } catch (caught) {
      if (liveAccountId.current === targetAccountId) {
        setInstantError(t(catalogErrorKey(caught)));
      }
    } finally {
      if (liveAccountId.current === targetAccountId) {
        setInstantSaving(false);
      }
    }
  }, [editor, activeSource, targetReady, instantSaving, catalog.sources, accountId, t]);

  const modeOptions = useMemo<ProxyDrawerModeOption[]>(() => {
    const list: CodexDialogMode[] = ['follow', 'independent', 'client', 'disabled'];
    return list
      .filter((value) => value !== 'client' || supportsLaunchPolicy)
      .map((value) => ({
        id: value,
        label: t(
          value === 'client' ? 'codex.proxy.modeClient'
            : value === 'disabled' ? 'codex.proxy.modeDisabled'
              : value === 'follow' ? 'codex.proxy.managerAccounts.following'
                : 'codex.proxy.modeIndependent',
        ),
        hint: t(
          value === 'client' ? 'codex.proxy.clientHint'
            : value === 'disabled' ? 'codex.proxy.disabledHint'
              : value === 'follow' ? (activeUnified ? 'codex.proxy.managerAccounts.followHint' : 'proxyManagement.inheritsPlatformHint')
                : 'codex.proxy.managerAccounts.independentHint',
        ),
        disabled: measuring,
      }));
  }, [supportsLaunchPolicy, t, activeUnified, measuring]);

  const accountDisplayName = resolveName(editor.account);
  const topError = instantError || editor.error || (editor.account?.egress_proxy_error ? t(proxyErrorKey(editor.account.egress_proxy_error)) : '');
  const statusNotice = instantNotice
    ? <><Check size={14} /><span>{instantNotice}</span></>
    : submitted && editor.notice
      ? <><Check size={14} /><span>{t('codex.proxy.saved')}</span></>
      : editor.result
        ? <><ShieldCheck size={14} /><span>{t('codex.proxy.testPassed')} · {editor.result.protocol} · {editor.result.ip} · {editor.result.latencyMs} ms</span></>
        : undefined;

  const headerTabs = (
    <div className="codex-proxy-account-dialog-tabs" role="tablist" aria-label={t('codex.proxy.accounts.title')}>
      {(['edit', 'details'] as const).map((value) => (
        <button
          type="button"
          key={value}
          role="tab"
          aria-selected={tab === value}
          className={`btn btn-secondary compact${tab === value ? ' active' : ''}`}
          disabled={measuring}
          onClick={() => { setTab(value); editor.clearError(); setInstantError(''); }}
        >
          {t(value === 'edit' ? 'codex.proxy.managerAccounts.change' : 'codex.proxy.managerAccounts.details')}
        </button>
      ))}
    </div>
  );

  const banner = (
    <>
      {(editor.account as CodexProxyTargetAccount)?.proxyTargetError && (
        <button type="button" className="btn btn-secondary compact" onClick={() => { void getCodexProxyTarget(accountId).catch(() => {}); }}>
          {t('common.retry')}
        </button>
      )}
      {editor.account?.egress_proxy_legacy_bound && <p className="codex-proxy-page-note">{t('codex.proxy.legacyBoundHint')}</p>}
      {editor.account && isCodexProxyTarget(editor.account) && <p className="codex-proxy-page-note">{t('codex.proxy.cardScopeHint')}</p>}
    </>
  );

  const customBody = tab === 'details' ? (
    <div className="codex-proxy-account-details">
      <CodexProxyRuntimeStatusPanel accountId={accountId} revision={editor.savedBinding} desktopOnly={accountId === CODEX_API_SERVICE_PROXY_TARGET} />
      <div className="codex-proxy-account-check-actions">
        <button type="button" className="btn btn-secondary compact" disabled={measuring || !editor.bound} onClick={() => editor.test()}>
          {editor.testing ? <RefreshCw size={15} className="loading-spinner" /> : <Activity size={15} />}
          {t('codex.proxy.test')}
        </button>
        {editor.testing && (
          <button type="button" className="btn btn-secondary compact" onClick={editor.cancelTest}>
            {t('codex.proxy.cancelCheck')}
          </button>
        )}
        {accountId !== '__api_service__' && (
          <button type="button" className="btn btn-secondary compact" disabled={measuring} onClick={() => setNoteOpen(true)}>
            <StickyNote size={15} />{t('codex.proxy.accounts.note')}
          </button>
        )}
        {editor.account?.account_note?.trim() && (
          <span className="codex-proxy-account-note-preview">{editor.account.account_note.trim()}</span>
        )}
      </div>
      <CodexProxyRecentRequests inModal accountId={accountId} revision={JSON.stringify(editor.savedBinding)} />
      <CodexProxyActivityPanel inModal accountId={accountId} probeResult={editor.result && editor.resultScope === 'saved' ? editor.result : undefined} />
      <p className="codex-proxy-page-note">{t('codex.proxy.runtimeHint')}</p>
      <ProxyTunStatusBanner compact />
    </div>
  ) : mode === 'client' ? (
    <CodexProxyEnvEditor
      key={`env:${accountId}`}
      accountId={accountId}
      disabled={measuring || !targetReady}
      onDirtyChange={setEnvDirty}
      onSaved={() => setEnvRevision((value) => value + 1)}
    />
  ) : mode === 'disabled' ? (
    <div className="codex-proxy-account-follow-preview">
      <ShieldCheck size={21} />
      <div>
        <span>{t('codex.proxy.modeDisabled')}</span>
        <strong>{t('codex.proxy.disabledWarning')}</strong>
      </div>
    </div>
  ) : mode === 'follow' ? (
    <div className="codex-proxy-account-follow-preview">
      <ShieldCheck size={21} />
      <div>
        <span>{t('codex.proxy.managerAccounts.proxy')}</span>
        <strong>{unifiedErrorKey ? t(unifiedErrorKey) : !unified ? t('common.loading') : activeUnified ? sharedLabel : t('codex.proxy.modeDefault')}</strong>
        {unifiedErrorKey && (
          <button type="button" className="btn btn-secondary compact" onClick={reloadUnified}>
            {t('common.retry')}
          </button>
        )}
      </div>
    </div>
  ) : undefined;

  const bodyFooter = (
    <>
      {editor.result && (
        <output className="codex-proxy-check-result" aria-live="polite">
          <ShieldCheck size={18} />
          <div>
            <strong>{t('codex.proxy.testPassed')}</strong>
            <span>{editor.result.protocol} · {editor.result.ip} · {editor.result.latencyMs} ms</span>
            {editor.resultScope === 'selection' && <span>{t('codex.proxy.draftTested')}</span>}
            <time dateTime={new Date(editor.result.checkedAt).toISOString()}>
              {new Date(editor.result.checkedAt).toLocaleString()}
            </time>
          </div>
        </output>
      )}
      {tab === 'edit' && (
        <>
          <p className="codex-proxy-page-note">{t('codex.proxy.restartHint')}</p>
          {supportsLaunchPolicy && (
            <CodexProxyCountryGuard
              key={`country:${accountId}`}
              revision={envRevision}
              routeDirty={canSave || (mode === 'client' && envDirty)}
              accountId={accountId}
              disabled={measuring || !targetReady}
            />
          )}
        </>
      )}
      {(tab === 'details' || mode === 'independent') && (
        <p className="codex-proxy-page-note">{t('codex.proxy.testNotice')}</p>
      )}
    </>
  );

  const extraActions = tab === 'edit' && mode === 'independent' ? (
    <>
      <button
        type="button"
        className="btn btn-secondary compact"
        disabled={measuring || (!editor.selectionReady && !editor.bound)}
        onClick={() => editor.test()}
      >
        {editor.testing ? <RefreshCw size={14} className="loading-spinner" /> : <Activity size={14} />}
        {t(editor.testing ? 'codex.proxy.testing' : 'codex.proxy.test')}
      </button>
      {editor.testing && (
        <button type="button" className="btn btn-secondary compact" onClick={editor.cancelTest}>
          {t('codex.proxy.cancelCheck')}
        </button>
      )}
    </>
  ) : undefined;

  const footerSummary = tab === 'details'
    ? effectiveLabel
    : mode === 'follow'
      ? t('codex.proxy.managerAccounts.following')
      : mode === 'disabled'
        ? t('codex.proxy.modeDisabled')
        : mode === 'client'
          ? t('codex.proxy.modeClient')
          : undefined;

  return (
    <>
      <ProxySelectorDrawer
        title={accountDisplayName}
        subtitle={effectiveLabel}
        platformBadge={platformBadge ?? 'Codex'}
        accountNav={accountNav}
        headerTabs={headerTabs}
        modes={tab === 'edit' ? modeOptions : undefined}
        activeMode={mode}
        onModeChange={chooseMode}
        onClose={onClose}
        closeDisabled={(Boolean(editor.busy) && !editor.testing) || instantSaving}
        escEnabled={!noteOpen}
        focusTrapActive={!noteOpen}
        errorMessage={topError}
        statusNotice={statusNotice}
        banner={banner}
        customBody={customBody}
        bodyFooter={bodyFooter}
        sources={availableSources}
        catalogLoading={catalogLoading}
        catalogError={catalogError}
        onRetryCatalog={reloadCatalog}
        onGoResources={() => {
          onClose();
          if (onResources) onResources();
          else goSection('resources');
        }}
        sourceId={editor.sourceId}
        itemId={editor.itemId}
        groupId={editor.groupId}
        selections={editor.selections}
        onSourceChange={chooseSource}
        onSelectItem={(nextId, nextGroup, nextSels, opts) => {
          void handleSelectItem(nextId, nextGroup, nextSels, opts);
        }}
        onCatalogChange={acceptCatalog}
        onPendingChange={setCatalogPending}
        latency={latency}
        nodeOccupancy={nodeOccupancy}
        currentAccountLabel={accountDisplayName}
        selectionBusy={Boolean(editor.busy) || instantSaving}
        runtimeStatus={runtime.status}
        footerSummary={footerSummary}
        instantApplySupported={tab === 'edit' && mode === 'independent'}
        instantApply={instantApply}
        onInstantApplyChange={setInstantApply}
        canSave={tab === 'edit' ? canSave : false}
        saving={saving}
        onSave={tab === 'edit' ? submit : undefined}
        extraActions={extraActions}
      />
      {noteOpen && editor.account && (
        <CodexProxyNoteDialog account={editor.account} onClose={() => setNoteOpen(false)} />
      )}
    </>
  );
}

/** Restoring shared defaults is a partial-success operation; failures remain in this dialog. */
export function CodexProxyFollowDialog({ accounts, onApplied, onClose }: {
  accounts: CodexAccount[]; onApplied: (account: CodexAccount) => void; onClose: () => void;
}) {
  const { t } = useTranslation();
  const dialog = useRef<HTMLDivElement>(null);
  const [targets] = useState(() => accounts.map((account) => ({ account, willOverwrite: true })));
  const [results, setResults] = useState<BatchBindResult[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const cancelled = useRef(false);
  const running = useRef(false);
  const mounted = useRef(true);
  const resolveName = useCodexProxyAccountName();
  const summary = summarizeProxyBatch(results, accounts);
  const remaining = targets.filter((entry) => !results.some((result) => result.accountId === entry.account.id && result.ok));
  useEscCloseTopmost(true, () => { if (!busy) onClose(); }, dialog);
  useModalScrollLock(true);
  useModalFocusTrap(dialog, true);
  useEffect(() => { mounted.current = true; return () => { mounted.current = false; cancelled.current = true; }; }, []);
  const run = async () => {
    if (running.current || remaining.length === 0) return;
    running.current = true; cancelled.current = false; setBusy(true); setError('');
    const complete = results.filter((entry) => entry.ok);
    try {
      let completed: BatchBindResult[] = [];
      await executeProxyBatch(remaining, {
        cancelled: () => cancelled.current,
        bind: (entry) => updateCodexProxyAccount(entry.id),
        applied: onApplied,
        errorKey: proxyErrorKey,
        progress: (next) => {
          completed = next;
          if (!mounted.current) return;
          const combined = [...complete, ...next];
          setResults(combined);
          if (combined.some((entry) => !entry.ok)) setError(t('codex.proxy.accounts.batchFailedHint'));
        },
      });
      if (mounted.current && proxyBatchCompletedSuccessfully(completed, remaining.length, cancelled.current)) onClose();
    } catch (caught) { if (mounted.current) setError(t(proxyErrorKey(caught))); }
    finally { running.current = false; if (mounted.current) setBusy(false); }
  };
  return createPortal(<div className="modal-overlay codex-proxy-account-dialog-overlay">
    <div className="modal codex-proxy-follow-dialog" ref={dialog} role="dialog" aria-modal="true" aria-labelledby="codex-proxy-follow-title" tabIndex={-1}>
      <header className="modal-header"><h2 id="codex-proxy-follow-title">{t('codex.proxy.managerAccounts.follow')}</h2>
        <button type="button" className="btn btn-secondary compact" disabled={busy} onClick={onClose} aria-label={t('common.close')}><X size={18} /></button></header>
      <div className="modal-body"><ModalErrorMessage message={error} /><p>{t('codex.proxy.managerAccounts.followConfirm', { count: targets.length })}</p>
        {results.length > 0 && <p role="status">{t('codex.proxy.batchResult', { success: summary.success, failed: summary.failed })}</p>}
        {summary.failed > 0 && <ul className="codex-proxy-account-follow-failures">{results.filter((entry) => !entry.ok).map((entry) => <li key={entry.accountId}>
          <strong>{resolveName(targets.find((target) => target.account.id === entry.accountId)?.account)}</strong><span>{t(entry.errorKey ?? 'codex.proxy.saveFailed')}</span>
        </li>)}</ul>}
      </div>
      <footer className="modal-footer"><button type="button" className="btn btn-secondary" onClick={() => busy ? cancelled.current = true : onClose()}>{t(busy ? 'common.cancel' : 'common.close')}</button>
        <button type="button" className="btn btn-primary" disabled={busy || remaining.length === 0} onClick={() => void run()}>
          {busy && <RefreshCw size={15} className="loading-spinner" />}{t('common.confirm')}</button></footer>
    </div>
  </div>, document.body);
}

/** The account note entry writes only the note field; the full note form stays in the account overview. */
function CodexProxyNoteDialog({ account, onClose }: { account: CodexAccount; onClose: () => void }) {
  const { t } = useTranslation();
  const dialog = useRef<HTMLDivElement>(null);
  const updateAccountNote = useCodexAccountStore((state) => state.updateAccountNote);
  const [note, setNote] = useState(account.account_note ?? '');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');

  useEscCloseTopmost(true, () => { if (!busy) onClose(); }, dialog);
  useModalScrollLock(true);
  useModalFocusTrap(dialog, true);

  const submit = async () => {
    if (busy) return;
    setBusy(true); setError(''); setNotice('');
    try {
      await updateAccountNote(account.id, { note });
      setNotice(t('codex.proxy.accounts.noteSaved'));
    } catch {
      setError(t('codex.proxy.accounts.noteFailed'));
    } finally {
      setBusy(false);
    }
  };

  return createPortal(<div className="modal-overlay codex-proxy-accounts-note-overlay">
    <div className="modal codex-proxy-accounts-note" ref={dialog} role="dialog" aria-modal="true"
      aria-labelledby="codex-proxy-accounts-note-title" tabIndex={-1}>
      <header className="modal-header">
        <div><h2 id="codex-proxy-accounts-note-title">{t('codex.proxy.accounts.noteTitle')}</h2>
          <p>{t('codex.proxy.accounts.noteHint')}</p></div>
        <button type="button" className="btn btn-secondary compact" disabled={busy} onClick={onClose} aria-label={t('common.close')}><X size={18} /></button>
      </header>
      <div className="modal-body">
        <ModalErrorMessage message={error} />
        <label className="codex-proxy-accounts-note-field"><span>{t('codex.accountNote.label')}</span>
          <textarea className="codex-proxy-accounts-note-input" value={note} disabled={busy}
            placeholder={t('codex.accountNote.placeholder')} onChange={(event) => setNote(event.target.value)} /></label>
        {notice && <p className="codex-proxy-page-note" role="status">{notice}</p>}
      </div>
      <footer className="modal-footer">
        <button type="button" className="btn btn-secondary" disabled={busy} onClick={onClose}>{t('common.close')}</button>
        <button type="button" className="btn btn-primary" disabled={busy} onClick={() => void submit()}>
          {busy ? <RefreshCw size={15} className="loading-spinner" /> : <Check size={15} />}{t('common.save')}</button>
      </footer>
    </div>
  </div>, document.body);
}
