/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { useMemo, useState } from 'react';
import { Alert, Button } from '@arco-design/web-react';
import { Refresh } from '@icon-park/react';
import { useTranslation } from 'react-i18next';
import { quota } from '@/common/adapter/ipcBridge';
import type { QuotaProvider, SavedQuotaAccountSummary } from '@/common/types/quota';
import AionSelect from '@renderer/components/base/AionSelect';
import {
  QuotaStateProvider,
  useOptionalQuotaState,
  useQuotaState,
} from '@renderer/components/layout/QuotaStateContext';
import {
  AccountSwitchPreconditionModal,
  extractSwitchPreconditionError,
  type PendingRemoveAccount,
  type PendingSwitchPrecondition,
  RemoveSavedAccountModal,
} from './AccountSwitcherModal';
import QuotaAccountCard from './QuotaAccountCard';
import { QUOTA_REFRESH_INTERVALS } from './useQuotaAutoRefresh';

type ActionNotice = {
  type: 'success' | 'error';
  content: string;
};

function QuotaPageContent() {
  const { t, i18n } = useTranslation();
  const { snapshot, loading, failed, intervalMinutes, setIntervalMinutes, refreshNow, applySnapshot } = useQuotaState();
  const [notice, setNotice] = useState<ActionNotice | null>(null);
  const [busyAccountKey, setBusyAccountKey] = useState<string | null>(null);
  const [pendingPrecondition, setPendingPrecondition] = useState<PendingSwitchPrecondition | null>(null);
  const [pendingRemove, setPendingRemove] = useState<PendingRemoveAccount | null>(null);
  const language = i18n.resolvedLanguage ?? i18n.language;
  const dateFormat = useMemo(
    () => new Intl.DateTimeFormat(language, { dateStyle: 'medium', timeStyle: 'short' }),
    [language]
  );

  const performSwitch = async (
    provider: QuotaProvider,
    accountKey: string,
    displayAccount: string,
    force?: boolean
  ) => {
    const busyToken = `${provider}:${accountKey}`;
    setBusyAccountKey(busyToken);
    setNotice(null);
    try {
      const result = await quota.switchAccount.invoke(
        force ? { provider, accountKey, force: true } : { provider, accountKey }
      );
      applySnapshot(result);
      setPendingPrecondition(null);
      setNotice({
        type: 'success',
        content: t('common.quota.switchSuccess', { account: displayAccount }),
      });
    } catch (error) {
      const precondition = !force ? extractSwitchPreconditionError(error) : undefined;
      if (precondition) {
        setPendingPrecondition({ provider, accountKey, displayAccount, precondition });
        return;
      }
      setNotice({ type: 'error', content: t('common.quota.switchFailed') });
    } finally {
      setBusyAccountKey(null);
    }
  };

  const handleSwitchAccount = (provider: QuotaProvider, saved: SavedQuotaAccountSummary) => {
    void performSwitch(provider, saved.accountKey, saved.displayAccount);
  };

  const handleConfirmForceSwitch = () => {
    if (!pendingPrecondition) return;
    const { provider, accountKey, displayAccount } = pendingPrecondition;
    void performSwitch(provider, accountKey, displayAccount, true);
  };

  const handleRequestRemoveAccount = (provider: QuotaProvider, saved: SavedQuotaAccountSummary) => {
    setPendingRemove({
      provider,
      accountKey: saved.accountKey,
      displayAccount: saved.displayAccount,
    });
  };

  const handleConfirmRemoveAccount = async () => {
    if (!pendingRemove) return;
    const { provider, accountKey, displayAccount } = pendingRemove;
    setBusyAccountKey(`${provider}:${accountKey}`);
    setNotice(null);
    try {
      const result = await quota.removeAccount.invoke({ provider, accountKey });
      applySnapshot(result);
      setPendingRemove(null);
      setNotice({
        type: 'success',
        content: t('common.quota.removeAccountSuccess', { account: displayAccount }),
      });
    } catch {
      setNotice({ type: 'error', content: t('common.quota.removeAccountFailed') });
    } finally {
      setBusyAccountKey(null);
    }
  };

  return (
    <div className='size-full flex flex-col bg-2'>
      <main className='flex-1 min-h-0 overflow-y-auto'>
        <div className='max-w-720px mx-auto px-20px pt-24px pb-12px'>
          <h1 className='text-20px font-600 text-t-primary mt-0 mb-18px'>{t('common.quota.title')}</h1>
          {failed && (
            <Alert
              className='mb-18px'
              type='warning'
              content={snapshot ? t('common.quota.refreshFailedSaved') : t('common.quota.refreshFailed')}
            />
          )}
          {notice && (
            <Alert
              className='mb-18px'
              type={notice.type}
              content={notice.content}
              closable
              onClose={() => setNotice(null)}
            />
          )}
          {snapshot?.accounts.map((account) => (
            <QuotaAccountCard
              key={account.provider}
              account={account}
              history={snapshot.history[account.provider]}
              dateFormat={dateFormat}
              language={language}
              busyAccountKey={busyAccountKey}
              onSwitchAccount={handleSwitchAccount}
              onRemoveAccount={handleRequestRemoveAccount}
            />
          ))}
          {!snapshot && loading && <div role='status'>{t('common.quota.refreshing')}</div>}
        </div>
      </main>
      <div className='shrink-0 b-t-1 b-t-solid b-[var(--color-border-2)] px-20px py-10px flex flex-wrap items-center gap-12px text-13px text-t-secondary'>
        {snapshot && (
          <time dateTime={new Date(snapshot.updatedAt).toISOString()}>
            {t('common.quota.lastUpdated', { time: dateFormat.format(snapshot.updatedAt) })}
          </time>
        )}
        <div className='flex-1' />
        <span id='quota-refresh-label'>{t('common.quota.autoRefresh')}</span>
        <AionSelect
          aria-labelledby='quota-refresh-label'
          size='small'
          className='w-120px'
          value={intervalMinutes}
          onChange={setIntervalMinutes}
          options={QUOTA_REFRESH_INTERVALS.map((minutes) => ({
            value: minutes,
            label: minutes === 0 ? t('common.quota.off') : t('common.quota.everyMinutes', { minutes }),
          }))}
        />
        <Button
          size='small'
          icon={<Refresh theme='outline' size='14' />}
          loading={loading}
          disabled={loading}
          onClick={() => {
            setNotice(null);
            void refreshNow('manual');
          }}
        >
          {loading ? t('common.quota.refreshing') : t('common.refresh')}
        </Button>
      </div>
      <AccountSwitchPreconditionModal
        pending={pendingPrecondition}
        loading={Boolean(busyAccountKey && pendingPrecondition)}
        onConfirmForce={handleConfirmForceSwitch}
        onCancel={() => setPendingPrecondition(null)}
      />
      <RemoveSavedAccountModal
        pending={pendingRemove}
        loading={Boolean(busyAccountKey && pendingRemove)}
        onConfirmRemove={() => void handleConfirmRemoveAccount()}
        onCancel={() => setPendingRemove(null)}
      />
    </div>
  );
}

export default function QuotaPage() {
  const shared = useOptionalQuotaState();
  if (!shared) {
    return (
      <QuotaStateProvider>
        <QuotaPageContent />
      </QuotaStateProvider>
    );
  }
  return <QuotaPageContent />;
}
