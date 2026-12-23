import React, { useEffect, useState } from 'react';
import { Button, Tooltip } from '@arco-design/web-react';
import { CloseSmall } from '@icon-park/react';
import { useTranslation } from 'react-i18next';
import {
  AGY_OFFICIAL_USAGE_DOCS_URL,
  AGY_OFFICIAL_USAGE_ONLY_WARNING_CODE,
  type QuotaAccount,
  type QuotaExtraUsage,
  type QuotaHistoryPoint,
  type QuotaProvider,
  type QuotaWindow,
  type SavedQuotaAccountSummary,
} from '@/common/types/quota';
import { openExternalUrl } from '@renderer/utils/platform';
import { quotaDiagnostic } from './quotaDiagnostic';
import { getQuotaTrend, isQuotaWindowExpired, isUsagePercent, selectTrendWindow } from './quotaTrend';

const RING_RADIUS = 21;
const RING_CIRCUMFERENCE = 2 * Math.PI * RING_RADIUS;
const CHART_WIDTH = 600;
const CHART_HEIGHT = 56;
const RESET_EXPIRY_BUFFER_MS = 50;
const MAX_TIMEOUT_MS = 2_147_483_647;

function findNextWindowResetTime(account: QuotaAccount, now: number): number | undefined {
  let earliest: number | undefined;
  const inspectWindows = (windows: QuotaWindow[] | undefined) => {
    if (!windows) return;
    for (const window of windows) {
      if (window.expiredPendingRefresh === true || !window.resetsAt) continue;
      const resetAt = Date.parse(window.resetsAt);
      if (Number.isFinite(resetAt) && resetAt > now && (earliest === undefined || resetAt < earliest)) {
        earliest = resetAt;
      }
    }
  };
  inspectWindows(account.windows);
  for (const saved of account.savedAccounts ?? []) {
    if (!saved.isActive) {
      inspectWindows(saved.windows);
    }
  }
  return earliest;
}

function formatWindow(window: QuotaWindow, language: string) {
  const seconds = window.windowSeconds;
  if (!seconds) return window.longLabel;

  const unit = seconds % 86400 === 0 ? 'day' : seconds % 3600 === 0 ? 'hour' : 'minute';
  const duration = seconds / { day: 86400, hour: 3600, minute: 60 }[unit];
  const period = new Intl.NumberFormat(language, { style: 'unit', unit, unitDisplay: 'long' }).format(duration);
  if (window.key.startsWith('agy_')) return `${window.longLabel} · ${period}`;

  const model = window.key.startsWith('seven_day_')
    ? window.label.replace(/^7d\s+/, '')
    : window.key.startsWith('ag_') && !/^\d+\s*(hours?|days?|min)/i.test(window.longLabel)
      ? window.longLabel
      : undefined;
  return model ? `${period} · ${model}` : period;
}

function formatMoney(amount: number, currency: string | undefined, language: string): string {
  const code = currency?.trim() || 'USD';
  try {
    return new Intl.NumberFormat(language, {
      style: 'currency',
      currency: code,
      minimumFractionDigits: 2,
      maximumFractionDigits: 2,
    }).format(amount);
  } catch {
    return `${code} ${amount.toFixed(2)}`;
  }
}

function formatExtraUsage(
  extraUsage: QuotaExtraUsage,
  language: string,
  t: ReturnType<typeof useTranslation>['t']
): string {
  if (typeof extraUsage.used === 'number' && typeof extraUsage.limit === 'number') {
    const base = t('common.quota.extraUsageWithLimit', {
      used: formatMoney(extraUsage.used, extraUsage.currency, language),
      limit: formatMoney(extraUsage.limit, extraUsage.currency, language),
    });
    return isUsagePercent(extraUsage.utilization) ? `${base} (${Math.round(extraUsage.utilization)}%)` : base;
  }
  if (typeof extraUsage.used === 'number') {
    return t('common.quota.extraUsageUsedOnly', {
      used: formatMoney(extraUsage.used, extraUsage.currency, language),
    });
  }
  return t('common.quota.extraUsageEnabled');
}

function ReadTime({ value, label }: { value: number; label: string }) {
  return <time dateTime={new Date(value).toISOString()}>{label}</time>;
}

function QuotaRing({
  window,
  dateFormat,
  language,
  now,
}: {
  window: QuotaWindow;
  dateFormat: Intl.DateTimeFormat;
  language: string;
  now: number;
}) {
  const { t } = useTranslation();
  const expired = isQuotaWindowExpired(window, now);
  const used = window.usedPercent;
  const left = !expired && isUsagePercent(used) ? Math.round(100 - used) : undefined;
  const ringColor =
    left === undefined || left > 25
      ? 'var(--color-text-1)'
      : left <= 10
        ? 'rgb(var(--danger-6))'
        : 'rgb(var(--warning-6))';
  const reset = Date.parse(window.resetsAt ?? '');
  const title = formatWindow(window, language);
  const details = expired
    ? t('common.quota.windowExpiredPendingRefresh', { window: title })
    : isUsagePercent(used)
      ? t('common.quota.windowDetail', { window: title, left, used: Math.round(used) })
      : t('common.quota.windowUnknown', { window: title });

  return (
    <Tooltip
      position='bottom'
      content={
        <div>
          <div>{details}</div>
          {Number.isFinite(reset) && <div>{t('common.quota.resetsAt', { time: dateFormat.format(reset) })}</div>}
        </div>
      }
    >
      <div className='w-56px flex flex-col items-center cursor-default' tabIndex={0} aria-label={details}>
        <svg width='46' height='46' viewBox='0 0 46 46' aria-hidden='true'>
          <circle cx='23' cy='23' r={RING_RADIUS} stroke='var(--color-fill-3)' strokeWidth='4' fill='none' />
          {left !== undefined && left > 0 && (
            <circle
              cx='23'
              cy='23'
              r={RING_RADIUS}
              stroke={ringColor}
              strokeWidth='4'
              fill='none'
              strokeLinecap='round'
              strokeDasharray={`${(left / 100) * RING_CIRCUMFERENCE} ${RING_CIRCUMFERENCE}`}
              transform='rotate(-90 23 23)'
            />
          )}
          <text
            x='50%'
            y='50%'
            dominantBaseline='central'
            textAnchor='middle'
            fontSize='12'
            fontWeight='600'
            fill='var(--color-text-1)'
          >
            {left === undefined ? '—' : `${left}%`}
          </text>
        </svg>
        <span className='text-12px text-t-secondary mt-2px text-center leading-14px break-words max-w-full'>
          {window.label}
        </span>
      </div>
    </Tooltip>
  );
}

type QuotaTrend = NonNullable<ReturnType<typeof getQuotaTrend>>;

function trendY(percent: number) {
  return 4 + (1 - Math.min(100, percent) / 100) * (CHART_HEIGHT - 8);
}

function QuotaTrendReadings({ trend }: { trend: QuotaTrend }) {
  const { start, end, readings, projected, runOutAt } = trend;
  const reading = readings[readings.length - 1];
  const x = (time: number) => ((time - start) / (end - start)) * CHART_WIDTH;
  const points = readings.map(({ time, used }) => `${x(time)},${trendY(used)}`).join(' ');
  const multiple = readings.length > 1;

  return (
    <>
      {multiple && (
        <polygon
          points={`${points} ${x(reading.time)},${trendY(0)} ${x(readings[0].time)},${trendY(0)}`}
          fill='rgba(var(--primary-6), 0.12)'
        />
      )}
      {projected !== undefined && (
        <polyline
          points={`${x(reading.time)},${trendY(reading.used)} ${x(runOutAt ?? end)},${trendY(projected)}`}
          fill='none'
          stroke='rgb(var(--primary-4))'
          strokeWidth='1.5'
          strokeDasharray='5 5'
          vectorEffect='non-scaling-stroke'
        />
      )}
      {multiple ? (
        <polyline
          points={points}
          fill='none'
          stroke='rgb(var(--primary-6))'
          strokeWidth='2'
          vectorEffect='non-scaling-stroke'
        />
      ) : (
        <circle cx={x(reading.time)} cy={trendY(reading.used)} r='3' fill='rgb(var(--primary-6))' />
      )}
    </>
  );
}

function QuotaTrendChart({ trend, label }: { trend?: QuotaTrend; label: string }) {
  return (
    <svg
      width='100%'
      height={CHART_HEIGHT}
      viewBox={`0 0 ${CHART_WIDTH} ${CHART_HEIGHT}`}
      preserveAspectRatio='none'
      className='block mt-10px'
      role='img'
      aria-label={label}
    >
      {(trend?.hasDuration ?? true) && (
        <polyline
          data-testid='quota-pace-line'
          points={`0,${trendY(0)} ${CHART_WIDTH},${trendY(100)}`}
          fill='none'
          stroke='var(--color-border-3)'
          strokeDasharray='2 4'
          vectorEffect='non-scaling-stroke'
        />
      )}
      {trend && <QuotaTrendReadings trend={trend} />}
    </svg>
  );
}

type QuotaAccountCardProps = {
  account: QuotaAccount;
  history?: QuotaHistoryPoint[];
  dateFormat: Intl.DateTimeFormat;
  language: string;
  busyAccountKey?: string | null;
  onSwitchAccount?: (provider: QuotaProvider, saved: SavedQuotaAccountSummary) => void;
  onRemoveAccount?: (provider: QuotaProvider, saved: SavedQuotaAccountSummary) => void;
};

export default function QuotaAccountCard({
  account,
  history = [],
  dateFormat,
  language,
  busyAccountKey,
  onSwitchAccount,
  onRemoveAccount,
}: QuotaAccountCardProps) {
  const { t } = useTranslation();
  const [resetTick, setResetTick] = useState(0);
  const isAgy = account.provider === 'antigravity';
  const showOfficialGuide = account.warningCode === AGY_OFFICIAL_USAGE_ONLY_WARNING_CODE;
  const guideOnly = showOfficialGuide && account.status === 'ok' && account.windows.length === 0;
  const now = Date.now();
  const nextResetAt = findNextWindowResetTime(account, now);

  useEffect(() => {
    if (nextResetAt === undefined) return;
    const delay = Math.min(MAX_TIMEOUT_MS, Math.max(0, nextResetAt - Date.now() + RESET_EXPIRY_BUFFER_MS));
    const timer = window.setTimeout(() => {
      setResetTick((tick) => tick + 1);
    }, delay);
    return () => window.clearTimeout(timer);
  }, [nextResetAt, resetTick]);

  const hasExpiredWindow = account.windows.some((window) => isQuotaWindowExpired(window, now));
  const primaryWindow = account.windows[0];
  const primaryWindowExpired = primaryWindow ? isQuotaWindowExpired(primaryWindow, now) : false;
  const trendWindow = !isAgy && account.status === 'ok' ? selectTrendWindow(account.windows, now) : undefined;
  const trend = trendWindow && getQuotaTrend(trendWindow, history, account.fetchedAt, now);
  const agyPaceWindows =
    isAgy && account.status !== 'unavailable'
      ? account.windows.flatMap((window) => {
          const reset = Date.parse(window.resetsAt ?? '');
          if (!Number.isFinite(reset) || isQuotaWindowExpired(window, now)) return [];
          const windowTrend =
            account.status === 'ok' ? getQuotaTrend(window, history, account.fetchedAt, now) : undefined;
          return windowTrend || (window.windowSeconds ?? 0) > 0 ? [{ window, reset, windowTrend }] : [];
        })
      : [];
  const primaryReset = Date.parse(primaryWindow?.resetsAt ?? '');
  const statusLabel = guideOnly
    ? t('common.quota.agyViewInAgy')
    : account.status === 'ok'
      ? t('common.quota.remaining')
      : account.status === 'stale'
        ? t('common.quota.stale')
        : t('common.quota.unavailable');
  const extras = account.extras;
  const showCards = extras?.resetCardsAvailable !== undefined;
  const isCreditsUnlimited =
    extras?.creditsUnlimited === true ||
    (typeof extras?.creditsBalance === 'string' && extras.creditsBalance.trim().toLowerCase() === 'unlimited');
  const showCredits = isCreditsUnlimited || extras?.creditsBalance !== undefined;
  const showExtraUsage = extras?.extraUsage?.enabled === true;
  const savedAccounts = account.savedAccounts ?? [];

  return (
    <section aria-label={account.serviceName} className='mb-18px'>
      <div className='flex items-center gap-8px px-4px mb-8px'>
        <h2 className='flex-1 m-0 text-13px font-600 tracking-1px text-t-secondary'>{account.serviceName}</h2>
        {account.plan && (
          <span className='text-12px px-8px py-1px rd-8px bg-[rgba(var(--primary-6),0.1)] text-[rgb(var(--primary-6))] font-500'>
            {account.plan}
          </span>
        )}
        <span
          className={
            guideOnly
              ? 'text-12px px-8px py-1px rd-8px bg-[rgba(var(--primary-6),0.1)] text-[rgb(var(--primary-6))] font-500'
              : 'text-12px px-8px py-1px rd-8px bg-fill-2 text-t-secondary'
          }
        >
          {statusLabel}
        </span>
      </div>
      <div className='rd-16px bg-1 b-1 b-solid b-[var(--color-border-2)] px-20px py-16px'>
        <div className='flex flex-wrap items-start gap-12px'>
          <div className='flex-1 min-w-120px overflow-hidden'>
            <div className='text-16px text-t-primary truncate' title={account.email}>
              {account.email ?? '—'}
            </div>
            <div className='text-13px text-t-secondary mt-8px flex flex-col gap-3px'>
              {(account.status !== 'unavailable' || hasExpiredWindow) && Number.isFinite(account.fetchedAt) && (
                <ReadTime
                  value={account.fetchedAt}
                  label={t('common.quota.readAt', { time: dateFormat.format(account.fetchedAt) })}
                />
              )}
              {!guideOnly && (
                <>
                  {hasExpiredWindow && (
                    <div className='text-[rgb(var(--warning-6))] font-500'>
                      {t('common.quota.expiredPendingRefresh')}
                    </div>
                  )}
                  {!isAgy &&
                    account.status !== 'unavailable' &&
                    !primaryWindowExpired &&
                    Number.isFinite(primaryReset) && (
                      <ReadTime
                        value={primaryReset}
                        label={t('common.quota.resetsAt', { time: dateFormat.format(primaryReset) })}
                      />
                    )}
                  {account.status !== 'ok' && account.failedAt !== undefined && Number.isFinite(account.failedAt) && (
                    <ReadTime
                      value={account.failedAt}
                      label={t('common.quota.failedAt', { time: dateFormat.format(account.failedAt) })}
                    />
                  )}
                  {account.reason && <div className='break-words'>{quotaDiagnostic(account.reason, t)}</div>}
                  {account.warningCode === 'CLAUDE_SETTINGS_TOKEN_OVERRIDE' && (
                    <div className='text-[rgb(var(--warning-6))] break-words'>
                      {t('common.quota.claudeSettingsOverrideWarning')}
                    </div>
                  )}
                  {trendWindow && trend && (
                    <div>
                      {trend.projected === undefined
                        ? t('common.quota.notEnoughData')
                        : trend.runOutAt === undefined
                          ? t('common.quota.willLast')
                          : t('common.quota.willRunOut', { time: dateFormat.format(trend.runOutAt) })}
                    </div>
                  )}
                </>
              )}
            </div>
          </div>
          {account.windows.length > 0 && account.status !== 'unavailable' && (
            <div className='flex gap-8px flex-wrap justify-end'>
              {account.windows.map((window) => (
                <QuotaRing key={window.key} window={window} dateFormat={dateFormat} language={language} now={now} />
              ))}
            </div>
          )}
        </div>
        {savedAccounts.length > 0 && (
          <div
            aria-label={t('common.quota.savedAccounts')}
            className='mt-12px pt-12px b-t-1 b-t-solid b-[var(--color-border-2)]'
          >
            <div className='text-12px text-t-tertiary mb-8px'>{t('common.quota.savedAccounts')}</div>
            <div className='flex flex-wrap gap-8px'>
              {savedAccounts.map((saved) => {
                const displayLabel = saved.label ? `${saved.label} · ${saved.displayAccount}` : saved.displayAccount;
                const previewWindow = !saved.isActive ? saved.windows?.[0] : undefined;
                const previewLeft =
                  previewWindow &&
                  !isQuotaWindowExpired(previewWindow, now) &&
                  isUsagePercent(previewWindow.usedPercent)
                    ? Math.round(100 - previewWindow.usedPercent)
                    : undefined;
                const isBusy = Boolean(busyAccountKey);

                if (saved.isActive) {
                  return (
                    <div
                      key={saved.accountKey}
                      className='b-1 b-solid b-[rgba(var(--primary-6),0.35)] bg-[rgba(var(--primary-6),0.08)] rd-999px px-10px py-4px flex items-center gap-6px text-12px'
                    >
                      <span className='size-6px rd-999px bg-[rgb(var(--success-6))] shrink-0' aria-hidden='true' />
                      <span className='font-500 text-t-primary truncate max-w-220px'>{displayLabel}</span>
                      <span className='text-11px px-6px py-0.5px rd-999px bg-[rgba(var(--success-6),0.14)] text-[rgb(var(--success-6))] font-500'>
                        {t('common.quota.currentAccount')}
                      </span>
                    </div>
                  );
                }

                const savedReadAt = isAgy ? saved.lastFetchedAt : undefined;
                return (
                  <div
                    key={saved.accountKey}
                    className='b-1 b-solid b-[var(--color-border-2)] bg-fill-1 rd-999px ps-10px pe-6px py-3px flex items-center gap-6px text-12px'
                  >
                    <Button
                      htmlType='button'
                      type='text'
                      size='mini'
                      disabled={isBusy}
                      aria-label={t('common.quota.switchToAccount', { account: saved.displayAccount })}
                      onClick={() => onSwitchAccount?.(account.provider, saved)}
                      className='!h-auto !px-0 !py-0 !bg-transparent flex items-center gap-6px text-12px text-t-primary hover:!text-[rgb(var(--primary-6))]'
                    >
                      <span className='size-6px rd-999px bg-fill-4 shrink-0' aria-hidden='true' />
                      <span className='truncate max-w-200px'>{displayLabel}</span>
                      {saved.plan && (
                        <span className='text-11px px-5px py-0.5px rd-6px bg-fill-2 text-t-secondary'>
                          {saved.plan}
                        </span>
                      )}
                      {previewLeft !== undefined && (
                        <span className='text-11px font-500 text-t-secondary'>{`${previewLeft}%`}</span>
                      )}
                      {savedReadAt !== undefined && Number.isFinite(savedReadAt) && (
                        <span className='text-11px text-t-secondary whitespace-normal'>
                          <ReadTime
                            value={savedReadAt}
                            label={t('common.quota.readAt', { time: dateFormat.format(savedReadAt) })}
                          />
                        </span>
                      )}
                      <span className='text-11px text-[rgb(var(--primary-6))] font-500'>
                        {t('common.quota.switchAction')}
                      </span>
                    </Button>
                    <Button
                      htmlType='button'
                      type='text'
                      size='mini'
                      shape='circle'
                      disabled={isBusy}
                      aria-label={t('common.quota.removeAccountAria', { account: saved.displayAccount })}
                      icon={<CloseSmall theme='outline' size='12' />}
                      onClick={() => onRemoveAccount?.(account.provider, saved)}
                      className='!size-18px !min-w-18px !p-0 flex items-center justify-center text-t-tertiary hover:!bg-fill-3 hover:!text-[rgb(var(--danger-6))]'
                    />
                  </div>
                );
              })}
            </div>
          </div>
        )}
        {trendWindow && trend && (
          <QuotaTrendChart
            trend={trend}
            label={t('common.quota.trend', { window: formatWindow(trendWindow, language) })}
          />
        )}
        {agyPaceWindows.length > 0 && (
          <div className='mt-12px flex flex-wrap gap-12px'>
            {agyPaceWindows.map(({ window, reset, windowTrend }) => (
              <div key={window.key} className='grow shrink basis-180px min-w-0 text-12px text-t-secondary'>
                <div className='font-500 text-t-primary'>{window.label}</div>
                <ReadTime value={reset} label={t('common.quota.resetsAt', { time: dateFormat.format(reset) })} />
                <QuotaTrendChart
                  trend={windowTrend}
                  label={t('common.quota.trend', { window: formatWindow(window, language) })}
                />
              </div>
            ))}
          </div>
        )}
        {(showCards || showCredits || showExtraUsage) && (
          <div className='mt-12px pt-12px b-t-1 b-t-solid b-[var(--color-border-2)] text-13px text-t-secondary flex flex-col gap-4px'>
            {showCards && (
              <div>
                {t('common.quota.resetCards', { count: extras?.resetCardsAvailable })}
                {extras?.resetCardsApplicable === 0 && <span> · {t('common.quota.resetCardsNotApplicable')}</span>}
              </div>
            )}
            {showCredits && (
              <div>
                {isCreditsUnlimited
                  ? t('common.quota.creditsUnlimited')
                  : t('common.quota.credits', { balance: extras?.creditsBalance })}
              </div>
            )}
            {showExtraUsage && extras?.extraUsage && <div>{formatExtraUsage(extras.extraUsage, language, t)}</div>}
          </div>
        )}
        {account.source && (
          <div className='text-11px text-t-tertiary mt-8px'>
            {t('common.quota.source', { source: quotaDiagnostic(account.source, t) })}
          </div>
        )}
        {showOfficialGuide && (
          <div
            data-testid='agy-official-usage-guide'
            className='mt-10px flex flex-wrap items-baseline gap-x-8px text-12px text-t-secondary'
          >
            <span>{t('common.quota.agyOfficialUsageGuide')}</span>
            <a
              href={AGY_OFFICIAL_USAGE_DOCS_URL}
              target='_blank'
              rel='noopener noreferrer'
              onClick={(event) => {
                event.preventDefault();
                void openExternalUrl(AGY_OFFICIAL_USAGE_DOCS_URL).catch(() => {});
              }}
              className='text-[rgb(var(--primary-6))] hover:underline font-500'
            >
              {t('common.quota.agyOfficialDocsLink')}
            </a>
          </div>
        )}
      </div>
    </section>
  );
}
