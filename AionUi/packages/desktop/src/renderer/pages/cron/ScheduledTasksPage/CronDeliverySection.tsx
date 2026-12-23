/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React from 'react';
import { Tag } from '@arco-design/web-react';
import { useTranslation } from 'react-i18next';
import type { ICronDelivery, ICronDeliveryReason, ICronDeliveryStatus } from '@/common/adapter/ipcBridge';
import type { I18nKey } from '@/renderer/services/i18n/i18n-keys';
import { formatDateTime } from '@/renderer/services/i18n/format';

const DELIVERY_STATUS_KEY_MAP: Record<ICronDeliveryStatus, I18nKey> = {
  sending: 'cron.delivery.status.sending',
  accepted: 'cron.delivery.status.accepted',
  failed: 'cron.delivery.status.failed',
  unknown: 'cron.delivery.status.unknown',
};

const DELIVERY_STATUS_COLOR_MAP: Record<
  ICronDeliveryStatus,
  { color: 'arcoblue' | 'green' | 'red' | 'orange'; className: string }
> = {
  sending: {
    color: 'arcoblue',
    className: '!bg-primary-light-1 !border-primary-4 !text-primary-6',
  },
  accepted: {
    color: 'green',
    className: '!bg-success-light-1 !border-success-4 !text-success-6',
  },
  failed: {
    color: 'red',
    className: '!bg-danger-light-1 !border-danger-4 !text-danger-6',
  },
  unknown: {
    color: 'orange',
    className: '!bg-warning-light-1 !border-warning-4 !text-warning-6',
  },
};

const DELIVERY_REASON_KEY_MAP: Record<ICronDeliveryReason, I18nKey> = {
  rejected: 'cron.delivery.reason.rejected',
  http_error: 'cron.delivery.reason.http_error',
  not_running: 'cron.delivery.reason.not_running',
  unreachable: 'cron.delivery.reason.unreachable',
  no_context: 'cron.delivery.reason.no_context',
  unauthorized: 'cron.delivery.reason.unauthorized',
  bot_changed: 'cron.delivery.reason.bot_changed',
  no_text: 'cron.delivery.reason.no_text',
  unconfirmed: 'cron.delivery.reason.unconfirmed',
  interrupted: 'cron.delivery.reason.interrupted',
};

const isFiniteNumber = (value: unknown): value is number => typeof value === 'number' && Number.isFinite(value);

const getSafeStatusKey = (status: unknown): ICronDeliveryStatus | null => {
  if (typeof status === 'string' && Object.prototype.hasOwnProperty.call(DELIVERY_STATUS_KEY_MAP, status)) {
    return status as ICronDeliveryStatus;
  }
  return null;
};

const getSafeReasonKey = (reason: unknown): I18nKey | null => {
  if (typeof reason === 'string' && Object.prototype.hasOwnProperty.call(DELIVERY_REASON_KEY_MAP, reason)) {
    return DELIVERY_REASON_KEY_MAP[reason as ICronDeliveryReason];
  }
  return null;
};

const CronDeliverySection: React.FC<{ delivery?: ICronDelivery }> = ({ delivery }) => {
  const { t, i18n } = useTranslation();

  if (!delivery) {
    return null;
  }

  const last = delivery.last;
  const safeStatus = last ? getSafeStatusKey(last.status) : null;
  const statusStyle = safeStatus ? DELIVERY_STATUS_COLOR_MAP[safeStatus] : null;
  const reasonKey = last ? getSafeReasonKey(last.reason) : null;
  const hasHttpStatus = Boolean(last && isFiniteNumber(last.http_status));
  const hasCode = Boolean(last && isFiniteNumber(last.code));
  const acceptedParts = last && isFiniteNumber(last.accepted_parts) ? last.accepted_parts : 0;
  const isPartial = Boolean(last?.partial);
  const showMultiPartCount = Boolean(last && !isPartial && acceptedParts > 1);
  const hasWaitingUntil = Boolean(last && isFiniteNumber(last.waiting_until_ms) && last.waiting_until_ms > Date.now());

  return (
    <section data-testid='task-detail-weixin-delivery' className='flex flex-col gap-10px'>
      <h2 className='m-0 text-13px font-medium text-t-secondary'>{t('cron.delivery.title')}</h2>
      <div className='box-border rounded-12px border border-solid border-[var(--color-border-2)] bg-fill-2 px-16px py-14px'>
        {!last ? (
          <p className='m-0 text-13px leading-20px text-t-secondary'>{t('cron.delivery.notSentYet')}</p>
        ) : (
          <div className='flex flex-col gap-8px'>
            <div className='flex flex-wrap items-center gap-6px'>
              {safeStatus && statusStyle && (
                <Tag
                  size='small'
                  bordered
                  color={statusStyle.color}
                  className={`!h-auto !max-w-full !whitespace-normal !rounded-full !px-9px !py-2px !text-12px !leading-16px !font-medium !shadow-none ${statusStyle.className}`}
                >
                  {t(DELIVERY_STATUS_KEY_MAP[safeStatus])}
                </Tag>
              )}
              {last.redelivered === true && (
                <Tag
                  size='small'
                  bordered
                  color='arcoblue'
                  className='!rounded-full !px-8px !py-2px !text-12px !leading-16px !shadow-none'
                >
                  {t('cron.delivery.redelivered')}
                </Tag>
              )}
            </div>

            {isFiniteNumber(last.at_ms) && (
              <div className='text-12px leading-18px text-t-secondary'>{formatDateTime(last.at_ms, i18n.language)}</div>
            )}

            {(reasonKey || hasHttpStatus || hasCode) && (
              <div className='flex flex-wrap items-center gap-x-8px gap-y-4px text-13px leading-18px text-t-primary'>
                {reasonKey && <span>{t(reasonKey)}</span>}
                {hasHttpStatus && (
                  <span className='font-mono text-12px text-t-secondary'>
                    {t('cron.delivery.httpStatus', { status: last.http_status })}
                  </span>
                )}
                {hasCode && (
                  <span className='font-mono text-12px text-t-secondary'>
                    {t('cron.delivery.errorCode', { code: last.code })}
                  </span>
                )}
              </div>
            )}

            {isPartial && (
              <div className='text-12px leading-18px text-warning-6'>
                {t('cron.delivery.partialWithParts', { count: acceptedParts })}
              </div>
            )}

            {showMultiPartCount && (
              <div className='text-12px leading-18px text-t-secondary'>
                {t('cron.delivery.partsCount', { count: acceptedParts })}
              </div>
            )}

            {hasWaitingUntil && (
              <div className='text-12px leading-18px text-t-secondary'>
                {t('cron.delivery.waitingRetryUntil', {
                  time: formatDateTime(last.waiting_until_ms as number, i18n.language),
                })}
              </div>
            )}
          </div>
        )}
      </div>
    </section>
  );
};

export default CronDeliverySection;
