/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

/**
 * Delivery status of a controlled cross-team notice (033).
 * Matches AionCore `aionui_team::service::cross_team::Status`.
 */
export type CrossTeamNoticeStatus = 'queued_busy' | 'queued_dormant' | 'queued_resetting' | 'woken' | 'failed';

export type CrossTeamNoticeReason = 'exception' | 'handoff' | 'urgent';

/** Per-target-team aggregate counters computed over the full backend inbox set. */
export type CrossTeamTeamCounts = {
  unread: number;
  pending: number;
  failed: number;
};

/**
 * One persisted cross-team notice item returned by `GET /api/cross-team-inbox`
 * and `PUT /api/cross-team-inbox/{notice_id}/read`.
 */
export type CrossTeamNoticeItem = {
  notice_id: string;
  source_team_id: string;
  source_slot_id: string;
  target_team_id: string;
  target_slot_id: string;
  reason: CrossTeamNoticeReason | (string & {});
  summary: string;
  resource: string | null;
  coord_msg_id: string | null;
  status: CrossTeamNoticeStatus;
  persisted: boolean;
  revision: number;
  accepted_at: number;
  updated_at: number;
  started_at: number | null;
  read_at: number | null;
  error_code: string | null;
  execution_error: string | null;
};

/**
 * Bare JSON snapshot returned by `GET /api/cross-team-inbox` and
 * `PUT /api/cross-team-inbox/{notice_id}/read` (capped at 200 items, no pagination).
 */
export type CrossTeamInboxSnapshot = {
  revision: number;
  counts: Record<string, CrossTeamTeamCounts>;
  items: CrossTeamNoticeItem[];
};

/**
 * Public UI/IPC view of the cross-team inbox state for the active user.
 * When a fetch fails (e.g. HTTP 503 STORE_UNAVAILABLE / STORE_CORRUPT),
 * `snapshot` retains the last successful data while `stale` becomes `true`.
 */
export type CrossTeamInboxState = {
  userKey: string;
  /** Monotonic sequence counter per poller lifecycle so late snapshots never overwrite newer state. */
  stateSeq: number;
  snapshot: CrossTeamInboxSnapshot | null;
  stale: boolean;
  errorCode: string | null;
  lastSuccessAt: number | null;
  lastErrorAt: number | null;
  hasLoadedOnce: boolean;
};

export type CrossTeamNotificationTrigger = 'pending' | 'failed';

export type CrossTeamNotificationEvent = {
  noticeId: string;
  targetTeamId: string;
  trigger: CrossTeamNotificationTrigger;
  dedupeKey: string;
  status: CrossTeamNoticeStatus;
  errorCode: string | null;
};

/**
 * Lightweight user-scoped realtime event pushed by AionCore (`team.crossTeamInboxChanged`)
 * after a persisted write increments the cross-team inbox revision.
 */
export type CrossTeamInboxChangedEvent = {
  revision: number;
  user_id?: string;
};

export type CrossTeamRefreshOptions = {
  /**
   * Minimum snapshot revision the caller wants reflected. When an older GET is
   * already in flight, the poller performs one trailing follow-up refresh if the
   * in-flight response lags behind `minRevision`.
   */
  minRevision?: number;
};
