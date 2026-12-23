import { useEffect, useState } from 'react';
import { AlertTriangle, X } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { subscribeTauriEvent } from '../../utils/tauriEventListener';
import { useAccountStore } from '../../stores/useAccountStore';
import { isPrivacyModeEnabledByDefault, maskSensitiveValue } from '../../utils/privacy';
import './AntigravitySwitchRollbackToast.css';

interface AntigravitySwitchRolledBackPayload {
  failedAccountId?: string;
  failedEmail?: string;
  restoredAccountId?: string | null;
  restoredEmail?: string | null;
  reason?: string;
}

export function AntigravitySwitchRollbackToast() {
  const { t } = useTranslation();
  const [notice, setNotice] = useState<AntigravitySwitchRolledBackPayload | null>(null);

  useEffect(() => {
    return subscribeTauriEvent<AntigravitySwitchRolledBackPayload>(
      'antigravity:switch-rolled-back',
      ({ payload }) => {
        if (!payload) return;
        setNotice(payload);
        const store = useAccountStore.getState();
        void store.fetchAccounts({ fresh: true, background: true });
        void store.fetchCurrentAccount();
      },
    );
  }, []);

  if (!notice) return null;

  const privacyMode = isPrivacyModeEnabledByDefault();
  const restored = notice.restoredEmail
    ? maskSensitiveValue(notice.restoredEmail, privacyMode)
    : null;
  const failed = notice.failedEmail
    ? maskSensitiveValue(notice.failedEmail, privacyMode)
    : '';

  const body = restored
    ? t('messages.antigravitySwitchRollbackToastBody', {
        restored,
        failed,
      })
    : t('messages.antigravitySwitchRollbackToastBodyFallback', {
        failed,
      });

  return (
    <div
      className="antigravity-rollback-toast"
      role="alert"
      aria-live="assertive"
    >
      <div className="antigravity-rollback-toast-icon" aria-hidden="true">
        <AlertTriangle size={18} />
      </div>
      <div className="antigravity-rollback-toast-content">
        <div className="antigravity-rollback-toast-title">
          {t('messages.antigravitySwitchRollbackToastTitle')}
        </div>
        <div className="antigravity-rollback-toast-body">{body}</div>
      </div>
      <button
        type="button"
        className="antigravity-rollback-toast-close"
        aria-label={t('common.close')}
        onClick={() => setNotice(null)}
      >
        <X size={14} />
      </button>
    </div>
  );
}
