import { useEffect, useRef, useState, type DragEvent } from 'react';
import { createPortal } from 'react-dom';
import { open } from '@tauri-apps/plugin-dialog';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import { useTranslation } from 'react-i18next';
import {
  ClipboardPaste,
  Download,
  Eye,
  EyeOff,
  FileCode2,
  FolderOpen,
  Globe,
  Info,
  RefreshCw,
  Server,
  TriangleAlert,
  Upload,
  X,
} from 'lucide-react';
import { useDurableUiSetting } from '../../hooks/useDurableUiSetting';
import { previewDurableUiSetting } from '../../utils/durableUiSettings';
import { useModalFocusTrap } from '../../hooks/useModalFocusTrap';
import { useModalScrollLock } from '../../hooks/useModalScrollLock';
import { useEscCloseTopmost } from '../../hooks/useEscClose';
import { SingleSelectDropdown } from '../SingleSelectDropdown';
import {
  detectProxyInputKind,
  emptyProxyForm,
  extractFileBasename,
  isSubscriptionProxy,
  PROXY_IMPORT_MAX_BYTES,
  proxyFormUrl,
} from '../../utils/codexProxyPresentation';
import {
  catalogErrorKey,
  catalogUnsupportedKey,
  previewProxyCatalogFile,
  previewProxyImport,
  type ProxyImportOptions,
  type ProxyImportPreview,
} from '../../services/codexProxyCatalogService';

export interface ProxySourceDraft {
  name: string;
  kind: 'subscription' | 'manual';
  input: string;
  options: ProxyImportOptions;
}

interface Props {
  busy: boolean;
  error: string;
  onSubmit: (draft: ProxySourceDraft) => void;
  onClose: () => void;
  onCancel?: () => void;
  onEdit: () => void;
}

type ImportTab = 'subscription' | 'file' | 'paste';
type PasteSubMode = 'bulk' | 'single';

const protocols = ['http', 'https', 'socks5', 'socks5h'];
const PROXY_IMPORT_PROTOCOL_KEY = 'codex.proxyImportProtocol';
const FILE_DIALOG_FILTERS = [{ name: 'Proxy Config', extensions: ['yaml', 'yml', 'txt', 'conf'] }];

function looksLikeSubscriptionUrl(raw: string): boolean {
  try {
    const parsed = new URL(raw.trim());
    if (parsed.protocol === 'clash:' || parsed.protocol === 'clash-verge:') {
      return Boolean(parsed.search);
    }
    return ['http:', 'https:'].includes(parsed.protocol) && Boolean(parsed.hostname);
  } catch {
    return false;
  }
}

export function CodexProxyResourceForm({ busy, error, onSubmit, onClose, onCancel, onEdit }: Props) {
  const { t } = useTranslation();
  const [tab, setTab] = useState<ImportTab>('subscription');
  const [pasteSubMode, setPasteSubMode] = useState<PasteSubMode>('bulk');
  const [pasteKind, setPasteKind] = useState('auto');
  const [name, setName] = useState('');
  const [subUrl, setSubUrl] = useState('');
  const [autoUpdate, setAutoUpdate] = useState(true);
  const [filePath, setFilePath] = useState('');
  const [persistPath, setPersistPath] = useState(true);
  const [draggingOver, setDraggingOver] = useState(false);
  const [resourceDirectory, setResourceDirectory] = useState('');
  const [input, setInput] = useState('');
  const [userAgent, setUserAgent] = useState('');
  const [downloadMode, setDownloadMode] = useState('system');
  const [downloadProxy, setDownloadProxy] = useState('');
  const [form, setForm] = useState(emptyProxyForm);
  const savedProtocol = useDurableUiSetting(PROXY_IMPORT_PROTOCOL_KEY);
  const protocol = savedProtocol && protocols.includes(savedProtocol) ? savedProtocol : 'socks5';
  const [format, setFormat] = useState('auto');
  // Tolerant default: skip invalid rows automatically when at least one valid entry exists.
  const [skipInvalid, setSkipInvalid] = useState(true);
  const [skipDuplicates, setSkipDuplicates] = useState(true);
  const [revealed, setRevealed] = useState(false);
  const [invalid, setInvalid] = useState(false);
  const [preview, setPreview] = useState<ProxyImportPreview | null>(null);
  const [previewing, setPreviewing] = useState(false);
  const [previewError, setPreviewError] = useState('');

  const root = useRef<HTMLDivElement>(null);
  const textarea = useRef<HTMLTextAreaElement>(null);
  const onEditRef = useRef(onEdit);
  onEditRef.current = onEdit;
  useModalFocusTrap(root, true);
  useModalScrollLock(true);
  useEscCloseTopmost(true, () => {
    if (!busy) onClose();
  }, root);

  const pasteValue = pasteSubMode === 'single' ? proxyFormUrl(form) ?? '' : input;
  const resolvedPasteKind: 'subscription' | 'manual' =
    pasteSubMode === 'single'
      ? 'manual'
      : pasteKind === 'auto'
        ? detectProxyInputKind(pasteValue)
        : (pasteKind as 'subscription' | 'manual');

  const isSubscriptionSubmission =
    tab === 'subscription' || (tab === 'paste' && resolvedPasteKind === 'subscription');
  const subscription = isSubscriptionSubmission
    ? {
        userAgent: userAgent.trim(),
        direct: downloadMode === 'direct',
        proxy: downloadMode === 'custom' ? downloadProxy.trim() : '',
      }
    : undefined;
  const proxyInvalid = Boolean(subscription) && downloadMode === 'custom' && !isSubscriptionProxy(subscription?.proxy ?? '');

  const fallbackName = t('codex.proxy.catalog.listName');
  const directoryError = error === t('codex.proxy.catalog.resourceDirectoryRequired') ? error : '';

  // Tauri v2 native OS drag-and-drop listener so dropping a .yaml/.yml/.txt/.conf file anywhere in the dialog selects it.
  useEffect(() => {
    if (typeof window === 'undefined') return;
    let active = true;
    let cleanup: (() => void) | null = null;
    try {
      void getCurrentWebview()
        .onDragDropEvent((event) => {
          if (!active || busy) return;
          const payload = event.payload;
          if (payload.type === 'enter' || payload.type === 'over') {
            setDraggingOver(true);
          } else if (payload.type === 'leave') {
            setDraggingOver(false);
          } else if (payload.type === 'drop') {
            setDraggingOver(false);
            const droppedPath = payload.paths?.[0];
            if (droppedPath) {
              setTab('file');
              setFilePath(droppedPath);
              setInvalid(false);
              setPreviewError('');
              onEditRef.current();
            }
          }
        })
        .then((unlisten) => {
          if (!active) {
            unlisten();
          } else {
            cleanup = unlisten;
          }
        })
        .catch(() => {});
    } catch {
      // Non-Tauri browser preview or Node test environment.
    }
    return () => {
      active = false;
      try {
        cleanup?.();
      } catch {
        // ignore
      }
    };
  }, [busy]);

  // Live preview for Local File tab (via previewProxyCatalogFile) and Paste/Manual tab (via previewProxyImport).
  useEffect(() => {
    let stale = false;
    setPreview(null);
    setPreviewError('');

    if (tab === 'subscription') {
      setPreviewing(false);
      return;
    }

    if (tab === 'file') {
      const trimmedPath = filePath.trim();
      if (!trimmedPath) {
        setPreviewing(false);
        return;
      }
      setPreviewing(true);
      const timer = setTimeout(() => {
        void previewProxyCatalogFile(trimmedPath)
          .then((result) => {
            if (!stale) setPreview(result);
          })
          .catch((caught) => {
            if (!stale) setPreviewError(catalogErrorKey(caught));
          })
          .finally(() => {
            if (!stale) setPreviewing(false);
          });
      }, 220);
      return () => {
        stale = true;
        clearTimeout(timer);
      };
    }

    if (!pasteValue.trim() || resolvedPasteKind !== 'manual') {
      setPreviewing(false);
      return;
    }
    setPreviewing(true);
    const timer = setTimeout(() => {
      void previewProxyImport(pasteValue, {
        protocol,
        format,
        skipInvalid,
        skipDuplicates,
        fallbackName,
      })
        .then((result) => {
          if (!stale) setPreview(result);
        })
        .catch((caught) => {
          if (!stale) setPreviewError(catalogErrorKey(caught));
        })
        .finally(() => {
          if (!stale) setPreviewing(false);
        });
    }, 300);
    return () => {
      stale = true;
      clearTimeout(timer);
    };
  }, [tab, filePath, pasteValue, resolvedPasteKind, protocol, format, skipInvalid, skipDuplicates, fallbackName]);

  useEffect(() => {
    if (!invalid && !error && !previewError) return;
    const target = root.current?.querySelector<HTMLElement>('[aria-invalid="true"], [role="alert"]');
    target?.scrollIntoView({ block: 'nearest' });
    target?.focus({ preventScroll: true });
  }, [invalid, error, previewError]);

  const edit = () => {
    setInvalid(false);
    onEdit();
  };

  const locateLine = (line: number) => {
    const field = textarea.current;
    if (!field) return;
    const start = input
      .split('\n')
      .slice(0, line - 1)
      .reduce((n, text) => n + text.length + 1, 0);
    field.focus();
    field.setSelectionRange(start, input.indexOf('\n', start) < 0 ? input.length : input.indexOf('\n', start));
  };

  const chooseLocalFile = () => {
    if (busy) return;
    setPreviewError('');
    void open({ multiple: false, filters: FILE_DIALOG_FILTERS })
      .then((selected) => {
        if (typeof selected === 'string' && selected.trim()) {
          setFilePath(selected);
          edit();
        }
      })
      .catch(() => {
        setPreviewError('codexProxy.errorFileRead');
      });
  };

  const handleBrowserDragOver = (event: DragEvent<HTMLDivElement>) => {
    event.preventDefault();
    if (!busy) setDraggingOver(true);
  };

  const handleBrowserDragLeave = (event: DragEvent<HTMLDivElement>) => {
    event.preventDefault();
    setDraggingOver(false);
  };

  const handleBrowserDrop = (event: DragEvent<HTMLDivElement>) => {
    event.preventDefault();
    setDraggingOver(false);
    if (busy) return;
    const file = event.dataTransfer?.files?.[0] as (File & { path?: string }) | undefined;
    if (!file) return;
    if (typeof file.path === 'string' && file.path.trim()) {
      setFilePath(file.path);
      edit();
      return;
    }
    if (file.size > PROXY_IMPORT_MAX_BYTES) {
      setPreviewError('codex.proxy.catalog.tooLarge');
      return;
    }
    // Browser preview fallback (no OS path on File): read file text into Paste mode.
    void file.text().then((content) => {
      if (!content.trim()) {
        setPreviewError('codex.proxy.catalog.invalidInput');
        return;
      }
      if (!name.trim()) setName(file.name.replace(/\.[^.]+$/, ''));
      setTab('paste');
      setPasteSubMode('bulk');
      setPasteKind('manual');
      setInput(content);
      edit();
    }).catch(() => {
      setPreviewError('codex.proxy.catalog.resourceMissing');
    });
  };

  const hasValidPreviewContent = Boolean(
    preview &&
      (preview.nativeProfile ||
        (preview.pendingProviders ?? 0) > 0 ||
        preview.valid + (skipDuplicates ? 0 : preview.duplicates) > 0),
  );
  const skippedCount = preview ? Math.max(preview.invalid, preview.skippedCount ?? 0) : 0;
  const showSkippedBadge = skippedCount > 0 && hasValidPreviewContent && skipInvalid;
  const displayWarnings = preview?.warnings?.length
    ? [...new Set(
        preview.warnings
          .map((raw) => raw.trim())
          .filter((code) => Boolean(code) && !(showSkippedBadge && code === 'IMPORT_SKIPPED_INVALID'))
          .map((code) => (/^[A-Z][A-Z0-9_]+$/.test(code) ? t(catalogErrorKey(code)) : code)),
      )]
    : [];

  const blocked =
    tab === 'subscription'
      ? !subUrl.trim() || !looksLikeSubscriptionUrl(subUrl)
      : tab === 'file'
        ? !filePath.trim() ||
          previewing ||
          Boolean(previewError) ||
          !preview ||
          !hasValidPreviewContent ||
          (preview.invalid > 0 && !skipInvalid)
        : resolvedPasteKind === 'manual'
          ? !pasteValue.trim() ||
            previewing ||
            Boolean(previewError) ||
            !preview ||
            !hasValidPreviewContent ||
            (preview.invalid > 0 && !skipInvalid)
          : !pasteValue.trim();

  const submit = () => {
    if (blocked || proxyInvalid) {
      setInvalid(true);
      return;
    }
    const baseOptions: ProxyImportOptions = {
      protocol,
      format,
      skipInvalid,
      skipDuplicates,
      fallbackName,
      resourceDirectory,
      rulesName: t('codex.proxy.catalog.rulesName'),
      ...(subscription ? { subscription } : {}),
    };
    if (tab === 'subscription') {
      onSubmit({
        name: name.trim(),
        kind: 'subscription',
        input: subUrl.trim(),
        options: { ...baseOptions, autoUpdate },
      });
      return;
    }
    if (tab === 'file') {
      onSubmit({
        name: name.trim(),
        kind: 'manual',
        input: filePath.trim(),
        options: {
          ...baseOptions,
          localFilePath: filePath.trim(),
          persistPath,
        },
      });
      return;
    }
    onSubmit({
      name: name.trim(),
      kind: resolvedPasteKind,
      input: pasteValue,
      options: baseOptions,
    });
  };

  const suggestedNamePlaceholder =
    tab === 'file' && (preview?.suggestedName || filePath.trim())
      ? preview?.suggestedName || extractFileBasename(filePath).replace(/\.[^.]+$/, '')
      : t('codex.proxy.catalog.autoName');

  const switchTab = (nextTab: ImportTab) => {
    if (nextTab === tab) return;
    setTab(nextTab);
    setInvalid(false);
    setPreview(null);
    setPreviewError('');
    edit();
  };

  const subscriptionDownloadControls = subscription ? (
    <div className="codex-resource-import-controls">
      <label className="codex-proxy-field">
        <span>{t('codex.proxy.catalog.downloadVia')}</span>
        <SingleSelectDropdown
          variant="compact"
          disabled={busy}
          value={downloadMode}
          options={[
            { value: 'system', label: t('codex.proxy.catalog.downloadSystem') },
            { value: 'direct', label: t('codex.proxy.catalog.downloadDirect') },
            { value: 'custom', label: t('codex.proxy.catalog.downloadProxy') },
          ]}
          onChange={(next) => {
            setDownloadMode(next);
            edit();
          }}
        />
      </label>
      <label className="codex-proxy-field">
        <span>{t('codex.proxy.catalog.userAgent')}</span>
        <div className="codex-proxy-secret">
          <input
            value={userAgent}
            disabled={busy}
            placeholder="Clash Verge"
            autoComplete="off"
            spellCheck={false}
            onChange={(event) => {
              setUserAgent(event.target.value);
              edit();
            }}
          />
        </div>
      </label>
      {downloadMode === 'custom' && (
        <label className="codex-proxy-field">
          <span>{t('codex.proxy.catalog.downloadProxy')}</span>
          <div className="codex-proxy-secret">
            <input
              value={downloadProxy}
              disabled={busy}
              type={revealed ? 'text' : 'password'}
              autoComplete="off"
              spellCheck={false}
              placeholder="http://127.0.0.1:7890"
              aria-invalid={invalid && proxyInvalid}
              onChange={(event) => {
                setDownloadProxy(event.target.value);
                edit();
              }}
            />
          </div>
          {invalid && proxyInvalid && (
            <span className="codex-strategy-field-error" role="alert">
              {t('codex.proxy.invalidUrl')}
            </span>
          )}
        </label>
      )}
    </div>
  ) : null;

  return createPortal(
    <div className="modal-overlay codex-resource-add-overlay">
      <div
        ref={root}
        className="modal codex-resource-add-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="codex-resource-add-title"
        tabIndex={-1}
      >
        <header className="modal-header">
          <h2 id="codex-resource-add-title">{t('codex.proxy.managerResources.add')}</h2>
          <button
            type="button"
            className="btn btn-secondary compact"
            disabled={busy}
            aria-label={t('common.close')}
            onClick={onClose}
          >
            <X size={16} />
          </button>
        </header>

        <div className="modal-body codex-resource-add">
          {/* 3-Tab FlClash-style Import Mode Selector */}
          <div className="codex-resource-import-tabs" role="tablist" aria-label={t('codex.proxy.inputMode')}>
            <button
              type="button"
              role="tab"
              aria-selected={tab === 'subscription'}
              className={`codex-resource-import-tab${tab === 'subscription' ? ' is-active' : ''}`}
              disabled={busy}
              onClick={() => switchTab('subscription')}
            >
              <Globe size={14} aria-hidden="true" />
              <span>{t('codexProxy.importTabSubscription', '订阅链接')}</span>
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={tab === 'file'}
              className={`codex-resource-import-tab${tab === 'file' ? ' is-active' : ''}`}
              disabled={busy}
              onClick={() => switchTab('file')}
            >
              <FolderOpen size={14} aria-hidden="true" />
              <span>{t('codexProxy.importTabFile', '本地文件')}</span>
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={tab === 'paste'}
              className={`codex-resource-import-tab${tab === 'paste' ? ' is-active' : ''}`}
              disabled={busy}
              onClick={() => switchTab('paste')}
            >
              <ClipboardPaste size={14} aria-hidden="true" />
              <span>{t('codexProxy.importTabPaste', '粘贴 / 手动')}</span>
            </button>
          </div>

          <label className="codex-proxy-field">
            <span>{t('codex.proxy.catalog.optionalName')}</span>
            <div className="codex-proxy-secret">
              <input
                value={name}
                disabled={busy}
                maxLength={80}
                autoComplete="off"
                placeholder={suggestedNamePlaceholder}
                onChange={(event) => {
                  setName(event.target.value);
                  edit();
                }}
              />
            </div>
          </label>

          {/* TAB 1: Subscription URL */}
          {tab === 'subscription' && (
            <div className="codex-resource-tab-panel" role="tabpanel">
              <label className="codex-proxy-field">
                <span>{t('codexProxy.subscriptionUrlLabel', '订阅链接 (HTTP / HTTPS)')}</span>
                <div className="codex-proxy-secret">
                  <input
                    value={subUrl}
                    type={revealed ? 'text' : 'password'}
                    disabled={busy}
                    autoComplete="off"
                    spellCheck={false}
                    placeholder={t('codexProxy.subscriptionUrlPlaceholder', 'https://example.com/subscribe?token=...')}
                    aria-invalid={invalid && (!subUrl.trim() || !looksLikeSubscriptionUrl(subUrl))}
                    onChange={(event) => {
                      setSubUrl(event.target.value);
                      edit();
                    }}
                  />
                  <button
                    type="button"
                    className="btn btn-secondary compact"
                    disabled={busy}
                    aria-label={t(revealed ? 'codex.proxy.hideCredentials' : 'codex.proxy.showCredentials')}
                    onClick={() => setRevealed(!revealed)}
                  >
                    {revealed ? <EyeOff size={14} /> : <Eye size={14} />}
                  </button>
                </div>
                {invalid && (!subUrl.trim() || !looksLikeSubscriptionUrl(subUrl)) && (
                  <span className="codex-strategy-field-error" role="alert">
                    {t('codex.proxy.catalog.invalidInput')}
                  </span>
                )}
              </label>

              {subscriptionDownloadControls}

              <div className="codex-resource-sub-toggle">
                <label htmlFor="codex-import-auto-refresh" className="codex-resource-sub-toggle-label">
                  {t('codexProxy.autoRefreshLabel', '自动定期刷新订阅')}
                </label>
                <button
                  id="codex-import-auto-refresh"
                  type="button"
                  role="switch"
                  aria-checked={autoUpdate}
                  disabled={busy}
                  className="btn codex-resource-network-switch"
                  onClick={() => {
                    setAutoUpdate((prev) => !prev);
                    edit();
                  }}
                >
                  <span />
                </button>
              </div>

              <div className="codex-resource-info-banner">
                <Info size={14} aria-hidden="true" />
                <span>
                  {t(
                    'codexProxy.clashUaInfo',
                    '使用 Clash 兼容 User-Agent 拉取，自动兼容 Clash YAML、Base64 与分享链接并支持 gzip/zlib 解压。',
                  )}
                </span>
              </div>
            </div>
          )}

          {/* TAB 2: Local File Import */}
          {tab === 'file' && (
            <div className="codex-resource-tab-panel" role="tabpanel">
              <div
                className={`codex-resource-dropzone${draggingOver ? ' is-dragging' : ''}${filePath ? ' has-file' : ''}`}
                role="button"
                tabIndex={busy ? -1 : 0}
                aria-disabled={busy}
                onClick={chooseLocalFile}
                onKeyDown={(event) => {
                  if (event.key === 'Enter' || event.key === ' ') {
                    event.preventDefault();
                    chooseLocalFile();
                  }
                }}
                onDragOver={handleBrowserDragOver}
                onDragLeave={handleBrowserDragLeave}
                onDrop={handleBrowserDrop}
              >
                <span className="codex-resource-dropzone-icon" aria-hidden="true">
                  {filePath ? <FileCode2 size={22} /> : <Upload size={22} />}
                </span>
                {filePath ? (
                  <div className="codex-resource-dropzone-selected">
                    <strong>{extractFileBasename(filePath)}</strong>
                    <small title={filePath}>{filePath}</small>
                    <span className="codex-resource-dropzone-change">
                      {t('codexProxy.fileChooseAnother', '点击更换文件或重新拖入')}
                    </span>
                  </div>
                ) : (
                  <div className="codex-resource-dropzone-empty">
                    <strong>{t('codexProxy.fileDropTitle', '点击选择或拖拽本地配置文件到此处')}</strong>
                    <small>
                      {t(
                        'codexProxy.fileDropHint',
                        '支持 .yaml / .yml / .txt / .conf，兼容含 proxy-providers、锚点合并的 Clash 完整配置',
                      )}
                    </small>
                  </div>
                )}
              </div>

              <label className="codex-proxy-field">
                <span>{t('codexProxy.filePathLabel', '文件路径')}</span>
                <div className="codex-proxy-secret">
                  <input
                    value={filePath}
                    disabled={busy}
                    autoComplete="off"
                    spellCheck={false}
                    placeholder={t('codexProxy.filePathPlaceholder', '例如 E:\\Downloads\\config.yaml')}
                    aria-invalid={invalid && !filePath.trim()}
                    onChange={(event) => {
                      setFilePath(event.target.value);
                      edit();
                    }}
                  />
                  <button type="button" className="btn btn-secondary compact" disabled={busy} onClick={chooseLocalFile}>
                    <FolderOpen size={14} aria-hidden="true" />
                    {t('codexProxy.chooseFile', '选择文件')}
                  </button>
                </div>
              </label>

              <label className="codex-resource-checkbox-row">
                <input
                  type="checkbox"
                  checked={persistPath}
                  disabled={busy}
                  onChange={(event) => {
                    setPersistPath(event.target.checked);
                    edit();
                  }}
                />
                <span>{t('codexProxy.rememberLocalFilePath', '记住本地文件路径，支持后续一键重新加载')}</span>
              </label>
            </div>
          )}

          {/* TAB 3: Paste Links/YAML or Manual Single Form */}
          {tab === 'paste' && (
            <div className="codex-resource-tab-panel" role="tabpanel">
              <div className="codex-proxy-mode" role="group" aria-label={t('codex.proxy.inputMode')}>
                <button
                  type="button"
                  className={`btn btn-secondary compact${pasteSubMode === 'bulk' ? ' active' : ''}`}
                  aria-pressed={pasteSubMode === 'bulk'}
                  disabled={busy}
                  onClick={() => {
                    setPasteSubMode('bulk');
                    setRevealed(false);
                    edit();
                  }}
                >
                  <ClipboardPaste size={14} />
                  {t('codexProxy.pasteSubBulk', '粘贴链接 / YAML')}
                </button>
                <button
                  type="button"
                  className={`btn btn-secondary compact${pasteSubMode === 'single' ? ' active' : ''}`}
                  aria-pressed={pasteSubMode === 'single'}
                  disabled={busy}
                  onClick={() => {
                    setPasteSubMode('single');
                    setRevealed(false);
                    edit();
                  }}
                >
                  <Server size={14} />
                  {t('codexProxy.pasteSubSingle', '手动单条')}
                </button>
              </div>

              {pasteSubMode === 'bulk' ? (
                <>
                  <label className="codex-proxy-field">
                    <span>{t('codex.proxy.catalog.pasteHint')}</span>
                    <textarea
                      ref={textarea}
                      className={'codex-resource-links' + (revealed ? '' : ' concealed')}
                      value={input}
                      disabled={busy}
                      rows={5}
                      autoComplete="off"
                      spellCheck={false}
                      aria-invalid={invalid && !pasteValue.trim()}
                      onChange={(event) => {
                        setInput(event.target.value);
                        edit();
                      }}
                    />
                    {invalid && !pasteValue.trim() && (
                      <span className="codex-strategy-field-error" role="alert">
                        {t('codex.proxy.catalog.invalidInput')}
                      </span>
                    )}
                  </label>
                  <div className="codex-resource-import-controls">
                    <button
                      type="button"
                      className="btn btn-secondary compact"
                      disabled={busy}
                      onClick={() => setRevealed(!revealed)}
                    >
                      {revealed ? <EyeOff size={15} /> : <Eye size={15} />}
                      {t(revealed ? 'codex.proxy.hideCredentials' : 'codex.proxy.showCredentials')}
                    </button>
                    <SingleSelectDropdown
                      variant="compact"
                      value={pasteKind}
                      disabled={busy}
                      ariaLabel={t('codex.proxy.catalog.inputType')}
                      options={[
                        { value: 'auto', label: t('codex.proxy.catalog.autoDetect') },
                        { value: 'subscription', label: t('codex.proxy.catalog.input_subscription') },
                        { value: 'manual', label: t('codex.proxy.catalog.input_text') },
                      ]}
                      onChange={(next) => {
                        setPasteKind(next);
                        edit();
                      }}
                    />
                  </div>
                  {!!pasteValue && !preview?.nativeProfile && (
                    <p className="codex-proxy-page-note">
                      {t(
                        resolvedPasteKind === 'subscription'
                          ? 'codex.proxy.catalog.detectedSubscription'
                          : 'codex.proxy.catalog.detectedNodes',
                      )}
                    </p>
                  )}
                  {subscriptionDownloadControls}
                  {resolvedPasteKind === 'manual' && !(preview?.nativeProfile && preview.structured) && (
                    <div className="codex-resource-import-controls">
                      <label className="codex-proxy-field">
                        <span>{t('codex.proxy.catalog.defaultProtocol')}</span>
                        <SingleSelectDropdown
                          variant="compact"
                          value={protocol}
                          disabled={busy}
                          options={protocols.map((p) => ({ value: p, label: p.toUpperCase() }))}
                          onChange={(next) => {
                            previewDurableUiSetting(PROXY_IMPORT_PROTOCOL_KEY, next);
                            edit();
                          }}
                        />
                      </label>
                      <label className="codex-proxy-field">
                        <span>{t('codex.proxy.catalog.credentialFormat')}</span>
                        <SingleSelectDropdown
                          variant="compact"
                          value={format}
                          disabled={busy}
                          options={[
                            { value: 'auto', label: t('codex.proxy.catalog.autoDetect') },
                            { value: 'host_auth', label: 'host:port:username:password' },
                            { value: 'auth_at_host', label: 'username:password@host:port' },
                            { value: 'host_at_auth', label: 'host:port@username:password' },
                          ]}
                          onChange={(next) => {
                            setFormat(next);
                            edit();
                          }}
                        />
                      </label>
                    </div>
                  )}
                </>
              ) : (
                <div className="codex-proxy-form">
                  <label className="codex-proxy-field">
                    <span>{t('codex.proxy.protocol')}</span>
                    <SingleSelectDropdown
                      variant="compact"
                      value={form.protocol}
                      disabled={busy}
                      options={protocols.map((p) => ({ value: p, label: p.toUpperCase() }))}
                      onChange={(next) => {
                        setForm({ ...form, protocol: next });
                        edit();
                      }}
                    />
                  </label>
                  {(['host', 'port', 'username', 'password'] as const).map((field) => (
                    <label className={'codex-proxy-field field-' + field} key={field}>
                      <span>{t('codex.proxy.' + field)}</span>
                      <div className="codex-proxy-secret">
                        <input
                          value={form[field]}
                          type={['username', 'password'].includes(field) && !revealed ? 'password' : 'text'}
                          autoComplete="off"
                          spellCheck={false}
                          disabled={busy}
                          maxLength={field === 'port' ? 5 : 2048}
                          inputMode={field === 'port' ? 'numeric' : undefined}
                          aria-invalid={invalid && !pasteValue && ['host', 'port'].includes(field)}
                          onChange={(event) => {
                            setForm({ ...form, [field]: event.target.value });
                            edit();
                          }}
                        />
                        {field === 'password' && (
                          <button
                            type="button"
                            className="btn btn-secondary compact"
                            disabled={busy}
                            aria-label={t(revealed ? 'codex.proxy.hideCredentials' : 'codex.proxy.showCredentials')}
                            onClick={() => setRevealed(!revealed)}
                          >
                            {revealed ? <EyeOff size={14} /> : <Eye size={14} />}
                          </button>
                        )}
                      </div>
                    </label>
                  ))}
                </div>
              )}
            </div>
          )}

          {/* Optional Resource Directory (always visible when directoryError or in file/bulk paste mode under compact block) */}
          {(directoryError || tab === 'file' || (tab === 'paste' && pasteSubMode === 'bulk')) && (
            <label className="codex-proxy-field">
              <span>{t('codex.proxy.catalog.resourceDirectory')}</span>
              <div className="codex-proxy-secret">
                <input
                  value={resourceDirectory}
                  disabled={busy}
                  autoComplete="off"
                  aria-invalid={!!directoryError}
                  onChange={(event) => {
                    setResourceDirectory(event.target.value);
                    setPreviewError('');
                    edit();
                  }}
                />
                <button
                  type="button"
                  className="btn btn-secondary compact"
                  disabled={busy}
                  onClick={() => {
                    setPreviewError('');
                    void open({ directory: true, multiple: false })
                      .then((selected) => {
                        if (typeof selected === 'string') {
                          setResourceDirectory(selected);
                          edit();
                        }
                      })
                      .catch(() => setPreviewError('codex.proxy.catalog.resourceMissing'));
                  }}
                >
                  {t('codex.proxy.catalog.browseResources')}
                </button>
              </div>
              <small>{t('codex.proxy.catalog.resourceDirectoryHint')}</small>
            </label>
          )}

          {directoryError && (
            <span className="codex-strategy-field-error" role="alert">
              {directoryError}
            </span>
          )}
          {previewing && (
            <p role="status" className="codex-proxy-page-note">
              {t('codex.proxy.catalog.recognizing')}
            </p>
          )}
          {previewError && (
            <div role="alert" tabIndex={-1} className="codex-proxy-page-error">
              {t(previewError)}
            </div>
          )}

          {preview && (
            <div className="codex-resource-preview">
              <p role="status">
                {preview.nativeProfile
                  ? t('codex.proxy.catalog.nativePreview')
                  : preview.pendingProviders
                    ? t('codex.proxy.catalog.pendingProviders', { count: preview.pendingProviders })
                    : t('codex.proxy.catalog.previewCount', {
                        valid: preview.valid,
                        invalid: preview.invalid,
                        duplicates: preview.duplicates,
                      })}
              </p>

              {/* Amber summary badge for automatically skipped invalid rows */}
              {showSkippedBadge && (
                <div className="codex-resource-skipped-badge" role="status">
                  <TriangleAlert size={14} aria-hidden="true" />
                  <span>
                    {t(
                      'codexProxy.skippedInvalidSummary',
                      '已自动跳过 {{count}} 条无效条目，可直接导入其余有效节点',
                      { count: skippedCount },
                    )}
                  </span>
                </div>
              )}

              {displayWarnings.length > 0 && (
                <div className="codex-resource-preview-warnings">
                  <strong>{t('codexProxy.previewWarningsTitle', '解析提示')}</strong>
                  <ul>
                    {displayWarnings.slice(0, 6).map((warning, idx) => (
                      <li key={`${idx}-${warning}`}>{warning}</li>
                    ))}
                  </ul>
                </div>
              )}

              {preview.rows.length > 0 && (
                <div className="codex-resource-preview-rows">
                  {[...preview.rows]
                    .sort((a, b) => Number(!!b.error) - Number(!!a.error))
                    .slice(0, 100)
                    .map((row) => (
                      <div key={`${row.line}-${row.name ?? ''}`} className={row.error ? 'invalid' : ''}>
                        <button
                          type="button"
                          className="btn btn-secondary compact"
                          disabled={busy || preview.structured || tab === 'file'}
                          onClick={() => locateLine(row.line)}
                        >
                          {preview.structured || tab === 'file'
                            ? '#' + row.line
                            : t('codex.proxy.catalog.line', { line: row.line })}
                        </button>
                        <span>
                          {row.error
                            ? t(
                                row.error === 'IMPORT_AMBIGUOUS'
                                  ? 'codex.proxy.catalog.ambiguous'
                                  : row.error === 'IMPORT_INVALID'
                                    ? 'codex.proxy.catalog.invalidInput'
                                    : catalogUnsupportedKey({ error: row.error }),
                              )
                            : row.name}
                          {!row.error && (
                            <small>
                              {row.protocol}
                              {(row.duplicate || row.authenticated !== null) && (
                                <>
                                  {' · '}
                                  {t(
                                    row.duplicate
                                      ? 'codex.proxy.catalog.duplicate'
                                      : row.authenticated
                                        ? 'codex.proxy.catalog.authenticated'
                                        : 'codex.proxy.catalog.noAuth',
                                  )}
                                </>
                              )}
                            </small>
                          )}
                        </span>
                      </div>
                    ))}
                </div>
              )}
              {preview.rows.length > 100 && (
                <p className="codex-proxy-page-note">{t('codex.proxy.catalog.previewLimit')}</p>
              )}
              {(preview.invalid > 0 || preview.duplicates > 0) && (
                <div className="codex-resource-import-controls">
                  {preview.invalid > 0 && (
                    <button
                      type="button"
                      className={'btn btn-secondary compact' + (skipInvalid ? ' active' : '')}
                      disabled={busy}
                      aria-pressed={skipInvalid}
                      onClick={() => {
                        setSkipInvalid(!skipInvalid);
                        edit();
                      }}
                    >
                      {t('codex.proxy.catalog.skipInvalid')}
                    </button>
                  )}
                  {preview.duplicates > 0 && (
                    <button
                      type="button"
                      className={'btn btn-secondary compact' + (skipDuplicates ? ' active' : '')}
                      disabled={busy}
                      aria-pressed={skipDuplicates}
                      onClick={() => {
                        setSkipDuplicates(!skipDuplicates);
                        edit();
                      }}
                    >
                      {t('codex.proxy.catalog.skipDuplicates')}
                    </button>
                  )}
                </div>
              )}
            </div>
          )}

          {invalid && tab === 'paste' && pasteSubMode === 'single' && (
            <div className="codex-proxy-page-error" role="alert">
              {t('codex.proxy.catalog.invalidInput')}
            </div>
          )}
          {error && !directoryError && (
            <div className="codex-proxy-page-error" role="alert" tabIndex={-1}>
              {error}
            </div>
          )}

          <details className="codex-proxy-page-details codex-resource-import-notice">
            <summary>{t('common.advancedSettings')}</summary>
            <p className="codex-proxy-page-note">{t('codex.proxy.catalog.importNotice')}</p>
          </details>
        </div>

        <footer className="modal-footer">
          <button
            type="button"
            className="btn btn-secondary"
            disabled={busy && !onCancel}
            onClick={busy ? onCancel : onClose}
          >
            {t('common.cancel')}
          </button>
          <button
            type="button"
            className="btn btn-primary"
            disabled={busy || blocked}
            onClick={submit}
          >
            {busy ? <RefreshCw size={15} className="loading-spinner" /> : <Download size={15} />}
            {t(busy ? 'common.processing' : 'codex.proxy.catalog.import')}
          </button>
        </footer>
      </div>
    </div>,
    document.body,
  );
}
