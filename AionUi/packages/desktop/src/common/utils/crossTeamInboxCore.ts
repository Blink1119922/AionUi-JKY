/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

/**
 * Framework-free core for the 033 cross-team inbox snapshot state machine,
 * monotonic revision guard, user-scoped cache isolation, notification
 * transition detection, and single-exit poller controller.
 *
 * Shared between the Electron main-process background poller (desktop runtime)
 * and the renderer store (WebUI / mobile runtime) so both runtimes obey the
 * exact same contract and never duplicate polling loops.
 */

import { isBackendHttpError } from '@/common/adapter/httpBridge';
import type {
  CrossTeamInboxSnapshot,
  CrossTeamInboxState,
  CrossTeamNoticeItem,
  CrossTeamNoticeStatus,
  CrossTeamNotificationEvent,
  CrossTeamNotificationTrigger,
  CrossTeamRefreshOptions,
  CrossTeamTeamCounts,
} from '@/common/types/team/crossTeamInbox';

/** Foreground and desktop background polling interval (15 seconds, per R10). */
export const CROSS_TEAM_POLL_INTERVAL_MS = 15_000;

const MAX_NOTIFIED_KEYS = 500;

const VALID_STATUSES = new Set<CrossTeamNoticeStatus>([
  'queued_busy',
  'queued_dormant',
  'queued_resetting',
  'woken',
  'failed',
]);

export const EMPTY_CROSS_TEAM_COUNTS: CrossTeamTeamCounts = Object.freeze({
  unread: 0,
  pending: 0,
  failed: 0,
});

export type CrossTeamInternalState = CrossTeamInboxState & {
  /** Last observed status per notice_id for transition detection (e.g. queued -> failed). */
  knownStatusByNoticeId: Record<string, CrossTeamNoticeStatus>;
  /** Bounded FIFO list of emitted notification dedupe keys for the active user. */
  notifiedKeys: string[];
};

export const isCrossTeamPendingStatus = (status: CrossTeamNoticeStatus | string): boolean =>
  status === 'queued_busy' || status === 'queued_dormant' || status === 'queued_resetting';

/**
 * Kind-, user-, and notice-scoped deduplication key.
 * Distinct from `team-completion:*` (035) so the two notification streams never
 * suppress each other, and scoped by `userKey` + `noticeId` + `trigger` so a
 * notice fires at most once when newly pending and at most once if it later
 * transitions to `failed`.
 */
export const buildCrossTeamNotificationDedupeKey = (
  userKey: string,
  noticeId: string,
  trigger: CrossTeamNotificationTrigger
): string => `cross-team:${userKey}:${noticeId}:${trigger}`;

export const createInitialCrossTeamState = (userKey: string, stateSeq = 0): CrossTeamInternalState => ({
  userKey,
  stateSeq,
  snapshot: null,
  stale: false,
  errorCode: null,
  lastSuccessAt: null,
  lastErrorAt: null,
  hasLoadedOnce: false,
  knownStatusByNoticeId: {},
  notifiedKeys: [],
});

export const toPublicCrossTeamState = (state: CrossTeamInternalState): CrossTeamInboxState => ({
  userKey: state.userKey,
  stateSeq: state.stateSeq,
  snapshot: state.snapshot,
  stale: state.stale,
  errorCode: state.errorCode,
  lastSuccessAt: state.lastSuccessAt,
  lastErrorAt: state.lastErrorAt,
  hasLoadedOnce: state.hasLoadedOnce,
});

export const resetCrossTeamStateForUser = (
  prev: CrossTeamInternalState,
  nextUserKey: string
): CrossTeamInternalState => {
  if (prev.userKey === nextUserKey) {
    return prev;
  }
  return createInitialCrossTeamState(nextUserKey);
};

const toNonNegativeInt = (value: unknown): number =>
  typeof value === 'number' && Number.isFinite(value) && value >= 0 ? Math.floor(value) : 0;

const isNonNegativeFiniteNumber = (value: unknown): value is number =>
  typeof value === 'number' && Number.isFinite(value) && value >= 0;

/** Returns true iff `value` is a finite non-negative integer inbox revision. */
export const isValidCrossTeamRevision = (value: unknown): value is number =>
  typeof value === 'number' && Number.isInteger(value) && value >= 0;

const normalizeMinRevision = (options?: CrossTeamRefreshOptions): number | null => {
  const value = options?.minRevision;
  if (!isValidCrossTeamRevision(value)) {
    return null;
  }
  return value === 0 ? 0 : value;
};

const createInvalidSnapshotError = (): Error =>
  Object.assign(new Error('INVALID_CROSS_TEAM_SNAPSHOT'), { code: 'INVALID_CROSS_TEAM_SNAPSHOT' });

const toOptionalString = (value: unknown): string | null => (typeof value === 'string' ? value : null);

const toOptionalNumber = (value: unknown): number | null =>
  typeof value === 'number' && Number.isFinite(value) ? value : null;

/**
 * Defensively validates and normalizes a raw snapshot payload from
 * `GET /api/cross-team-inbox` or `PUT /api/cross-team-inbox/{id}/read`.
 * Throws `INVALID_CROSS_TEAM_SNAPSHOT` if the payload is missing required
 * top-level fields (`revision`, `counts`, `items`) or contains malformed
 * count/item records so callers retain the last valid snapshot and mark stale.
 */
export const normalizeCrossTeamSnapshot = (raw: unknown): CrossTeamInboxSnapshot => {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
    throw createInvalidSnapshotError();
  }
  const obj = raw as Record<string, unknown>;
  if (!isNonNegativeFiniteNumber(obj.revision)) {
    throw createInvalidSnapshotError();
  }
  if (!obj.counts || typeof obj.counts !== 'object' || Array.isArray(obj.counts)) {
    throw createInvalidSnapshotError();
  }
  if (!Array.isArray(obj.items)) {
    throw createInvalidSnapshotError();
  }

  const rawCounts = obj.counts as Record<string, unknown>;
  const counts: Record<string, CrossTeamTeamCounts> = {};
  for (const [teamId, entry] of Object.entries(rawCounts)) {
    if (!teamId || !entry || typeof entry !== 'object' || Array.isArray(entry)) {
      throw createInvalidSnapshotError();
    }
    const c = entry as Record<string, unknown>;
    if (
      !isNonNegativeFiniteNumber(c.unread) ||
      !isNonNegativeFiniteNumber(c.pending) ||
      !isNonNegativeFiniteNumber(c.failed)
    ) {
      throw createInvalidSnapshotError();
    }
    counts[teamId] = {
      unread: Math.floor(c.unread),
      pending: Math.floor(c.pending),
      failed: Math.floor(c.failed),
    };
  }

  const items: CrossTeamNoticeItem[] = [];
  for (const entry of obj.items) {
    if (!entry || typeof entry !== 'object' || Array.isArray(entry)) {
      throw createInvalidSnapshotError();
    }
    const n = entry as Record<string, unknown>;
    const noticeId = typeof n.notice_id === 'string' ? n.notice_id : '';
    const targetTeamId = typeof n.target_team_id === 'string' ? n.target_team_id : '';
    const status = typeof n.status === 'string' ? (n.status as CrossTeamNoticeStatus) : null;
    if (!noticeId || !targetTeamId || !status || !VALID_STATUSES.has(status)) {
      throw createInvalidSnapshotError();
    }
    items.push({
      notice_id: noticeId,
      source_team_id: typeof n.source_team_id === 'string' ? n.source_team_id : '',
      source_slot_id: typeof n.source_slot_id === 'string' ? n.source_slot_id : '',
      target_team_id: targetTeamId,
      target_slot_id: typeof n.target_slot_id === 'string' ? n.target_slot_id : '',
      reason: typeof n.reason === 'string' ? n.reason : 'exception',
      summary: typeof n.summary === 'string' ? n.summary : '',
      resource: toOptionalString(n.resource),
      coord_msg_id: toOptionalString(n.coord_msg_id),
      status,
      persisted: n.persisted !== false,
      revision: typeof n.revision === 'number' && Number.isFinite(n.revision) ? n.revision : obj.revision,
      accepted_at: toNonNegativeInt(n.accepted_at),
      updated_at: toNonNegativeInt(n.updated_at),
      started_at: toOptionalNumber(n.started_at),
      read_at: toOptionalNumber(n.read_at),
      error_code: toOptionalString(n.error_code),
      execution_error: toOptionalString(n.execution_error),
    });
  }

  return {
    revision: Math.floor(obj.revision),
    counts,
    items,
  };
};

/**
 * Extracts a stable error code from backend error envelopes
 * (`{ status: "failed", persisted: false | null, error_code: "..." }`),
 * generic `BackendHttpError`, or transport failures.
 */
export const extractCrossTeamErrorCode = (error: unknown): string => {
  if (isBackendHttpError(error)) {
    if (error.body && typeof error.body === 'object') {
      const body = error.body as { error_code?: unknown; code?: unknown };
      if (typeof body.error_code === 'string' && body.error_code.trim()) {
        return body.error_code.trim();
      }
      if (typeof body.code === 'string' && body.code.trim()) {
        return body.code.trim();
      }
    }
    if (error.code.trim()) {
      return error.code.trim();
    }
    return `HTTP_${error.status}`;
  }
  if (error && typeof error === 'object') {
    const obj = error as { error_code?: unknown; code?: unknown };
    if (typeof obj.error_code === 'string' && obj.error_code.trim()) {
      return obj.error_code.trim();
    }
    if (typeof obj.code === 'string' && obj.code.trim()) {
      return obj.code.trim();
    }
  }
  return 'NETWORK_ERROR';
};

export type ApplySnapshotResult = {
  state: CrossTeamInternalState;
  notifications: CrossTeamNotificationEvent[];
  ignoredStaleRevision: boolean;
};

const appendBoundedDedupeKey = (keys: string[], key: string): string[] => {
  const next = [...keys, key];
  if (next.length > MAX_NOTIFIED_KEYS) {
    return next.slice(next.length - MAX_NOTIFIED_KEYS);
  }
  return next;
};

/**
 * Applies a freshly fetched (or `PUT /read` returned) snapshot using a strict
 * monotonic revision guard.
 *
 * - Older revisions (`next.revision < prev.snapshot.revision`) are ignored so
 *   out-of-order responses never roll back newer UI state.
 * - Equal revisions clear `stale` and refresh `lastSuccessAt` without re-firing
 *   notifications.
 * - The first successful snapshot for a user (cold start or restart) serves as
 *   a baseline: it updates badges/cards and seeds `knownStatusByNoticeId`
 *   without replaying notifications for already-present historical notices.
 * - Subsequent snapshots emit notification events only for:
 *   1. newly observed unread pending notices (`queued_busy` / `queued_dormant` / `queued_resetting`),
 *   2. notices transitioning from a non-failed status into `failed` (or newly
 *      observed unread `failed` notices).
 */
export const applyCrossTeamSnapshot = (
  prev: CrossTeamInternalState,
  rawSnapshot: CrossTeamInboxSnapshot,
  now: number = Date.now()
): ApplySnapshotResult => {
  const nextSnapshot = normalizeCrossTeamSnapshot(rawSnapshot);

  if (prev.snapshot !== null && nextSnapshot.revision < prev.snapshot.revision) {
    return {
      state: prev,
      notifications: [],
      ignoredStaleRevision: true,
    };
  }

  const isBaseline = !prev.hasLoadedOnce;
  const notifications: CrossTeamNotificationEvent[] = [];
  const notifiedSet = new Set(prev.notifiedKeys);
  let notifiedKeys = prev.notifiedKeys;
  const nextKnownStatus: Record<string, CrossTeamNoticeStatus> = { ...prev.knownStatusByNoticeId };

  for (const item of nextSnapshot.items) {
    const prevStatus = prev.knownStatusByNoticeId[item.notice_id];
    let trigger: CrossTeamNotificationTrigger | null = null;

    if (!isBaseline) {
      if (prevStatus === undefined) {
        if (isCrossTeamPendingStatus(item.status) && item.read_at === null) {
          trigger = 'pending';
        } else if (item.status === 'failed' && item.read_at === null) {
          trigger = 'failed';
        }
      } else if (prevStatus !== 'failed' && item.status === 'failed') {
        trigger = 'failed';
      }
    }

    nextKnownStatus[item.notice_id] = item.status;

    if (trigger) {
      const dedupeKey = buildCrossTeamNotificationDedupeKey(prev.userKey, item.notice_id, trigger);
      if (!notifiedSet.has(dedupeKey)) {
        notifiedSet.add(dedupeKey);
        notifiedKeys = appendBoundedDedupeKey(notifiedKeys, dedupeKey);
        notifications.push({
          noticeId: item.notice_id,
          targetTeamId: item.target_team_id,
          trigger,
          dedupeKey,
          status: item.status,
          errorCode: item.error_code,
        });
      }
    }
  }

  // Prune status entries no longer present in the backend snapshot once the map
  // grows large, keeping current snapshot items intact.
  const currentIds = new Set(nextSnapshot.items.map((item) => item.notice_id));
  if (Object.keys(nextKnownStatus).length > MAX_NOTIFIED_KEYS) {
    for (const id of Object.keys(nextKnownStatus)) {
      if (!currentIds.has(id)) {
        delete nextKnownStatus[id];
      }
    }
  }

  return {
    state: {
      userKey: prev.userKey,
      stateSeq: prev.stateSeq + 1,
      snapshot: nextSnapshot,
      stale: false,
      errorCode: null,
      lastSuccessAt: now,
      lastErrorAt: prev.lastErrorAt,
      hasLoadedOnce: true,
      knownStatusByNoticeId: nextKnownStatus,
      notifiedKeys,
    },
    notifications,
    ignoredStaleRevision: false,
  };
};

/**
 * Records a fetch failure (e.g. HTTP 503 STORE_UNAVAILABLE / STORE_CORRUPT or
 * offline network error). Preserves the previously loaded snapshot and counts
 * intact while marking the state `stale: true`.
 */
export const applyCrossTeamFetchFailure = (
  prev: CrossTeamInternalState,
  error: unknown,
  now: number = Date.now()
): CrossTeamInternalState => ({
  ...prev,
  stateSeq: prev.stateSeq + 1,
  stale: true,
  errorCode: extractCrossTeamErrorCode(error),
  lastErrorAt: now,
});

export const getCrossTeamCountsForTeam = (
  snapshot: CrossTeamInboxSnapshot | null,
  teamId: string
): CrossTeamTeamCounts => {
  if (!snapshot || !teamId) return EMPTY_CROSS_TEAM_COUNTS;
  return snapshot.counts[teamId] ?? EMPTY_CROSS_TEAM_COUNTS;
};

export const getCrossTeamTotalCounts = (
  snapshot: CrossTeamInboxSnapshot | null,
  visibleTeamIds?: ReadonlyArray<string>
): CrossTeamTeamCounts => {
  if (!snapshot) return EMPTY_CROSS_TEAM_COUNTS;
  const keys = visibleTeamIds ?? Object.keys(snapshot.counts);
  let unread = 0;
  let pending = 0;
  let failed = 0;
  for (const teamId of keys) {
    const c = snapshot.counts[teamId];
    if (!c) continue;
    unread += c.unread;
    pending += c.pending;
    failed += c.failed;
  }
  return { unread, pending, failed };
};

export const getCrossTeamItemsForTeam = (
  snapshot: CrossTeamInboxSnapshot | null,
  teamId: string
): CrossTeamNoticeItem[] => {
  if (!snapshot || !teamId) return [];
  return snapshot.items.filter((item) => item.target_team_id === teamId);
};

export const hasActiveCrossTeamAlert = (counts: CrossTeamTeamCounts): boolean =>
  counts.unread > 0 || counts.pending > 0 || counts.failed > 0;

export type CrossTeamInboxPollerOptions = {
  initialUserKey: string;
  pollIntervalMs?: number;
  fetchSnapshot: () => Promise<CrossTeamInboxSnapshot>;
  markReadRequest: (noticeId: string) => Promise<CrossTeamInboxSnapshot>;
  onStateChange?: (state: CrossTeamInboxState) => void;
  onNotifications?: (events: CrossTeamNotificationEvent[]) => void | Promise<void>;
  now?: () => number;
};

export type CrossTeamInboxPoller = {
  start: () => void;
  stop: () => void;
  isRunning: () => boolean;
  getState: () => CrossTeamInboxState;
  setUserKey: (nextUserKey: string) => CrossTeamInboxState;
  refresh: (options?: CrossTeamRefreshOptions) => Promise<CrossTeamInboxState>;
  markRead: (noticeId: string) => Promise<CrossTeamInboxState>;
};

const statesEqual = (a: CrossTeamInboxState, b: CrossTeamInboxState): boolean =>
  a.userKey === b.userKey &&
  a.stateSeq === b.stateSeq &&
  a.snapshot === b.snapshot &&
  a.stale === b.stale &&
  a.errorCode === b.errorCode &&
  a.lastSuccessAt === b.lastSuccessAt &&
  a.lastErrorAt === b.lastErrorAt &&
  a.hasLoadedOnce === b.hasLoadedOnce;

/**
 * Single-exit polling controller.
 *
 * Guarantees at most ONE active interval timer per controller, coalesces
 * concurrent `refresh()` calls, isolates per-user snapshots and notification
 * deduplication buckets (switching users hides the previous user's data without
 * erasing it), guards against stale out-of-order snapshots or late failures
 * using both `revision` and a monotonic `mutationVersion`, and isolates
 * notification delivery errors so badge/card state updates are never blocked.
 */
export const createCrossTeamInboxPoller = (options: CrossTeamInboxPollerOptions): CrossTeamInboxPoller => {
  const pollIntervalMs = options.pollIntervalMs ?? CROSS_TEAM_POLL_INTERVAL_MS;
  const now = options.now ?? (() => Date.now());

  const statesByUser = new Map<string, CrossTeamInternalState>();
  const getOrCreateUserState = (userKey: string): CrossTeamInternalState => {
    if (!userKey) {
      return createInitialCrossTeamState('');
    }
    let existing = statesByUser.get(userKey);
    if (!existing) {
      existing = createInitialCrossTeamState(userKey);
      statesByUser.set(userKey, existing);
    }
    return existing;
  };

  let activeUserKey = options.initialUserKey;
  let internalState: CrossTeamInternalState = getOrCreateUserState(activeUserKey);
  let publicState: CrossTeamInboxState = toPublicCrossTeamState(internalState);
  let epoch = 0;
  let mutationVersion = 0;
  let timer: ReturnType<typeof setInterval> | null = null;
  let inFlightRefresh: Promise<CrossTeamInboxState> | null = null;
  let inFlightTargetRevision: number | null = null;
  let pendingMinRevision: number | null = null;

  const publish = (nextInternal: CrossTeamInternalState, notifications: CrossTeamNotificationEvent[] = []): void => {
    internalState = nextInternal;
    if (nextInternal.userKey) {
      statesByUser.set(nextInternal.userKey, nextInternal);
    }
    const nextPublic = toPublicCrossTeamState(nextInternal);
    const changed = !statesEqual(publicState, nextPublic);
    publicState = nextPublic;
    if (changed) {
      try {
        options.onStateChange?.(publicState);
      } catch (error) {
        console.error('[CrossTeamInboxPoller] onStateChange listener threw:', error);
      }
    }
    if (notifications.length > 0 && options.onNotifications) {
      // Isolate notification delivery failures so badges and activity cards are
      // never affected by OS/browser notification errors.
      try {
        void Promise.resolve(options.onNotifications(notifications)).catch((error) => {
          console.error('[CrossTeamInboxPoller] Notification delivery failed:', error);
        });
      } catch (error) {
        console.error('[CrossTeamInboxPoller] Notification delivery threw synchronously:', error);
      }
    }
  };

  const isRevisionSatisfied = (minRevision: number): boolean =>
    !internalState.stale && internalState.snapshot !== null && internalState.snapshot.revision >= minRevision;

  const startRefresh = (targetRevision: number | null): Promise<CrossTeamInboxState> => {
    const requestEpoch = epoch;
    const requestMutationVersion = mutationVersion;
    inFlightTargetRevision = targetRevision;
    let finished = false;
    let request: Promise<CrossTeamInboxState> | null = null;
    request = (async () => {
      let followUpTarget: number | null = null;
      try {
        const snapshot = await options.fetchSnapshot();
        if (requestEpoch !== epoch) {
          return publicState;
        }
        const applied = applyCrossTeamSnapshot(internalState, snapshot, now());
        if (!applied.ignoredStaleRevision) {
          // If a newer mutation already advanced state while this GET was in flight,
          // only commit if this snapshot actually advances revision or clears staleness.
          if (
            requestMutationVersion === mutationVersion ||
            (internalState.snapshot !== null && applied.state.snapshot!.revision > internalState.snapshot.revision) ||
            internalState.stale
          ) {
            mutationVersion += 1;
            publish(applied.state, applied.notifications);
          }
        }
        if (requestEpoch !== epoch) {
          return publicState;
        }
        if (pendingMinRevision !== null) {
          const target = pendingMinRevision;
          pendingMinRevision = null;
          if (!isRevisionSatisfied(target)) {
            followUpTarget = target;
          }
        }
        return publicState;
      } catch (error) {
        if (requestEpoch !== epoch) {
          return publicState;
        }
        pendingMinRevision = null;
        // Do not let a stale GET failure mark fresher state (e.g. from markRead) as stale.
        if (requestMutationVersion !== mutationVersion) {
          return publicState;
        }
        const failed = applyCrossTeamFetchFailure(internalState, error, now());
        publish(failed);
        return publicState;
      } finally {
        finished = true;
        if (inFlightRefresh === request) {
          inFlightRefresh = null;
          inFlightTargetRevision = null;
          if (followUpTarget !== null && requestEpoch === epoch && activeUserKey) {
            // Start the single trailing follow-up synchronously before `request`
            // settles so coalesced callers whose minRevision is still unmet
            // attach directly to this follow-up in their `.then()` continuation.
            void startRefresh(followUpTarget);
          }
        }
      }
    })();
    if (!finished) {
      inFlightRefresh = request;
    } else {
      inFlightTargetRevision = null;
    }
    return request;
  };

  const refresh = (refreshOptions?: CrossTeamRefreshOptions): Promise<CrossTeamInboxState> => {
    if (!activeUserKey) {
      return Promise.resolve(publicState);
    }
    const minRevision = normalizeMinRevision(refreshOptions);
    if (!inFlightRefresh) {
      if (minRevision !== null && isRevisionSatisfied(minRevision)) {
        return Promise.resolve(publicState);
      }
      return startRefresh(minRevision);
    }

    const currentInFlight = inFlightRefresh;
    if (minRevision === null) {
      return currentInFlight;
    }

    if (inFlightTargetRevision === null || minRevision > inFlightTargetRevision) {
      pendingMinRevision = pendingMinRevision === null ? minRevision : Math.max(pendingMinRevision, minRevision);
    }
    const callerEpoch = epoch;
    // Per-caller convergence: if the in-flight response already satisfies this
    // caller's minRevision (e.g. rev=4 for minRevision=4 while a concurrent
    // minRevision=5 triggers a trailing GET), return immediately; only callers
    // still below their own minRevision wait on the follow-up `inFlightRefresh`.
    return currentInFlight.then(() => {
      if (callerEpoch !== epoch) {
        return publicState;
      }
      if (isRevisionSatisfied(minRevision)) {
        return publicState;
      }
      return inFlightRefresh ?? publicState;
    });
  };

  const markRead = async (noticeId: string): Promise<CrossTeamInboxState> => {
    if (!activeUserKey) {
      return publicState;
    }
    const requestEpoch = epoch;
    const snapshot = await options.markReadRequest(noticeId);
    if (requestEpoch !== epoch) {
      return publicState;
    }
    const applied = applyCrossTeamSnapshot(internalState, snapshot, now());
    if (!applied.ignoredStaleRevision) {
      mutationVersion += 1;
      publish(applied.state, applied.notifications);
    }
    return publicState;
  };

  const setUserKey = (nextUserKey: string): CrossTeamInboxState => {
    if (activeUserKey === nextUserKey) {
      return publicState;
    }
    if (nextUserKey === '') {
      // Logging out discards cached per-user snapshots and loaded baselines so
      // re-logging into the same account treats its first snapshot as a fresh baseline.
      statesByUser.clear();
    } else if (activeUserKey) {
      // Persist the outgoing user's bucket untouched; switch view to the incoming user's isolated bucket.
      statesByUser.set(activeUserKey, internalState);
    }
    activeUserKey = nextUserKey;
    epoch += 1;
    mutationVersion += 1;
    inFlightRefresh = null;
    inFlightTargetRevision = null;
    pendingMinRevision = null;
    publish(getOrCreateUserState(nextUserKey));
    return publicState;
  };

  const start = (): void => {
    if (!activeUserKey || timer !== null) {
      return;
    }
    void refresh();
    timer = setInterval(() => {
      void refresh();
    }, pollIntervalMs);
  };

  const stop = (): void => {
    if (timer !== null) {
      clearInterval(timer);
      timer = null;
    }
    // Invalidate any in-flight refresh or markRead requests started before stop().
    epoch += 1;
    mutationVersion += 1;
    inFlightRefresh = null;
    inFlightTargetRevision = null;
    pendingMinRevision = null;
  };

  return {
    start,
    stop,
    isRunning: () => timer !== null,
    getState: () => publicState,
    setUserKey,
    refresh,
    markRead,
  };
};
