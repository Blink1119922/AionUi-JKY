/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { useEffect, useMemo, useState } from 'react';
import { Button, Popover } from '@arco-design/web-react';
import { ChartPie } from '@icon-park/react';
import classNames from 'classnames';
import { useTranslation } from 'react-i18next';
import {
  AGY_OFFICIAL_USAGE_ONLY_WARNING_CODE,
  type QuotaAccount,
  type QuotaProvider,
  type QuotaSnapshot,
  type QuotaWindow,
} from '@/common/types/quota';
import { useOptionalQuotaState } from '@renderer/components/layout/QuotaStateContext';
import { quotaDiagnostic } from '@renderer/pages/quota/quotaDiagnostic';
import { isQuotaWindowExpired, isUsagePercent } from '@renderer/pages/quota/quotaTrend';
import type { SiderTooltipProps } from '@renderer/utils/ui/siderTooltip';

const RESET_EXPIRY_BUFFER_MS = 50;
const MAX_TIMEOUT_MS = 2_147_483_647;

export const SIDER_QUOTA_PROVIDERS: ReadonlyArray<{ provider: QuotaProvider; label: string }> = [
  { provider: 'codex', label: 'Codex' },
  { provider: 'antigravity', label: 'AGY' },
  { provider: 'claude', label: 'Claude' },
];

type SummaryTone = 'normal' | 'warning' | 'danger' | 'info' | 'muted';

type ProviderSummaryItem = {
  provider: QuotaProvider;
  label: string;
  primaryText: string;
  metaText?: string;
  tooltipDetail?: string;
  tooltipNote?: React.ReactNode;
  tone: SummaryTone;
};

function toRemainingPercent(usedPercent: number): number {
  return Math.max(0, Math.min(100, Math.round(100 - usedPercent)));
}

function isSignedOutAccount(account: QuotaAccount): boolean {
  if (account.reason === 'SIGNED_OUT' || account.reason === 'No supported local account is signed in.') return true;
  if (account.email || account.failedAt !== undefined) return false;
  if (!account.reason) return true;
  return /not signed in|signed out/i.test(account.reason);
}

function findNextSnapshotResetTime(snapshot: QuotaSnapshot | undefined, now: number): number | undefined {
  if (!snapshot) return undefined;
  let earliest: number | undefined;
  for (const account of snapshot.accounts) {
    for (const window of account.windows) {
      if (window.expiredPendingRefresh === true || !window.resetsAt) continue;
      const resetAt = Date.parse(window.resetsAt);
      if (Number.isFinite(resetAt) && resetAt > now && (earliest === undefined || resetAt < earliest)) {
        earliest = resetAt;
      }
    }
  }
  return earliest;
}

function formatWindowValue(window: QuotaWindow, value: string): string {
  return window.label ? `${window.label} ${value}` : value;
}

function resolveProviderSummary(params: {
  provider: QuotaProvider;
  label: string;
  snapshot: QuotaSnapshot | undefined;
  loading: boolean;
  failed: boolean;
  now: number;
  timeFormat: Intl.DateTimeFormat;
  detailTimeFormat: Intl.DateTimeFormat;
  t: ReturnType<typeof useTranslation>['t'];
}): ProviderSummaryItem {
  const { provider, label, snapshot, loading, failed, now, timeFormat, detailTimeFormat, t } = params;

  if (!snapshot) {
    if (loading) {
      const text = t('common.quota.refreshing');
      return { provider, label, primaryText: text, tooltipDetail: text, tone: 'muted' };
    }
    if (failed) {
      const text = t('common.quota.siderLoadFailed');
      return { provider, label, primaryText: text, tooltipDetail: text, tone: 'warning' };
    }
    return { provider, label, primaryText: '—', tooltipDetail: '—', tone: 'muted' };
  }

  const account = snapshot.accounts.find((item) => item.provider === provider);
  if (!account) {
    const text = failed ? t('common.quota.siderLoadFailed') : t('common.quota.siderSignedOut');
    return { provider, label, primaryText: text, tooltipDetail: text, tone: failed ? 'warning' : 'muted' };
  }

  const isAgy = provider === 'antigravity';
  const officialUsageGuide =
    account.warningCode === AGY_OFFICIAL_USAGE_ONLY_WARNING_CODE ? t('common.quota.agyOfficialUsageGuide') : undefined;
  if (officialUsageGuide && account.status === 'ok' && account.windows.length === 0) {
    const guideLabel = t('common.quota.agyViewInAgy');
    return {
      provider,
      label,
      primaryText: guideLabel,
      tooltipNote: officialUsageGuide,
      tone: 'info',
    };
  }

  if (account.status === 'unavailable') {
    const signedOut = isSignedOutAccount(account);
    const text = signedOut ? t('common.quota.siderSignedOut') : t('common.quota.siderLoadFailed');
    const detail = [account.email, text].filter(Boolean).join(' · ');
    return {
      provider,
      label,
      primaryText: text,
      tooltipDetail: detail,
      tooltipNote: isAgy && (
        <>
          {account.reason && <div>{quotaDiagnostic(account.reason, t)}</div>}
          {officialUsageGuide && <div>{officialUsageGuide}</div>}
        </>
      ),
      tone: signedOut ? 'muted' : 'warning',
    };
  }

  const windowStates = account.windows.map((window) => {
    const expired = isQuotaWindowExpired(window, now);
    const used = window.usedPercent;
    const reading = !expired && isUsagePercent(used) ? { used, left: toRemainingPercent(used) } : undefined;
    return { window, expired, reading };
  });
  const validEntries = windowStates.flatMap(({ window, reading }) => (reading ? [{ window, left: reading.left }] : []));
  const expiredEntries = windowStates.filter((entry) => entry.expired);
  const isStale = account.status === 'stale';
  const readTimeText = Number.isFinite(account.fetchedAt) ? timeFormat.format(account.fetchedAt) : undefined;
  const staleMeta = readTimeText ? t('common.quota.siderStaleAt', { time: readTimeText }) : t('common.quota.stale');
  const minLeft = Math.min(...validEntries.map(({ left }) => left));
  const tone: SummaryTone =
    isStale || expiredEntries.length > 0 ? 'warning' : minLeft <= 10 ? 'danger' : minLeft <= 25 ? 'warning' : 'normal';

  if (isAgy && windowStates.length > 0) {
    const primaryText = windowStates
      .map(({ window, expired, reading }) =>
        formatWindowValue(window, expired ? t('common.quota.siderPendingRefresh') : reading ? `${reading.left}%` : '—')
      )
      .join(' · ');
    return {
      provider,
      label,
      primaryText,
      metaText: isStale ? staleMeta : undefined,
      tone,
      tooltipNote: (
        <>
          {windowStates.map(({ window, expired, reading }) => {
            const reset = Date.parse(window.resetsAt ?? '');
            const fullLabel = window.longLabel || window.label;
            const description = expired
              ? t('common.quota.windowExpiredPendingRefresh', { window: fullLabel })
              : reading
                ? t('common.quota.windowDetail', {
                    window: fullLabel,
                    left: reading.left,
                    used: Math.round(reading.used),
                  })
                : t('common.quota.windowUnknown', { window: fullLabel });
            return (
              <div key={window.key}>
                {description}
                {Number.isFinite(reset) && ` · ${t('common.quota.resetsAt', { time: detailTimeFormat.format(reset) })}`}
              </div>
            );
          })}
          {Number.isFinite(account.fetchedAt) && (
            <div>{t('common.quota.readAt', { time: detailTimeFormat.format(account.fetchedAt) })}</div>
          )}
          {isStale && account.failedAt !== undefined && Number.isFinite(account.failedAt) && (
            <div>{t('common.quota.failedAt', { time: detailTimeFormat.format(account.failedAt) })}</div>
          )}
          {isStale && account.reason && <div>{quotaDiagnostic(account.reason, t)}</div>}
          {officialUsageGuide && <div>{officialUsageGuide}</div>}
        </>
      ),
    };
  }

  if (validEntries.length > 0) {
    const primaryText = validEntries.map(({ window, left }) => formatWindowValue(window, `${left}%`)).join(' · ');
    const metaParts: string[] = [];
    if (expiredEntries.length > 0) {
      metaParts.push(t('common.quota.siderPendingRefresh'));
    }
    if (isStale) {
      metaParts.push(staleMeta);
    }
    const metaText = metaParts.length > 0 ? metaParts.join(' · ') : undefined;
    const detail = [account.email, primaryText, metaText].filter(Boolean).join(' · ');
    return { provider, label, primaryText, metaText, tooltipDetail: detail, tone };
  }

  if (expiredEntries.length > 0) {
    const pendingLabel = t('common.quota.siderPendingRefresh');
    const firstLabel = expiredEntries[0].window.label;
    const primaryText = firstLabel ? `${firstLabel} ${pendingLabel}` : pendingLabel;
    const metaText = readTimeText ? t('common.quota.siderStaleAt', { time: readTimeText }) : undefined;
    const detail = [account.email, primaryText, metaText].filter(Boolean).join(' · ');
    return { provider, label, primaryText, metaText, tooltipDetail: detail, tone: 'warning' };
  }

  const fallbackText =
    isStale || account.failedAt !== undefined || account.reason
      ? t('common.quota.siderLoadFailed')
      : t('common.quota.unavailable');
  return {
    provider,
    label,
    primaryText: fallbackText,
    metaText: isStale && readTimeText ? staleMeta : undefined,
    tooltipDetail: [account.email, fallbackText].filter(Boolean).join(' · '),
    tooltipNote: officialUsageGuide,
    tone: 'warning',
  };
}

function getInlineToneClass(tone: SummaryTone): string {
  switch (tone) {
    case 'danger':
      return 'text-danger-6';
    case 'warning':
      return 'text-warning-6';
    case 'info':
      return 'text-primary-6';
    case 'muted':
      return 'text-t-tertiary';
    default:
      return 'text-t-primary';
  }
}

export interface SiderQuotaSummaryProps {
  collapsed: boolean;
  floating?: boolean;
  tooltipResetKey?: string;
  isMobile: boolean;
  isQuotaActive: boolean;
  siderTooltipProps?: SiderTooltipProps;
  onQuotaClick: () => void;
}

const SiderQuotaSummary: React.FC<SiderQuotaSummaryProps> = ({
  collapsed,
  floating = false,
  tooltipResetKey,
  isMobile,
  isQuotaActive,
  siderTooltipProps,
  onQuotaClick,
}) => {
  const { t, i18n } = useTranslation();
  const quotaState = useOptionalQuotaState();
  const [resetTick, setResetTick] = useState(0);
  const [hoverVisible, setHoverVisible] = useState(false);
  const [prevTooltipResetKey, setPrevTooltipResetKey] = useState(tooltipResetKey);
  if (tooltipResetKey !== prevTooltipResetKey) {
    setPrevTooltipResetKey(tooltipResetKey);
    if (hoverVisible) {
      setHoverVisible(false);
    }
  }
  const now = Date.now();
  const snapshot = quotaState?.snapshot;
  const loading = quotaState?.loading ?? false;
  const failed = quotaState?.failed ?? false;
  const nextResetAt = findNextSnapshotResetTime(snapshot, now);

  useEffect(() => {
    if (nextResetAt === undefined) return;
    const delay = Math.min(MAX_TIMEOUT_MS, Math.max(0, nextResetAt - Date.now() + RESET_EXPIRY_BUFFER_MS));
    const timer = window.setTimeout(() => {
      setResetTick((tick) => tick + 1);
    }, delay);
    return () => window.clearTimeout(timer);
  }, [nextResetAt, resetTick]);

  const language = i18n.resolvedLanguage ?? i18n.language;
  const timeFormat = useMemo(
    () => new Intl.DateTimeFormat(language || undefined, { hour: '2-digit', minute: '2-digit' }),
    [language]
  );
  const detailTimeFormat = useMemo(
    () => new Intl.DateTimeFormat(language || undefined, { dateStyle: 'medium', timeStyle: 'short' }),
    [language]
  );

  const quotaLabel = t('common.quota.title');
  const items = quotaState
    ? SIDER_QUOTA_PROVIDERS.map(({ provider, label }) =>
        resolveProviderSummary({
          provider,
          label,
          snapshot,
          loading,
          failed,
          now,
          timeFormat,
          detailTimeFormat,
          t,
        })
      )
    : [];

  const updatedTimeLabel =
    snapshot && Number.isFinite(snapshot.updatedAt)
      ? t('common.quota.lastUpdated', { time: timeFormat.format(snapshot.updatedAt) })
      : undefined;

  const tooltipContent = (
    <div data-testid='sider-quota-tooltip-content' className='min-w-190px py-2px flex flex-col gap-6px'>
      <div className='flex items-center justify-between gap-10px'>
        <span className='text-12px font-600'>{quotaLabel}</span>
        {updatedTimeLabel && <span className='text-11px opacity-75'>{updatedTimeLabel}</span>}
      </div>
      {items.length > 0 && (
        <div className='flex flex-col gap-4px'>
          {items.map((item) => (
            <div
              key={item.provider}
              data-testid={`sider-quota-tooltip-row-${item.provider}`}
              className='flex flex-col gap-2px text-12px leading-16px'
            >
              <div className='flex items-center justify-between gap-12px'>
                <span className='opacity-80 shrink-0'>{item.label}</span>
                <span className='font-500 text-right'>
                  {item.primaryText}
                  {item.metaText ? <span className='ms-4px text-11px opacity-75'>{`(${item.metaText})`}</span> : null}
                </span>
              </div>
              {item.tooltipNote ? (
                <div
                  data-testid={`sider-quota-tooltip-detail-${item.provider}`}
                  className='text-11px leading-15px opacity-80 whitespace-normal break-words max-w-240px'
                >
                  {item.tooltipNote}
                </div>
              ) : null}
            </div>
          ))}
        </div>
      )}
    </div>
  );

  const isNoHoverDevice =
    typeof window !== 'undefined' &&
    typeof window.matchMedia === 'function' &&
    (window.matchMedia('(hover: none)').matches || window.matchMedia('(pointer: coarse)').matches);
  const popupVisible = siderTooltipProps?.popupVisible;
  const isTooltipDisabled =
    isNoHoverDevice || (collapsed && (popupVisible === false || Boolean(siderTooltipProps?.disabled)));
  const resolvedPopupVisible = isTooltipDisabled ? false : hoverVisible;
  const resolvedGetPopupContainer = floating || !collapsed ? () => document.body : siderTooltipProps?.getPopupContainer;

  const handleClick = () => {
    setHoverVisible(false);
    onQuotaClick();
  };

  const trigger = collapsed ? (
    <Button
      type={floating ? 'secondary' : 'text'}
      size='small'
      aria-label={quotaLabel}
      aria-current={isQuotaActive ? 'page' : undefined}
      data-testid='sider-quota-summary'
      onClick={handleClick}
      className={classNames(
        floating
          ? 'layout-collapsed-quota-trigger !w-34px !h-34px !p-0 !inline-flex !items-center !justify-center !rounded-8px shadow-sm border border-solid border-[var(--color-border-2)] !bg-2 !text-t-secondary hover:!bg-fill-3 hover:!text-t-primary active:!bg-fill-4'
          : '!w-full !h-34px !mb-2px !p-0 !border-0 !bg-transparent !flex !items-center !justify-center !rd-0.5rem !text-t-primary',
        !floating && isMobile && 'sider-footer-btn-mobile',
        !floating && (isQuotaActive ? '!bg-fill-3' : 'hover:!bg-fill-3 active:!bg-fill-4'),
        floating && isQuotaActive && '!bg-fill-3 !text-t-primary !border-primary-6'
      )}
    >
      <span className='size-20px flex items-center justify-center shrink-0' aria-hidden='true'>
        <ChartPie theme='outline' size='16' fill='currentColor' />
      </span>
    </Button>
  ) : (
    <button
      type='button'
      aria-label={quotaLabel}
      aria-current={isQuotaActive ? 'page' : undefined}
      data-testid='sider-quota-summary'
      onClick={handleClick}
      className={classNames(
        'w-full mb-4px border-0 bg-transparent text-left flex flex-col gap-4px rd-0.5rem px-8px py-6px cursor-pointer transition-colors text-t-primary',
        isMobile && 'sider-footer-btn-mobile',
        isQuotaActive ? 'bg-fill-3' : 'hover:bg-fill-3 active:bg-fill-4'
      )}
    >
      <div className='w-full flex items-center gap-6px'>
        <span className='size-18px flex items-center justify-center shrink-0 text-t-secondary' aria-hidden='true'>
          <ChartPie theme='outline' size='14' fill='currentColor' />
        </span>
        <span className='text-12px font-600 leading-18px text-t-primary truncate'>{quotaLabel}</span>
        {failed && snapshot && (
          <span className='ms-auto text-10px text-warning-6 truncate shrink-0'>
            {updatedTimeLabel ?? t('common.quota.stale')}
          </span>
        )}
      </div>
      {items.length > 0 && (
        <div className='w-full flex flex-col gap-2px ps-2px'>
          {items.map((item) => (
            <div
              key={item.provider}
              data-testid={`sider-quota-row-${item.provider}`}
              title={item.tooltipDetail}
              className='w-full flex items-center justify-between gap-6px text-11px leading-16px'
            >
              <span className='text-t-secondary shrink-0'>{item.label}</span>
              <span
                className={classNames(
                  'min-w-0 text-right font-500',
                  item.provider === 'antigravity' ? 'break-words' : 'truncate',
                  getInlineToneClass(item.tone)
                )}
              >
                <span>{item.primaryText}</span>
                {item.metaText && <span className='ms-4px text-10px font-400 text-warning-6'>{item.metaText}</span>}
              </span>
            </div>
          ))}
        </div>
      )}
    </button>
  );

  return (
    <Popover
      className='sider-quota-popover'
      trigger={isTooltipDisabled ? [] : 'hover'}
      disabled={isTooltipDisabled}
      unmountOnExit
      popupHoverStay={false}
      getPopupContainer={resolvedGetPopupContainer}
      popupVisible={resolvedPopupVisible}
      onVisibleChange={(visible) => {
        if (!isTooltipDisabled) {
          setHoverVisible(visible);
        }
      }}
      content={tooltipContent}
      position='right'
    >
      {trigger}
    </Popover>
  );
};

export default SiderQuotaSummary;
