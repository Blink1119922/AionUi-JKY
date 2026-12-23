/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { useMemo, useState } from 'react';
import { Button, Popover } from '@arco-design/web-react';
import classNames from 'classnames';
import { useTranslation } from 'react-i18next';
import type { BackgroundTaskHealthLevel } from '@/common/types/backgroundTasks';
import { useOptionalBackgroundTasksState } from '@renderer/context/BackgroundTasksStateContext';
import { useLayoutContext } from '@renderer/hooks/context/LayoutContext';
import { toSafeDisplayText } from '@renderer/pages/backgroundTasks/backgroundTaskUtils';
import type { SiderTooltipProps } from '@renderer/utils/ui/siderTooltip';

const BackgroundTasksIcon: React.FC<{ size?: number }> = ({ size = 16 }) => (
  <svg
    width={size}
    height={size}
    viewBox='0 0 24 24'
    fill='none'
    stroke='currentColor'
    strokeWidth='2'
    strokeLinecap='round'
    strokeLinejoin='round'
    aria-hidden='true'
    focusable='false'
    className='block shrink-0'
  >
    <rect x='3' y='4' width='18' height='14' rx='2.5' />
    <polyline points='6.5 11.5 9.5 11.5 11 8.5 13 14.5 14.5 11.5 17.5 11.5' />
    <line x1='8' y1='21' x2='16' y2='21' />
  </svg>
);

export interface SiderBackgroundTasksEntryProps {
  isMobile: boolean;
  isActive: boolean;
  collapsed: boolean;
  floating?: boolean;
  tooltipResetKey?: string;
  siderTooltipProps?: SiderTooltipProps;
  onClick: () => void;
}

function getLevelTagClass(level: BackgroundTaskHealthLevel): string {
  switch (level) {
    case 'RED':
      return 'bg-[rgba(var(--danger-6),0.14)] text-danger-6';
    case 'YELLOW':
      return 'bg-[rgba(var(--warning-6),0.16)] text-warning-6';
    case 'GREEN':
      return 'bg-[rgba(var(--success-6),0.14)] text-success-6';
    default:
      return 'bg-fill-2 text-t-secondary';
  }
}

function getLevelLabelKey(level: BackgroundTaskHealthLevel): string {
  switch (level) {
    case 'RED':
      return 'backgroundTasks.levels.red';
    case 'YELLOW':
      return 'backgroundTasks.levels.yellow';
    case 'GREEN':
      return 'backgroundTasks.levels.green';
    default:
      return 'backgroundTasks.levels.inactive';
  }
}

const SiderBackgroundTasksEntry: React.FC<SiderBackgroundTasksEntryProps> = ({
  isMobile,
  isActive,
  collapsed,
  floating = false,
  tooltipResetKey,
  siderTooltipProps,
  onClick,
}) => {
  const { t, i18n } = useTranslation();
  const layout = useLayoutContext();
  const bgState = useOptionalBackgroundTasksState();
  const [hoverVisible, setHoverVisible] = useState(false);
  const [prevTooltipResetKey, setPrevTooltipResetKey] = useState(tooltipResetKey);

  if (tooltipResetKey !== prevTooltipResetKey) {
    setPrevTooltipResetKey(tooltipResetKey);
    if (hoverVisible) {
      setHoverVisible(false);
    }
  }

  const language = i18n.resolvedLanguage ?? i18n.language;
  const timeFormat = useMemo(
    () => new Intl.DateTimeFormat(language || undefined, { hour: '2-digit', minute: '2-digit' }),
    [language]
  );

  // Desktop collapsed sider has collapsedWidth=0 + overflow-x:hidden; Layout mounts the floating dock entry instead.
  const delegatedCollapsedToLayout = !floating && Boolean(layout) && collapsed && !isMobile;
  if (delegatedCollapsedToLayout) {
    return null;
  }

  const label = t('backgroundTasks.title');
  const summary = bgState?.summary;
  const status = bgState?.status;
  const loading = bgState?.loading ?? false;
  const failed = bgState?.failed ?? false;

  const redCount = summary?.counts.red ?? 0;
  const yellowCount = summary?.counts.yellow ?? 0;
  const greenCount = summary?.counts.green ?? 0;
  const inactiveCount = summary?.counts.inactive ?? 0;

  const alertLevel: 'RED' | 'YELLOW' | null =
    redCount > 0 || summary?.overallLevel === 'RED'
      ? 'RED'
      : yellowCount > 0 || summary?.overallLevel === 'YELLOW'
        ? 'YELLOW'
        : null;

  const alertCount =
    alertLevel === 'RED'
      ? redCount > 0
        ? redCount
        : 1
      : alertLevel === 'YELLOW'
        ? yellowCount > 0
          ? yellowCount
          : 1
        : 0;

  const abnormalTasks = (status?.tasks ?? [])
    .filter((task) => task.level === 'RED' || task.level === 'YELLOW')
    .slice(0, 3);

  const updatedTimeLabel = (() => {
    if (typeof summary?.generatedAt !== 'string' || !summary.generatedAt.trim()) return undefined;
    const parsed = Date.parse(summary.generatedAt.trim());
    if (!Number.isFinite(parsed)) return undefined;
    return t('backgroundTasks.lastUpdated', { time: timeFormat.format(parsed) });
  })();

  const popoverContent = (
    <div
      data-testid='sider-background-tasks-popover-content'
      className='min-w-210px max-w-280px py-2px flex flex-col gap-6px'
    >
      <div className='flex items-center justify-between gap-10px'>
        <span className='text-12px font-600'>{label}</span>
        {summary && (
          <span
            data-testid='sider-background-tasks-popover-level'
            className={classNames(
              'px-6px py-1px rounded-999px text-11px font-500',
              getLevelTagClass(summary.overallLevel)
            )}
          >
            {t(getLevelLabelKey(summary.overallLevel))}
          </span>
        )}
      </div>

      {summary ? (
        <>
          <div className='flex flex-wrap items-center gap-8px text-11px leading-16px'>
            {redCount > 0 && (
              <span className='text-danger-6 font-500'>{t('backgroundTasks.sider.countRed', { count: redCount })}</span>
            )}
            {yellowCount > 0 && (
              <span className='text-warning-6 font-500'>
                {t('backgroundTasks.sider.countYellow', { count: yellowCount })}
              </span>
            )}
            <span className='text-success-6'>{t('backgroundTasks.sider.countGreen', { count: greenCount })}</span>
            {inactiveCount > 0 && (
              <span className='opacity-75'>{t('backgroundTasks.sider.countInactive', { count: inactiveCount })}</span>
            )}
          </div>
          {abnormalTasks.length > 0 ? (
            <div className='flex flex-col gap-4px pt-2px border-t border-solid border-[var(--color-border-2)] border-x-0 border-b-0'>
              {abnormalTasks.map((task, idx) => (
                <div
                  key={`${toSafeDisplayText(task.id, 'task')}-${idx}`}
                  className='flex flex-col gap-1px text-11px leading-15px'
                >
                  <span className='font-500 truncate'>{toSafeDisplayText(task.name, '—')}</span>
                  <span className='opacity-80 truncate'>{toSafeDisplayText(task.summary, '—')}</span>
                </div>
              ))}
            </div>
          ) : alertLevel === null ? (
            <div className='text-11px opacity-80 leading-16px'>
              {summary.overallLevel === 'INACTIVE'
                ? t('backgroundTasks.sider.allInactive')
                : t('backgroundTasks.sider.allHealthy')}
            </div>
          ) : null}
          {updatedTimeLabel && <div className='text-11px opacity-70'>{updatedTimeLabel}</div>}
        </>
      ) : loading ? (
        <div className='text-11px opacity-80'>{t('backgroundTasks.loading')}</div>
      ) : failed ? (
        <div className='text-11px text-warning-6'>{t('backgroundTasks.sider.loadFailed')}</div>
      ) : (
        <div className='text-11px opacity-80'>{t('backgroundTasks.sider.clickToView')}</div>
      )}
    </div>
  );

  const isNoHoverDevice =
    typeof window !== 'undefined' &&
    typeof window.matchMedia === 'function' &&
    (window.matchMedia('(hover: none)').matches || window.matchMedia('(pointer: coarse)').matches);
  const popupVisible = siderTooltipProps?.popupVisible;
  const isTooltipDisabled =
    popupVisible === false || Boolean(siderTooltipProps?.disabled) || (floating && isNoHoverDevice);
  const resolvedPopupVisible = isTooltipDisabled ? false : hoverVisible;
  const resolvedGetPopupContainer = floating ? () => document.body : siderTooltipProps?.getPopupContainer;

  const handleCollapsedClick = () => {
    setHoverVisible(false);
    onClick();
  };

  if (collapsed || floating) {
    return (
      <Popover
        className='sider-background-tasks-popover'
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
        content={popoverContent}
        position='right'
      >
        <Button
          type={floating ? 'secondary' : 'text'}
          size='small'
          aria-label={label}
          aria-current={isActive ? 'page' : undefined}
          data-testid={floating ? 'sider-background-tasks-floating-entry' : 'sider-background-tasks-entry'}
          data-overall-level={summary?.overallLevel ?? 'UNKNOWN'}
          onClick={handleCollapsedClick}
          className={classNames(
            'relative',
            floating
              ? 'layout-collapsed-bg-tasks-trigger !w-34px !h-34px !p-0 !inline-flex !items-center !justify-center !rounded-8px shadow-sm border border-solid border-[var(--color-border-2)] !bg-2 !text-t-secondary hover:!bg-fill-3 hover:!text-t-primary active:!bg-fill-4'
              : '!w-full !h-34px !p-0 !border-0 !bg-transparent !flex !items-center !justify-center !rd-8px !text-t-primary',
            !floating && (isActive ? '!bg-fill-3' : 'hover:!bg-fill-3 active:!bg-fill-4'),
            floating && isActive && '!bg-fill-3 !text-t-primary !border-primary-6',
            floating && !isActive && alertLevel === 'RED' && '!border-[rgba(var(--danger-6),0.6)] !text-danger-6',
            floating && !isActive && alertLevel === 'YELLOW' && '!border-[rgba(var(--warning-6),0.65)] !text-warning-6'
          )}
        >
          <span className='size-20px flex items-center justify-center shrink-0' aria-hidden='true'>
            <BackgroundTasksIcon size={16} />
          </span>
          {alertLevel && (
            <span
              data-testid='sider-background-tasks-badge'
              data-level={alertLevel}
              aria-label={
                alertLevel === 'RED'
                  ? t('backgroundTasks.sider.countRed', { count: alertCount })
                  : t('backgroundTasks.sider.countYellow', { count: alertCount })
              }
              className={classNames(
                'pointer-events-none absolute -top-4px -right-4px min-w-16px h-16px px-4px rounded-999px text-10px font-600 leading-16px text-center text-white shadow-sm',
                alertLevel === 'RED' ? 'bg-danger-6' : 'bg-warning-6'
              )}
            >
              {alertCount > 99 ? '99+' : alertCount}
            </span>
          )}
        </Button>
      </Popover>
    );
  }

  return (
    <button
      type='button'
      aria-label={label}
      aria-current={isActive ? 'page' : undefined}
      data-testid='sider-background-tasks-entry'
      data-overall-level={summary?.overallLevel ?? 'UNKNOWN'}
      onClick={onClick}
      className={classNames(
        'box-border group h-34px w-full border-0 bg-transparent text-left flex items-center justify-start gap-8px ps-10px pe-8px rd-0.5rem cursor-pointer shrink-0 transition-all text-t-primary',
        isMobile && 'sider-action-btn-mobile',
        isActive ? 'bg-fill-3' : 'hover:bg-fill-3 active:bg-fill-4'
      )}
    >
      <span className='size-22px flex items-center justify-center shrink-0 text-t-primary' aria-hidden='true'>
        <BackgroundTasksIcon size={16} />
      </span>
      <span className='collapsed-hidden text-t-primary text-14px font-[500] leading-24px truncate'>{label}</span>
      {alertLevel && (
        <span
          data-testid='sider-background-tasks-badge'
          data-level={alertLevel}
          aria-label={
            alertLevel === 'RED'
              ? t('backgroundTasks.sider.countRed', { count: alertCount })
              : t('backgroundTasks.sider.countYellow', { count: alertCount })
          }
          className={classNames(
            'ms-auto shrink-0 min-w-18px h-18px px-5px rounded-999px text-11px font-600 leading-18px text-center text-white',
            alertLevel === 'RED' ? 'bg-danger-6' : 'bg-warning-6'
          )}
        >
          {alertCount > 99 ? '99+' : alertCount}
        </span>
      )}
    </button>
  );
};

export default SiderBackgroundTasksEntry;
