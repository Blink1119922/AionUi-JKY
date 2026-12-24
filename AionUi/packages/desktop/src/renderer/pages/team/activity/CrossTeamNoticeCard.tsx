/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { useRef, useState } from 'react';
import { Button, Tag, Tooltip } from '@arco-design/web-react';
import { Down, Up } from '@icon-park/react';
import { useTranslation } from 'react-i18next';
import type {
  CrossTeamNoticeItem,
  CrossTeamNoticeReason,
  CrossTeamNoticeStatus,
} from '@/common/types/team/crossTeamInbox';
import { formatActivityTime } from './activityTime';
import { clampStyle, useIsClamped } from './useIsClamped';

type Props = {
  notice: CrossTeamNoticeItem;
  sourceTeamName?: string;
  markingRead: boolean;
  onMarkRead: (noticeId: string) => void;
};

const STATUS_TAG_COLORS: Record<CrossTeamNoticeStatus, string> = {
  queued_busy: 'gold',
  queued_dormant: 'orange',
  queued_resetting: 'orange',
  woken: 'green',
  failed: 'red',
};

const REASON_TAG_COLORS: Record<CrossTeamNoticeReason, string> = {
  urgent: 'orangered',
  exception: 'purple',
  handoff: 'cyan',
};

const isKnownReason = (reason: string): reason is CrossTeamNoticeReason =>
  reason === 'urgent' || reason === 'exception' || reason === 'handoff';

const KNOWN_ERROR_CODES = new Set([
  'TARGET_GONE',
  'REVOKED',
  'LEAD_CHANGED',
  'REVIEW_BLOCKED',
  'ATTACH_FAILED',
  'DISPATCH_UNKNOWN',
  'STORE_UNAVAILABLE',
  'STORE_CORRUPT',
  'NETWORK_ERROR',
]);

/**
 * Renders one controlled cross-team notice card (033).
 *
 * Summary text is rendered strictly as plain text (untrusted quote) and never
 * parsed as Markdown, HTML, or commands. Mark-read is an explicit user button
 * and never triggers automatically on view.
 */
const CrossTeamNoticeCard: React.FC<Props> = ({ notice, sourceTeamName, markingRead, onMarkRead }) => {
  const { t } = useTranslation();
  const [expanded, setExpanded] = useState(false);
  const bodyRef = useRef<HTMLDivElement>(null);

  const isRead = notice.read_at !== null;
  const isClamped = useIsClamped(bodyRef, [notice.summary, expanded]);

  const acceptedTime = formatActivityTime(notice.accepted_at);
  const startedTime = notice.started_at !== null ? formatActivityTime(notice.started_at) : null;
  const readTime = notice.read_at !== null ? formatActivityTime(notice.read_at) : null;

  const knownReason = isKnownReason(notice.reason) ? notice.reason : null;
  const reasonLabel =
    knownReason === 'urgent'
      ? t('team.crossTeam.reason.urgent', { defaultValue: 'Urgent' })
      : knownReason === 'exception'
        ? t('team.crossTeam.reason.exception', { defaultValue: 'Exception' })
        : knownReason === 'handoff'
          ? t('team.crossTeam.reason.handoff', { defaultValue: 'Handoff' })
          : notice.reason;
  const reasonTagColor = knownReason ? REASON_TAG_COLORS[knownReason] : 'purple';

  const statusLabel = t(`team.crossTeam.status.${notice.status}` as const, {
    defaultValue: notice.status,
  });

  const errorCodeLabel = notice.error_code
    ? KNOWN_ERROR_CODES.has(notice.error_code)
      ? t(`team.crossTeam.errorCode.${notice.error_code}` as never, {
          defaultValue: notice.error_code,
        })
      : t('team.crossTeam.errorCode.UNKNOWN', {
          code: notice.error_code,
          defaultValue: `Error: ${notice.error_code}`,
        })
    : null;

  const sourceDisplay = sourceTeamName?.trim() || notice.source_team_id || '—';

  return (
    <div
      className='rounded-8px border border-solid border-[color:var(--border-base)] bg-1 p-10px flex flex-col gap-6px'
      data-testid='cross-team-notice-card'
      data-notice-id={notice.notice_id}
      data-status={notice.status}
      data-read={isRead ? 'true' : 'false'}
    >
      <div className='flex flex-wrap items-center gap-6px text-12px'>
        <Tag size='small' color='arcoblue' data-testid='cross-team-origin-tag'>
          {t('team.crossTeam.badgeTag', { defaultValue: '[cross-team]' })}
        </Tag>
        <Tag size='small' color={reasonTagColor} data-testid='cross-team-reason-tag' data-reason={notice.reason}>
          {reasonLabel}
        </Tag>
        <Tag
          size='small'
          color={STATUS_TAG_COLORS[notice.status]}
          data-testid='cross-team-status-tag'
          data-status={notice.status}
        >
          {statusLabel}
        </Tag>
        {notice.persisted && (
          <Tag size='small' color='gray' data-testid='cross-team-persisted-tag'>
            {t('team.crossTeam.persisted', { defaultValue: 'Persisted' })}
          </Tag>
        )}
        <span className='ms-auto flex items-center gap-6px shrink-0'>
          <Tag size='small' color={isRead ? 'green' : 'orange'} data-testid='cross-team-read-tag'>
            {isRead
              ? t('team.crossTeam.read', { defaultValue: 'Read' })
              : t('team.crossTeam.unread', { defaultValue: 'Unread' })}
          </Tag>
          {!isRead && (
            <Button
              size='mini'
              type='outline'
              loading={markingRead}
              disabled={markingRead}
              data-testid={`cross-team-mark-read-${notice.notice_id}`}
              onClick={() => onMarkRead(notice.notice_id)}
            >
              {t('team.crossTeam.markRead', { defaultValue: 'Mark as read' })}
            </Button>
          )}
        </span>
      </div>

      <div className='flex flex-wrap items-center gap-8px text-11px text-[color:var(--color-text-3)]'>
        <span data-testid='cross-team-source-team'>
          {t('team.crossTeam.fromTeam', { source: sourceDisplay, defaultValue: `From ${sourceDisplay}` })}
        </span>
        {notice.resource && (
          <span data-testid='cross-team-resource'>
            {t('team.crossTeam.resource', { resource: notice.resource, defaultValue: `Resource: ${notice.resource}` })}
          </span>
        )}
        {notice.coord_msg_id && (
          <span data-testid='cross-team-coord-ref'>
            {t('team.crossTeam.coordRef', { id: notice.coord_msg_id, defaultValue: `Coord #${notice.coord_msg_id}` })}
          </span>
        )}
      </div>

      <div
        ref={bodyRef}
        data-testid='cross-team-summary'
        className='text-13px text-[color:var(--color-text-1)] whitespace-pre-wrap break-words'
        style={expanded ? undefined : clampStyle(3)}
      >
        {notice.summary}
      </div>

      {notice.error_code && (
        <div
          data-testid='cross-team-error-code'
          data-error-code={notice.error_code}
          className='rounded-6px bg-[rgba(var(--danger-6),0.08)] px-8px py-4px text-12px text-danger-6 break-words'
        >
          {errorCodeLabel} ({notice.error_code})
        </div>
      )}

      {notice.execution_error && (
        <div
          data-testid='cross-team-execution-error'
          className='rounded-6px bg-[rgba(var(--warning-6),0.12)] px-8px py-4px text-12px text-warning-6 break-words'
        >
          {t('team.crossTeam.executionError', {
            detail: notice.execution_error,
            defaultValue: `Execution error after wake: ${notice.execution_error}`,
          })}
        </div>
      )}

      <div className='flex flex-wrap items-center gap-10px text-11px text-[color:var(--color-text-3)]'>
        {(isClamped || expanded) && (
          <Tooltip
            content={
              expanded
                ? t('team.crossTeam.collapse', { defaultValue: 'Collapse' })
                : t('team.crossTeam.expand', { defaultValue: 'Expand' })
            }
          >
            <Button
              size='mini'
              type='text'
              className='!h-auto !px-2px !py-0 !text-11px !text-[color:var(--brand)] inline-flex items-center gap-2px'
              data-testid='cross-team-summary-expand'
              onClick={() => setExpanded((v) => !v)}
            >
              {expanded ? (
                <Up theme='outline' size='11' fill='currentColor' />
              ) : (
                <Down theme='outline' size='11' fill='currentColor' />
              )}
              {expanded
                ? t('team.crossTeam.collapse', { defaultValue: 'Collapse' })
                : t('team.crossTeam.expand', { defaultValue: 'Expand' })}
            </Button>
          </Tooltip>
        )}
        <span title={acceptedTime.full}>
          {t('team.crossTeam.acceptedAt', { time: acceptedTime.label, defaultValue: `Accepted ${acceptedTime.label}` })}
        </span>
        {startedTime && (
          <span data-testid='cross-team-started-at' title={startedTime.full}>
            {t('team.crossTeam.startedAt', { time: startedTime.label, defaultValue: `Woken ${startedTime.label}` })}
          </span>
        )}
        {readTime && (
          <span data-testid='cross-team-read-at' title={readTime.full}>
            {t('team.crossTeam.readAt', { time: readTime.label, defaultValue: `Read ${readTime.label}` })}
          </span>
        )}
      </div>
    </div>
  );
};

export default CrossTeamNoticeCard;
