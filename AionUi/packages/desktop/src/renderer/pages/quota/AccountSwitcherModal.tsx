/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React from 'react';
import { Modal } from '@arco-design/web-react';
import { useTranslation } from 'react-i18next';
import { isBackendHttpError } from '@/common/adapter/httpBridge';
import type { QuotaProvider, SwitchQuotaAccountPreconditionError } from '@/common/types/quota';

export type PendingSwitchPrecondition = {
  provider: QuotaProvider;
  accountKey: string;
  displayAccount: string;
  precondition: SwitchQuotaAccountPreconditionError;
};

export type PendingRemoveAccount = {
  provider: QuotaProvider;
  accountKey: string;
  displayAccount: string;
};

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return value !== null && typeof value === 'object' ? (value as Record<string, unknown>) : undefined;
}

function parseInFlightConversations(raw: unknown): SwitchQuotaAccountPreconditionError['inFlightConversations'] {
  if (!Array.isArray(raw)) return [];
  return raw.flatMap((entry) => {
    const obj = asRecord(entry);
    if (!obj || typeof obj.id !== 'string') return [];
    const title = typeof obj.title === 'string' && obj.title.trim() ? obj.title : undefined;
    const isTeam = obj.isTeam === true || obj.is_team === true;
    return [{ id: obj.id, title, isTeam }];
  });
}

function parseExternalProcesses(raw: unknown): SwitchQuotaAccountPreconditionError['externalProcesses'] {
  if (!Array.isArray(raw)) return [];
  return raw.flatMap((entry) => {
    const obj = asRecord(entry);
    if (!obj || typeof obj.pid !== 'number' || typeof obj.name !== 'string') return [];
    return [{ pid: obj.pid, name: obj.name }];
  });
}

export function extractSwitchPreconditionError(error: unknown): SwitchQuotaAccountPreconditionError | undefined {
  const errObj = asRecord(error);
  const isPrecondition =
    (isBackendHttpError(error) && error.status === 409 && error.code === 'ACCOUNT_SWITCH_PRECONDITION') ||
    errObj?.code === 'ACCOUNT_SWITCH_PRECONDITION';
  if (!isPrecondition) return undefined;

  const body = isBackendHttpError(error) ? asRecord(error.body) : undefined;
  const details = isBackendHttpError(error) ? asRecord(error.details) : asRecord(errObj?.details);
  const source = details ?? body ?? errObj ?? {};

  return {
    code: 'ACCOUNT_SWITCH_PRECONDITION',
    inFlightConversations: parseInFlightConversations(source.inFlightConversations ?? source.in_flight_conversations),
    externalProcesses: parseExternalProcesses(source.externalProcesses ?? source.external_processes),
  };
}

export function AccountSwitchPreconditionModal({
  pending,
  loading,
  onConfirmForce,
  onCancel,
}: {
  pending: PendingSwitchPrecondition | null;
  loading: boolean;
  onConfirmForce: () => void;
  onCancel: () => void;
}) {
  const { t } = useTranslation();
  const inFlight = pending?.precondition.inFlightConversations ?? [];
  const external = pending?.precondition.externalProcesses ?? [];

  return (
    <Modal
      visible={Boolean(pending)}
      unmountOnExit
      title={t('common.quota.switchPreconditionTitle')}
      okText={t('common.quota.switchForceConfirm')}
      cancelText={t('common.cancel')}
      confirmLoading={loading}
      onOk={onConfirmForce}
      onCancel={onCancel}
    >
      {pending && (
        <div className='flex flex-col gap-12px text-13px text-t-primary'>
          <p className='m-0 text-t-secondary leading-20px'>
            {t('common.quota.switchPreconditionDesc', { account: pending.displayAccount })}
          </p>
          {inFlight.length > 0 && (
            <div>
              <div className='font-600 mb-4px'>{t('common.quota.switchInFlightTitle')}</div>
              <ul className='m-0 ps-18px flex flex-col gap-4px'>
                {inFlight.map((conv) => (
                  <li key={conv.id}>
                    <span>{conv.title ?? conv.id}</span>
                    {conv.isTeam && (
                      <span className='ms-6px text-11px px-6px py-0.5px rd-6px bg-fill-2 text-t-secondary'>
                        {t('common.quota.switchInFlightTeamTag')}
                      </span>
                    )}
                  </li>
                ))}
              </ul>
            </div>
          )}
          {external.length > 0 && (
            <div>
              <div className='font-600 mb-4px'>{t('common.quota.switchExternalProcessesTitle')}</div>
              <ul className='m-0 ps-18px flex flex-col gap-4px'>
                {external.map((proc) => (
                  <li key={`${proc.name}-${proc.pid}`}>{`${proc.name} (PID ${proc.pid})`}</li>
                ))}
              </ul>
            </div>
          )}
        </div>
      )}
    </Modal>
  );
}

export function RemoveSavedAccountModal({
  pending,
  loading,
  onConfirmRemove,
  onCancel,
}: {
  pending: PendingRemoveAccount | null;
  loading: boolean;
  onConfirmRemove: () => void;
  onCancel: () => void;
}) {
  const { t } = useTranslation();

  return (
    <Modal
      visible={Boolean(pending)}
      unmountOnExit
      title={t('common.quota.removeAccountTitle')}
      okText={t('common.delete')}
      okButtonProps={{ status: 'danger' }}
      cancelText={t('common.cancel')}
      confirmLoading={loading}
      onOk={onConfirmRemove}
      onCancel={onCancel}
    >
      {pending && (
        <p className='m-0 text-13px text-t-secondary leading-20px'>
          {t('common.quota.removeAccountConfirm', { account: pending.displayAccount })}
        </p>
      )}
    </Modal>
  );
}
