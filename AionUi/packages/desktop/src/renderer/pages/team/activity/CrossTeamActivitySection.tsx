/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Alert, Button, Message, Tag } from '@arco-design/web-react';
import { Down, Up } from '@icon-park/react';
import { useTranslation } from 'react-i18next';
import { isCrossTeamPendingStatus } from '@/common/utils/crossTeamInboxCore';
import { useTeamCrossTeamInbox } from '../hooks/useCrossTeamInboxStore';
import CrossTeamNoticeCard from './CrossTeamNoticeCard';

type Props = {
  teamId: string;
  /** Keep expanded by default even when all notices are already read/woken (e.g. in Board view). */
  defaultExpanded?: boolean;
};

/**
 * Team-scoped cross-team notice activity panel (033).
 *
 * Rendered directly at the top of `/team/<id>` above the warmup overlay across
 * all view modes (default-expanded in board mode) so clicking a cross-team
 * notification makes the activity card immediately visible and interactive
 * without requiring any extra view switch or being covered during warmup.
 *
 * Displays independent unread, pending, and failed counters, keeps previously
 * loaded cards visible with a stale banner when `/api/cross-team-inbox` fails,
 * and exposes an explicit per-notice "Mark as read" action.
 */
const CrossTeamActivitySection: React.FC<Props> = ({ teamId, defaultExpanded = false }) => {
  const { t } = useTranslation();
  const { counts, items, stale, errorCode, markingNoticeIds, teamNames, refresh, markRead } =
    useTeamCrossTeamInbox(teamId);

  const hasUrgentContent = counts.unread > 0 || counts.pending > 0 || counts.failed > 0 || stale;
  const hasAnyContent = items.length > 0 || hasUrgentContent;

  const urgentSignature = useMemo(
    () =>
      items
        .filter((item) => item.read_at === null || isCrossTeamPendingStatus(item.status) || item.status === 'failed')
        .map((item) => `${item.notice_id}:${item.status}:${item.read_at === null ? 'u' : 'r'}`)
        .join('|'),
    [items]
  );

  const [expanded, setExpanded] = useState<boolean>(() => Boolean(defaultExpanded || hasUrgentContent));
  const prevTeamIdRef = useRef<string>(teamId);
  const prevDefaultExpandedRef = useRef<boolean>(defaultExpanded);
  const prevUrgentSigRef = useRef<string>(urgentSignature);
  const prevStaleRef = useRef<boolean>(stale);

  useEffect(() => {
    if (prevTeamIdRef.current !== teamId) {
      prevTeamIdRef.current = teamId;
      prevDefaultExpandedRef.current = defaultExpanded;
      prevUrgentSigRef.current = urgentSignature;
      prevStaleRef.current = stale;
      setExpanded(Boolean(defaultExpanded || hasUrgentContent));
      return;
    }

    const enteredDefaultExpanded = !prevDefaultExpandedRef.current && defaultExpanded;
    const urgentChanged = urgentSignature !== prevUrgentSigRef.current;
    const becameStale = !prevStaleRef.current && stale;
    prevDefaultExpandedRef.current = defaultExpanded;
    prevUrgentSigRef.current = urgentSignature;
    prevStaleRef.current = stale;

    if (enteredDefaultExpanded || (urgentChanged && hasUrgentContent) || becameStale) {
      setExpanded(true);
    }
  }, [defaultExpanded, hasUrgentContent, stale, teamId, urgentSignature]);

  const handleMarkRead = useCallback(
    async (noticeId: string) => {
      try {
        await markRead(noticeId);
      } catch (error) {
        console.error('[CrossTeamActivitySection] Failed to mark notice read:', error);
        Message.error(
          t('team.crossTeam.markReadFailed', {
            defaultValue: 'Failed to mark cross-team notice as read. Please try again.',
          })
        );
      }
    },
    [markRead, t]
  );

  if (!hasAnyContent) {
    return null;
  }

  const staleMessage = errorCode
    ? t('team.crossTeam.staleBannerWithCode', {
        code: errorCode,
        defaultValue: `Failed to refresh cross-team notices (${errorCode}). Showing cached data (stale).`,
      })
    : t('team.crossTeam.staleBanner', {
        defaultValue: 'Failed to refresh cross-team notices. Showing cached data (stale).',
      });

  return (
    <section
      data-testid='cross-team-activity-section'
      data-team-id={teamId}
      data-stale={stale ? 'true' : 'false'}
      data-expanded={expanded ? 'true' : 'false'}
      className='shrink-0 border-b border-solid border-[color:var(--border-base)] bg-2 px-12px py-8px flex flex-col gap-8px'
    >
      <div className='flex flex-wrap items-center gap-6px'>
        <span className='text-12px font-semibold text-[color:var(--color-text-1)]'>
          {t('team.crossTeam.sectionTitle', { defaultValue: 'Cross-team notices' })}
        </span>
        {counts.unread > 0 && (
          <Tag size='small' color='arcoblue' data-testid='cross-team-section-unread-count'>
            {t('team.crossTeam.countUnread', { count: counts.unread, defaultValue: `${counts.unread} unread` })}
          </Tag>
        )}
        {counts.pending > 0 && (
          <Tag size='small' color='orange' data-testid='cross-team-section-pending-count'>
            {t('team.crossTeam.countPending', { count: counts.pending, defaultValue: `${counts.pending} pending` })}
          </Tag>
        )}
        {counts.failed > 0 && (
          <Tag size='small' color='red' data-testid='cross-team-section-failed-count'>
            {t('team.crossTeam.countFailed', { count: counts.failed, defaultValue: `${counts.failed} failed` })}
          </Tag>
        )}
        {stale && (
          <Tag size='small' color='orangered' data-testid='cross-team-section-stale-tag'>
            {t('team.crossTeam.staleTag', { defaultValue: 'Stale' })}
          </Tag>
        )}
        <div className='ms-auto flex items-center gap-6px'>
          {stale && (
            <Button size='mini' type='secondary' data-testid='cross-team-retry-btn' onClick={() => void refresh()}>
              {t('team.crossTeam.retry', { defaultValue: 'Retry' })}
            </Button>
          )}
          <Button
            size='mini'
            type='text'
            data-testid='cross-team-section-toggle'
            aria-expanded={expanded}
            onClick={() => setExpanded((prev) => !prev)}
          >
            <span className='inline-flex items-center gap-4px'>
              {expanded ? (
                <Up theme='outline' size='12' fill='currentColor' />
              ) : (
                <Down theme='outline' size='12' fill='currentColor' />
              )}
              {expanded
                ? t('team.crossTeam.collapse', { defaultValue: 'Collapse' })
                : t('team.crossTeam.expand', { defaultValue: 'Expand' })}
            </span>
          </Button>
        </div>
      </div>

      {expanded && (
        <div className='flex flex-col gap-8px'>
          {stale && (
            <div data-testid='cross-team-stale-banner'>
              <Alert
                type='warning'
                showIcon
                content={<span className='text-12px text-t-primary'>{staleMessage}</span>}
              />
            </div>
          )}
          {items.length > 0 && (
            <div data-testid='cross-team-notice-list' className='flex flex-col gap-8px max-h-260px overflow-y-auto'>
              {items.map((notice) => (
                <CrossTeamNoticeCard
                  key={notice.notice_id}
                  notice={notice}
                  sourceTeamName={teamNames.get(notice.source_team_id)}
                  markingRead={markingNoticeIds.has(notice.notice_id)}
                  onMarkRead={(id) => void handleMarkRead(id)}
                />
              ))}
            </div>
          )}
        </div>
      )}
    </section>
  );
};

export default CrossTeamActivitySection;
