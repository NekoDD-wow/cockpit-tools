import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { CheckSquare, Square, X } from 'lucide-react';
import {
  listProviderProxyAccounts,
  type ProviderProxyPlatform,
  type ProxyAccountRow,
} from '../../services/platformAccountProxyService';
import { providerAccountProxyApi } from '../../services/platformAccountProxyApi';
import type { AntigravityProxyView } from '../../services/antigravityProxyService';
import {
  catalogErrorKey,
  type ProxyCatalogSelections,
} from '../../services/codexProxyCatalogService';
import { preflightCodexProxyEngine } from '../../services/codexProxyEngineService';
import { defaultProxySelections, sourceDefaultDraft } from '../../utils/codexProxySelection';
import { proxySourceInspectable } from '../../utils/codexProxyPickerModel';
import { proxySummary } from '../../utils/codexProxyPresentation';
import { focusProxyAccount } from '../../utils/proxyManagementNavigation';
import { getPlatformLabel } from '../../utils/platformMeta';
import { useProviderAccountProxyStore } from '../../stores/useProviderAccountProxyStore';
import { PlatformAccountProxyDialog } from './PlatformAccountProxyDialog';
import {
  buildNodeOccupancyMap,
  ProxySelectorDrawer,
  useProxyNodeOccupancy,
  type NodeOccupancyEntry,
  type OneToOneDistributionPlan,
  type ProxyDrawerAccountNav,
} from './ProxySelectorDrawer';
import { useProxyLatency } from './useProxyLatency';
import { useCodexProxyWorkspace } from './CodexProxyWorkspaceContext';
import '../../styles/pages/codex-proxy-drawer.css';

export function ProviderProxyAccounts({ platform, accountId }: {
  platform: ProviderProxyPlatform;
  accountId?: string;
}) {
  const { t } = useTranslation();
  const { goSection, catalog, acceptCatalog } = useCodexProxyWorkspace();
  const workspaceOccupancy = useProxyNodeOccupancy();
  const api = useMemo(() => providerAccountProxyApi(platform), [platform]);
  const platformLabel = getPlatformLabel(platform, t);
  const [accounts, setAccounts] = useState<ProxyAccountRow[]>([]);
  const views = useProviderAccountProxyStore((state) => state.views[platform]);
  const bindingFailed = useProviderAccountProxyStore((state) => state.failed[platform]);
  const loadBindings = useProviderAccountProxyStore((state) => state.load);
  const acceptBinding = useProviderAccountProxyStore((state) => state.accept);
  const [loading, setLoading] = useState(true);
  const [failed, setFailed] = useState(false);
  const [revision, setRevision] = useState(0);
  const [editingId, setEditingId] = useState<string>();
  const [selection, setSelection] = useState<string[]>([]);
  const [batchOpen, setBatchOpen] = useState(false);

  const editing = accounts.find((account) => account.id === editingId);
  const pickedAccounts = useMemo(
    () => accounts.filter((account) => selection.includes(account.id)),
    [accounts, selection],
  );
  const allSelected = accounts.length > 0 && accounts.every((account) => selection.includes(account.id));

  const accept = useCallback((view: AntigravityProxyView) => {
    acceptBinding(platform, view);
  }, [acceptBinding, platform]);

  useEffect(() => {
    let active = true;
    setLoading(true);
    setFailed(false);
    setSelection([]);
    void listProviderProxyAccounts(platform, t).then((values) => {
      if (active) setAccounts(values);
    }).catch(() => { if (active) setFailed(true); })
      .finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, [platform, t, revision]);
  useEffect(() => { void loadBindings(platform, true); }, [loadBindings, platform, revision]);

  // Compute live node occupancy for this platform with readable account names + cross-workspace entries.
  const nodeOccupancy = useMemo(() => {
    const entries: NodeOccupancyEntry[] = [];
    const nameMap = new Map(accounts.map((account) => [account.id, account.displayName]));
    for (const [id, view] of Object.entries(views ?? {})) {
      if (!view?.binding?.itemId || view.disabled) continue;
      entries.push({
        label: nameMap.get(id) ?? `${platformLabel}:${id}`,
        sourceId: view.binding.sourceId,
        itemId: view.binding.itemId,
      });
    }
    const localMap = buildNodeOccupancyMap(entries);
    if (!workspaceOccupancy) return localMap;
    const prefix = `${platform}:`;
    const merged: Record<string, string[]> = { ...localMap };
    for (const [key, labels] of Object.entries(workspaceOccupancy)) {
      const otherLabels = labels.filter((label) => !label.startsWith(prefix));
      if (otherLabels.length === 0) continue;
      const list = merged[key] ? [...merged[key]] : [];
      for (const label of otherLabels) {
        if (!list.includes(label)) list.push(label);
      }
      merged[key] = list;
    }
    return merged;
  }, [accounts, views, platform, platformLabel, workspaceOccupancy]);

  const accountNav = useMemo<ProxyDrawerAccountNav | undefined>(() => {
    if (!editing || accounts.length <= 1) return undefined;
    const index = accounts.findIndex((entry) => entry.id === editing.id);
    if (index < 0) return undefined;
    const prev = index > 0 ? accounts[index - 1] : undefined;
    const next = index < accounts.length - 1 ? accounts[index + 1] : undefined;
    return {
      index,
      total: accounts.length,
      hasPrev: Boolean(prev),
      hasNext: Boolean(next),
      prevLabel: prev?.displayName,
      nextLabel: next?.displayName,
      onPrev: () => { if (prev) setEditingId(prev.id); },
      onNext: () => { if (next) setEditingId(next.id); },
    };
  }, [editing, accounts]);

  const toggleSelect = (id: string) => {
    setSelection((old) => (old.includes(id) ? old.filter((entry) => entry !== id) : [...old, id]));
  };
  const toggleSelectAll = () => {
    const ids = accounts.map((entry) => entry.id);
    setSelection((old) => (ids.every((id) => old.includes(id)) ? [] : ids));
  };

  return (
    <div className="codex-proxy-accounts">
      {(failed || bindingFailed) && <div role="alert" className="codex-proxy-page-error">
        {t('codex.proxy.runtimeReadFailed')}
        <button type="button" className="btn btn-secondary" onClick={() => setRevision((value) => value + 1)}>
          {t('common.retry')}
        </button>
      </div>}

      {pickedAccounts.length > 0 && (
        <div className="codex-proxy-accounts-selection" role="region" aria-label={t('codex.proxy.batchSelect')}>
          <strong>{t('codex.proxy.batchSelectedCount', { count: pickedAccounts.length })}</strong>
          <button type="button" className="btn btn-primary compact" onClick={() => setBatchOpen(true)}>
            {t('codex.proxy.batchBind')}
          </button>
          <button
            type="button"
            className="btn btn-secondary compact codex-proxy-accounts-clear"
            onClick={() => setSelection([])}
            aria-label={t('codex.proxy.batchClearAll')}
          >
            <X size={15} />
          </button>
        </div>
      )}

      {accounts.length > 1 && (
        <div className="codex-proxy-accounts-toolbar">
          <button
            type="button"
            role="checkbox"
            aria-checked={allSelected ? true : selection.length > 0 ? 'mixed' : false}
            className="btn btn-secondary compact"
            onClick={toggleSelectAll}
          >
            {allSelected ? <CheckSquare size={15} /> : <Square size={15} />}
            <span>{t('common.selectAll')}</span>
          </button>
          <span className="codex-proxy-accounts-count">{accounts.length}</span>
        </div>
      )}

      <div className="proxy-management-account-list">
        {accounts.map((account) => {
          const view = views?.[account.id];
          const mode = view?.error ? t('codex.proxy.modeStale') : view?.binding
            ? proxySummary(view.binding)
            : views ? t('proxyManagement.inheritsPlatform') : '—';
          const checked = selection.includes(account.id);
          return (
            <div className="proxy-management-account" key={account.id} aria-current={account.id === accountId || undefined}>
              <div className="proxy-management-identity">
                <button
                  type="button"
                  role="checkbox"
                  aria-checked={checked}
                  className="btn btn-secondary compact codex-proxy-accounts-check"
                  aria-label={account.displayName}
                  onClick={() => toggleSelect(account.id)}
                >
                  {checked ? <CheckSquare size={16} /> : <Square size={16} />}
                </button>
                <strong title={account.displayName}>{account.displayName}</strong>
                <span className={`tier-badge ${account.planClass}`} title={account.planTitle ?? account.planLabel}>
                  {account.planLabel}
                </span>
              </div>
              <span className="proxy-management-binding" title={mode}>{mode}</span>
              <button type="button" className="btn btn-secondary compact" ref={account.id === accountId ? focusProxyAccount : undefined} onClick={() => setEditingId(account.id)}>
                {t('codex.proxy.managerAccounts.change')}
              </button>
            </div>
          );
        })}
      </div>
      {!accounts.length && !failed && <p role="status">{t(loading ? 'common.loading' : 'codex.proxy.emptyTitle')}</p>}
      {editing && (
        <PlatformAccountProxyDialog
          accountId={editing.id}
          accountName={editing.displayName}
          platformBadge={platformLabel}
          accountNav={accountNav}
          nodeOccupancy={nodeOccupancy}
          api={api}
          onSaved={accept}
          onClose={() => setEditingId(undefined)}
          onGoResources={() => { setEditingId(undefined); goSection('resources'); }}
        />
      )}
      {batchOpen && pickedAccounts.length > 0 && (
        <ProviderBatchProxyDrawer
          accounts={pickedAccounts}
          platformLabel={platformLabel}
          api={api}
          catalog={catalog}
          nodeOccupancy={nodeOccupancy}
          onCatalogChange={acceptCatalog}
          onSaved={accept}
          onGoResources={() => { setBatchOpen(false); goSection('resources'); }}
          onClose={() => setBatchOpen(false)}
        />
      )}
    </div>
  );
}

function ProviderBatchProxyDrawer({
  accounts,
  platformLabel,
  api,
  catalog,
  nodeOccupancy,
  onCatalogChange,
  onSaved,
  onGoResources,
  onClose,
}: {
  accounts: ProxyAccountRow[];
  platformLabel: string;
  api: ReturnType<typeof providerAccountProxyApi>;
  catalog: ReturnType<typeof useCodexProxyWorkspace>['catalog'];
  nodeOccupancy: Record<string, string[]>;
  onCatalogChange: ReturnType<typeof useCodexProxyWorkspace>['acceptCatalog'];
  onSaved: (view: AntigravityProxyView) => void;
  onGoResources: () => void;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const availableSources = useMemo(() => catalog.sources.filter(proxySourceInspectable), [catalog]);
  const initialSource = availableSources[0];
  const initialDefault = useMemo(() => sourceDefaultDraft(initialSource), [initialSource]);
  const [sourceId, setSourceId] = useState(initialSource?.id ?? '');
  const [itemId, setItemId] = useState(initialDefault?.itemId ?? '');
  const [groupId, setGroupId] = useState(initialDefault?.groupId ?? '');
  const [selectedChoices, setSelectedChoices] = useState<ProxyCatalogSelections>(initialDefault?.selections ?? {});
  const [busy, setBusy] = useState(false);
  const [progress, setProgress] = useState<{ current: number; total: number } | null>(null);
  const [error, setError] = useState('');
  const [failures, setFailures] = useState<Array<{ name: string; errorKey: string }>>([]);
  const cancelled = useRef(false);
  const mounted = useRef(true);

  useEffect(() => {
    mounted.current = true;
    cancelled.current = false;
    return () => {
      mounted.current = false;
      cancelled.current = true;
    };
  }, []);

  const source = availableSources.find((entry) => entry.id === sourceId) ?? availableSources[0];
  const latency = useProxyLatency(source);
  const selected = source?.nodes.find((entry) => entry.id === itemId) ?? source?.groups.find((entry) => entry.id === itemId);
  const selections = useMemo(
    () => (source ? defaultProxySelections(source, itemId, selectedChoices) : null),
    [source, itemId, selectedChoices],
  );
  const ready = Boolean(selected?.supported) && selections !== null;
  const accountIds = useMemo(() => accounts.map((entry) => entry.id), [accounts]);

  const runBatch = async (
    list: ProxyAccountRow[],
    action: (account: ProxyAccountRow) => Promise<AntigravityProxyView>,
    needsEngine: boolean,
    unassignedCount = 0,
  ) => {
    if (busy || list.length === 0) return;
    cancelled.current = false;
    setBusy(true);
    setError('');
    setFailures([]);
    setProgress({ current: 0, total: list.length });
    const nextFailures: Array<{ name: string; errorKey: string }> = [];
    let completed = 0;
    try {
      if (needsEngine) {
        await preflightCodexProxyEngine();
        if (!mounted.current || cancelled.current) return;
      }
      for (const account of list) {
        if (cancelled.current) break;
        try {
          const updated = await action(account);
          onSaved(updated);
        } catch (caught) {
          nextFailures.push({ name: account.displayName, errorKey: catalogErrorKey(caught) });
        }
        completed += 1;
        if (mounted.current) {
          setProgress({ current: completed, total: list.length });
          setFailures([...nextFailures]);
        }
      }
      if (mounted.current && !cancelled.current && nextFailures.length === 0 && completed === list.length) {
        if (unassignedCount > 0) {
          setError(
            t('codexProxy.drawer.batchDistributePartialDone', 'Assigned {{assigned}} accounts to unique unused nodes; {{remaining}} accounts had no unused healthy node left.', {
              assigned: completed,
              remaining: unassignedCount,
            }),
          );
        } else {
          onClose();
        }
      } else if (mounted.current && nextFailures.length > 0) {
        setError(t('codex.proxy.batchResult', { success: completed - nextFailures.length, failed: nextFailures.length }));
      }
    } catch (caught) {
      if (mounted.current) setError(t(catalogErrorKey(caught)));
    } finally {
      if (mounted.current) {
        setBusy(false);
        setProgress(null);
      }
    }
  };

  const resultsPanel = failures.length > 0 ? (
    <section className="codex-proxy-batch-results" aria-live="polite">
      <ul>
        {failures.map((item, idx) => (
          <li key={`${item.name}-${idx}`}>
            <span>{item.name}</span>
            <span className="is-failure">{t(item.errorKey)}</span>
          </li>
        ))}
      </ul>
    </section>
  ) : undefined;

  return (
    <ProxySelectorDrawer
      title={t('codex.proxy.batchTitle')}
      subtitle={t('codex.proxy.batchSubtitle', { count: accounts.length })}
      platformBadge={platformLabel}
      batchBadge={t('codexProxy.drawer.batchSelected', '{{count}} accounts selected', { count: accounts.length })}
      onClose={onClose}
      closeDisabled={busy}
      errorMessage={error}
      sources={availableSources}
      onGoResources={onGoResources}
      sourceId={source?.id ?? ''}
      itemId={itemId}
      groupId={groupId}
      selections={selectedChoices}
      onSourceChange={(next) => {
        const prefill = sourceDefaultDraft(availableSources.find((entry) => entry.id === next));
        setSourceId(next);
        setItemId(prefill?.itemId ?? '');
        setGroupId(prefill?.groupId ?? '');
        setSelectedChoices(prefill?.selections ?? {});
        setError('');
        setFailures([]);
      }}
      onSelectItem={(nextId, nextGroup, nextSels) => {
        setItemId(nextId);
        setGroupId(nextGroup);
        setSelectedChoices(nextSels ?? {});
        setError('');
        setFailures([]);
      }}
      onCatalogChange={onCatalogChange}
      latency={latency}
      nodeOccupancy={nodeOccupancy}
      selectionBusy={busy}
      batch={{
        accountCount: accounts.length,
        accountIds,
        canAssignAll: !busy && Boolean(source) && ready,
        assignAllLabel: t(busy ? 'codex.proxy.batchRunning' : 'codex.proxy.batchApply'),
        onAssignAll: () => {
          if (!source || !ready) return;
          void runBatch(
            accounts,
            (account) => api.bind(account.id, source.id, itemId, selections ?? {}, groupId),
            true,
          );
        },
        onDistributeOneToOne: (plan: OneToOneDistributionPlan, activeGroupId: string) => {
          if (!source || plan.assignments.length === 0) return;
          const byAccount = new Map(plan.assignments.map((entry) => [entry.accountId, entry.node]));
          const targetAccounts = accounts.filter((account) => byAccount.has(account.id));
          void runBatch(
            targetAccounts,
            (account) => {
              const node = byAccount.get(account.id)!;
              const nodeSelections = defaultProxySelections(source, node.id, {}) ?? {};
              return api.bind(account.id, source.id, node.id, nodeSelections, activeGroupId);
            },
            true,
            plan.unassignedAccountIds.length,
          );
        },
        onClearAll: () => {
          void runBatch(accounts, (account) => api.clear(account.id), false);
        },
        busy,
        progress,
        onCancelBatch: () => { cancelled.current = true; },
        summaryNote: ready && selected
          ? t('codex.proxy.batchSummary', { node: selected.name, count: accounts.length })
          : t('codex.proxy.batchPickNode'),
        resultsPanel,
      }}
    />
  );
}
