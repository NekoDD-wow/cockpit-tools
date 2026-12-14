import { useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Activity, RefreshCw, ShieldCheck, TriangleAlert } from 'lucide-react';
import type { CodexAccount } from '../../types/codex';
import { preflightCodexProxyEngine } from '../../services/codexProxyEngineService';
import {
  bindProxyCatalog,
  cancelProxyCatalog,
  catalogErrorKey,
  probeProxyCatalog,
  type ProxyCatalog,
  type ProxyCatalogSelections,
} from '../../services/codexProxyCatalogService';
import { updateCodexProxyAccount } from '../../services/codexProxyTargetService';
import { proxyErrorKey, type CodexProxyProbeResult } from '../../services/codexAccountProxyService';
import { safeRandomUuid } from '../../utils/codexProxyLatency';
import { defaultProxySelections, sourceDefaultDraft } from '../../utils/codexProxySelection';
import { proxySourceInspectable } from '../../utils/codexProxyPickerModel';
import {
  batchBindSkipped,
  batchBindSummary,
  batchBindTargets,
  executeProxyBatch,
  proxyBatchCompletedSuccessfully,
  type BatchBindResult,
} from '../../utils/codexProxyBatch';
import {
  ProxySelectorDrawer,
  type NodeOccupancyMap,
  type OneToOneDistributionPlan,
} from './ProxySelectorDrawer';
import { useProxyLatency } from './useProxyLatency';
import '../../styles/pages/codex-proxy-preview.css';
import '../../styles/pages/codex-proxy-batch.css';
import '../../styles/pages/codex-proxy-drawer.css';

interface Props {
  /** The accounts picked on the page; binding only ever touches this list. */
  accounts: CodexAccount[];
  catalog: ProxyCatalog;
  onCatalogChange?: (catalog: ProxyCatalog) => void;
  initialSourceId?: string;
  initialItemId?: string;
  initialGroupId?: string;
  initialSelections?: ProxyCatalogSelections;
  resolveDisplayName: (account: CodexAccount) => string;
  savedValue: (account: CodexAccount) => CodexAccount['egress_proxy'];
  nodeOccupancy?: NodeOccupancyMap;
  onClose: () => void;
  /** Feeds the page's optimistic overrides; the account store stays the source of truth. */
  onApplied: (account: CodexAccount) => void;
}

/**
 * Batch account proxy drawer:
 * 1. Assign all selected accounts to one node or policy group
 * 2. Auto-distribute 1-to-1 across lowest-latency healthy unused nodes (avoiding IP collisions)
 * 3. Set all Direct / Clear proxy bindings
 */
export function CodexProxyBatchBindDialog({
  accounts,
  catalog,
  initialSourceId,
  initialItemId,
  initialGroupId,
  initialSelections,
  resolveDisplayName,
  savedValue,
  nodeOccupancy,
  onClose,
  onApplied,
  onCatalogChange,
}: Props) {
  const { t } = useTranslation();
  const requestId = useRef<string | null>(null);
  const cancelled = useRef(false);
  const mounted = useRef(false);
  const running = useRef(false);
  const availableSources = useMemo(() => catalog.sources.filter(proxySourceInspectable), [catalog]);
  const initialSource = availableSources.find((entry) => entry.id === initialSourceId) ?? availableSources[0];
  const initialDefault = useMemo(() => sourceDefaultDraft(initialSource), [initialSource]);
  const [sourceId, setSourceId] = useState(initialSourceId ?? initialSource?.id ?? '');
  const [itemId, setItemId] = useState(initialItemId ?? initialDefault?.itemId ?? '');
  const [groupId, setGroupId] = useState(initialGroupId ?? initialDefault?.groupId ?? '');
  const [selectedChoices, setSelectedChoices] = useState<ProxyCatalogSelections>(initialSelections ?? initialDefault?.selections ?? {});
  const [busy, setBusy] = useState(false);
  const [progress, setProgress] = useState<{ current: number; total: number } | null>(null);
  const [testing, setTesting] = useState(false);
  const [catalogPending, setCatalogPending] = useState(false);
  const [probe, setProbe] = useState<CodexProxyProbeResult | null>(null);
  const [error, setError] = useState('');
  const [results, setResults] = useState<BatchBindResult[]>([]);

  const source = availableSources.find((entry) => entry.id === sourceId) ?? availableSources[0];
  const latency = useProxyLatency(source);
  const selected = source?.nodes.find((entry) => entry.id === itemId) ?? source?.groups.find((entry) => entry.id === itemId);
  const selections = useMemo(
    () => (source ? defaultProxySelections(source, itemId, selectedChoices) : null),
    [source, itemId, selectedChoices],
  );
  const ready = Boolean(selected?.supported) && selections !== null;
  const targets = useMemo(
    () => (source && ready ? batchBindTargets(accounts, savedValue, source.id, itemId, groupId, selections ?? undefined) : []),
    [accounts, savedValue, source, itemId, groupId, ready, selections],
  );
  const skipped = useMemo(
    () => (source ? batchBindSkipped(accounts, savedValue, source.id, itemId, groupId, selections ?? undefined) : { same: 0 }),
    [accounts, savedValue, source, itemId, groupId, selections],
  );
  const overwrite = targets.filter((entry) => entry.willOverwrite).length;
  const summary = batchBindSummary(results);
  const accountIds = useMemo(() => accounts.map((entry) => entry.id), [accounts]);

  useEffect(() => {
    mounted.current = true;
    cancelled.current = false;
    return () => {
      mounted.current = false;
      cancelled.current = true;
      if (requestId.current) void cancelProxyCatalog(requestId.current).catch(() => {});
    };
  }, []);

  useEffect(() => {
    if (source && source.id !== sourceId) setSourceId(source.id);
  }, [source, sourceId]);

  const chooseSource = (next: string) => {
    const prefill = sourceDefaultDraft(availableSources.find((entry) => entry.id === next));
    setSourceId(next);
    setItemId(prefill?.itemId ?? '');
    setGroupId(prefill?.groupId ?? '');
    setSelectedChoices(prefill?.selections ?? {});
    setProbe(null);
    setError('');
    setResults([]);
  };

  const chooseItem = (next: string, nextGroup: string, nextSelections?: ProxyCatalogSelections) => {
    setItemId(next);
    setGroupId(nextGroup);
    setSelectedChoices(nextSelections ?? {});
    setProbe(null);
    setError('');
    setResults([]);
  };

  const checkNode = async () => {
    if (!source || running.current || requestId.current || !ready) return;
    const id = safeRandomUuid();
    requestId.current = id;
    setTesting(true);
    setError('');
    setProbe(null);
    try {
      const checked = await probeProxyCatalog(id, source.id, itemId, selections ?? {});
      if (mounted.current) setProbe(checked);
    } catch (caught) {
      if (mounted.current) setError(t(catalogErrorKey(caught)));
    } finally {
      requestId.current = null;
      if (mounted.current) setTesting(false);
    }
  };

  const runAssignAll = async () => {
    if (!source || running.current || requestId.current || !ready || targets.length === 0) return;
    running.current = true;
    cancelled.current = false;
    setBusy(true);
    setError('');
    setResults([]);
    setProgress({ current: 0, total: targets.length });
    try {
      await preflightCodexProxyEngine();
      if (!mounted.current || cancelled.current) return;
      let completed: BatchBindResult[] = [];
      await executeProxyBatch(targets, {
        cancelled: () => cancelled.current,
        bind: (entry) => bindProxyCatalog(entry.id, source.id, itemId, selections ?? {}, groupId),
        applied: onApplied,
        errorKey: catalogErrorKey,
        progress: (next) => {
          completed = next;
          if (!mounted.current) return;
          setResults(next);
          setProgress({ current: next.length, total: targets.length });
          const nextSummary = batchBindSummary(next);
          if (nextSummary.failed) setError(t('codex.proxy.batchResult', nextSummary));
        },
      });
      if (mounted.current && proxyBatchCompletedSuccessfully(completed, targets.length, cancelled.current)) onClose();
    } catch (caught) {
      if (mounted.current) setError(t(catalogErrorKey(caught)));
    } finally {
      running.current = false;
      if (mounted.current) {
        setBusy(false);
        setProgress(null);
      }
    }
  };

  const runDistributeOneToOne = async (plan: OneToOneDistributionPlan, activeGroupId: string) => {
    if (!source || running.current || requestId.current || plan.assignments.length === 0) return;
    const assignmentByAccount = new Map(plan.assignments.map((entry) => [entry.accountId, entry.node]));
    const batchTargets = accounts
      .filter((account) => assignmentByAccount.has(account.id))
      .map((account) => ({ account, willOverwrite: Boolean(savedValue(account)) }));
    if (batchTargets.length === 0) return;

    running.current = true;
    cancelled.current = false;
    setBusy(true);
    setError('');
    setResults([]);
    setProgress({ current: 0, total: batchTargets.length });
    try {
      await preflightCodexProxyEngine();
      if (!mounted.current || cancelled.current) return;
      let completed: BatchBindResult[] = [];
      await executeProxyBatch(batchTargets, {
        cancelled: () => cancelled.current,
        bind: (entry) => {
          const assignedNode = assignmentByAccount.get(entry.id)!;
          const nodeSelections = defaultProxySelections(source, assignedNode.id, {}) ?? {};
          return bindProxyCatalog(entry.id, source.id, assignedNode.id, nodeSelections, activeGroupId);
        },
        applied: onApplied,
        errorKey: catalogErrorKey,
        progress: (next) => {
          completed = next;
          if (!mounted.current) return;
          setResults(next);
          setProgress({ current: next.length, total: batchTargets.length });
          const nextSummary = batchBindSummary(next);
          if (nextSummary.failed) setError(t('codex.proxy.batchResult', nextSummary));
        },
      });
      if (mounted.current && proxyBatchCompletedSuccessfully(completed, batchTargets.length, cancelled.current)) {
        if (plan.unassignedAccountIds.length === 0) {
          onClose();
        } else {
          setError(
            t('codexProxy.drawer.batchDistributePartialDone', 'Assigned {{assigned}} accounts to unique unused nodes; {{remaining}} accounts had no unused healthy node left.', {
              assigned: batchTargets.length,
              remaining: plan.unassignedAccountIds.length,
            }),
          );
        }
      }
    } catch (caught) {
      if (mounted.current) setError(t(catalogErrorKey(caught)));
    } finally {
      running.current = false;
      if (mounted.current) {
        setBusy(false);
        setProgress(null);
      }
    }
  };

  const runBatchModeChange = async (disabled: boolean) => {
    if (running.current || requestId.current || accounts.length === 0) return;
    const batchTargets = accounts.map((account) => ({ account, willOverwrite: true }));
    running.current = true;
    cancelled.current = false;
    setBusy(true);
    setError('');
    setResults([]);
    setProgress({ current: 0, total: batchTargets.length });
    try {
      let completed: BatchBindResult[] = [];
      await executeProxyBatch(batchTargets, {
        cancelled: () => cancelled.current,
        bind: (entry) => updateCodexProxyAccount(entry.id, disabled, false),
        applied: onApplied,
        errorKey: proxyErrorKey,
        progress: (next) => {
          completed = next;
          if (!mounted.current) return;
          setResults(next);
          setProgress({ current: next.length, total: batchTargets.length });
          const nextSummary = batchBindSummary(next);
          if (nextSummary.failed) setError(t('codex.proxy.batchResult', nextSummary));
        },
      });
      if (mounted.current && proxyBatchCompletedSuccessfully(completed, batchTargets.length, cancelled.current)) onClose();
    } catch (caught) {
      if (mounted.current) setError(t(proxyErrorKey(caught)));
    } finally {
      running.current = false;
      if (mounted.current) {
        setBusy(false);
        setProgress(null);
      }
    }
  };

  const summaryNote = (
    <span>
      {ready && selected
        ? t('codex.proxy.batchSummary', { node: selected.name, count: targets.length })
        : t('codex.proxy.batchPickNode')}
      {ready && overwrite > 0 && (
        <> · <TriangleAlert size={12} style={{ verticalAlign: '-2px' }} /> {t('codex.proxy.batchOverwrite', { count: overwrite })}</>
      )}
      {ready && skipped.same > 0 && <> · {t('codex.proxy.batchAlreadySame', { count: skipped.same })}</>}
    </span>
  );

  const resultsPanel = results.length > 0 ? (
    <section className="codex-proxy-batch-results" aria-live="polite">
      <strong>{t('codex.proxy.batchResult', { success: summary.success, failed: summary.failed })}</strong>
      {summary.failed > 0 && (
        <ul>
          {results.filter((entry) => !entry.ok).map((entry) => {
            const target = accounts.find((item) => item.id === entry.accountId);
            return (
              <li key={entry.accountId}>
                <span>{target ? resolveDisplayName(target) : entry.accountId}</span>
                <span className="is-failure">{t(entry.errorKey ?? 'codex.proxy.catalog.failed')}</span>
              </li>
            );
          })}
        </ul>
      )}
    </section>
  ) : undefined;

  const bodyFooter = (
    <>
      <div className="codex-proxy-batch-test">
        <button
          type="button"
          className="btn btn-secondary compact"
          disabled={busy || testing || catalogPending || !ready}
          onClick={() => void checkNode()}
        >
          {testing ? <RefreshCw size={14} className="loading-spinner" /> : <Activity size={14} />}
          {t(testing ? 'codex.proxy.testing' : 'codex.proxy.test')}
        </button>
        {probe && (
          <span className="codex-proxy-batch-probe">
            <ShieldCheck size={14} />{probe.protocol} · {probe.ip} · {probe.latencyMs} ms
          </span>
        )}
      </div>
      <p className="codex-proxy-preview-notice">{t('codex.proxy.restartHint')}</p>
    </>
  );

  return (
    <ProxySelectorDrawer
      title={t('codex.proxy.batchTitle')}
      subtitle={t('codex.proxy.batchSubtitle', { count: accounts.length })}
      batchBadge={t('codexProxy.drawer.batchSelected', '{{count}} accounts selected', { count: accounts.length })}
      onClose={onClose}
      closeDisabled={busy}
      errorMessage={error}
      sources={availableSources}
      sourceId={source?.id ?? ''}
      itemId={itemId}
      groupId={groupId}
      selections={selectedChoices}
      onSourceChange={chooseSource}
      onSelectItem={chooseItem}
      onCatalogChange={onCatalogChange}
      onPendingChange={setCatalogPending}
      latency={latency}
      nodeOccupancy={nodeOccupancy}
      selectionBusy={busy || testing}
      bodyFooter={bodyFooter}
      batch={{
        accountCount: accounts.length,
        accountIds,
        canAssignAll: !busy && !testing && !catalogPending && ready && targets.length > 0,
        assignAllLabel: t(busy ? 'codex.proxy.batchRunning' : 'codex.proxy.batchApply'),
        onAssignAll: () => void runAssignAll(),
        onDistributeOneToOne: (plan, activeGroupId) => void runDistributeOneToOne(plan, activeGroupId),
        onSetAllDirect: () => void runBatchModeChange(true),
        onClearAll: () => void runBatchModeChange(false),
        busy,
        progress,
        onCancelBatch: () => { cancelled.current = true; },
        summaryNote,
        resultsPanel,
      }}
    />
  );
}
