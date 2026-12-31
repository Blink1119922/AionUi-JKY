/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type { ITeamRunStateResponse, ITeamSlotWork, ITeamTurnBacklog } from '@/common/types/team/teamTypes';
import { buildNotificationDedupeKey } from '@/renderer/hooks/system/notification/browserNotificationCore';

export type TeamLeadBacklogNotification = {
  teamId: string;
  turnId: string;
  count: number;
  waitMinutes: number;
  dedupeKey: string;
};

export type TeamBacklogNotificationState = {
  /** Per-team last actually-delivered `turn_id` for the current authenticated account. */
  notifiedTurnByTeam: Record<string, string>;
  /** Per-team `turn_id` currently awaiting async lookup/delivery in the active mount scope. */
  pendingTurnByTeam: Record<string, string>;
  /** Currently active backlog `turn_id` per team in the active mount scope, used to guard async delivery. */
  activeTurnByTeam: Record<string, string>;
};

export type TeamBacklogObserver = (teamId: string, slotWorks: readonly ITeamSlotWork[] | undefined) => void;

let activeBacklogObserver: TeamBacklogObserver | null = null;

export const registerTeamBacklogObserver = (observer: TeamBacklogObserver): (() => void) => {
  activeBacklogObserver = observer;
  return () => {
    if (activeBacklogObserver === observer) {
      activeBacklogObserver = null;
    }
  };
};

export const observeTeamSlotWorkForBacklog = (
  teamId: string,
  slotWorks: readonly ITeamSlotWork[] | undefined
): void => {
  activeBacklogObserver?.(teamId, slotWorks);
};

export const createInitialTeamBacklogNotificationState = (): TeamBacklogNotificationState => ({
  notifiedTurnByTeam: {},
  pendingTurnByTeam: {},
  activeTurnByTeam: {},
});

/**
 * Extracts a validated active-turn backlog payload for the team leader slot.
 * Returns `undefined` for legacy payloads without `active_turn_backlog`, non-lead slots,
 * inactive/blocked slots, or while the turn is stopping / awaiting user confirmation.
 */
export const getActiveTurnBacklog = (work?: ITeamSlotWork): ITeamTurnBacklog | undefined => {
  if (!work || work.role !== 'lead' || !work.active_turn_id) return undefined;
  if (work.blocked_reason) return undefined;
  if (work.state === 'idle' || work.state === 'paused' || work.state === 'blocked') return undefined;
  const phase = work.active_turn_activity?.phase;
  if (phase === 'stopping' || phase === 'waiting_user') return undefined;
  const backlog = work.active_turn_backlog;
  if (!backlog) return undefined;
  if (
    typeof backlog.count !== 'number' ||
    !Number.isFinite(backlog.count) ||
    Math.trunc(backlog.count) <= 0 ||
    typeof backlog.oldest_queued_at_ms !== 'number' ||
    !Number.isFinite(backlog.oldest_queued_at_ms) ||
    backlog.oldest_queued_at_ms <= 0
  ) {
    return undefined;
  }
  return {
    count: Math.trunc(backlog.count),
    oldest_queued_at_ms: backlog.oldest_queued_at_ms,
  };
};

/**
 * Converts `oldest_queued_at_ms` into a human-friendly whole minute count (at least 1 min
 * once a valid backlog timestamp is present).
 */
export const getTeamBacklogWaitMinutes = (oldestQueuedAtMs: number, nowMs: number = Date.now()): number => {
  if (typeof oldestQueuedAtMs !== 'number' || !Number.isFinite(oldestQueuedAtMs) || oldestQueuedAtMs <= 0) {
    return 0;
  }
  return Math.max(1, Math.floor(Math.max(0, nowMs - oldestQueuedAtMs) / 60_000));
};

/**
 * Collects slot-work snapshots from a `run-state` response, preferring top-level
 * authoritative `slot_work` entries over `active_run.slot_work` for the same slot.
 */
export const collectSlotWorkFromRunState = (snapshot: ITeamRunStateResponse): ITeamSlotWork[] => {
  const bySlot = new Map<string, ITeamSlotWork>();
  for (const slot of snapshot.active_run?.slot_work ?? []) {
    bySlot.set(slot.slot_id, slot);
  }
  for (const slot of snapshot.slot_work ?? []) {
    bySlot.set(slot.slot_id, slot);
  }
  return Array.from(bySlot.values());
};

/**
 * Evaluates a batch of slot-work records for a team and emits at most one
 * per-turn backlog notification (`team-backlog:${teamId}:${turnId}`).
 * Completely independent of 035 team-completion unread tracking.
 */
export const evaluateLeadBacklogNotification = (
  state: TeamBacklogNotificationState,
  teamId: string,
  slotWorks: readonly ITeamSlotWork[] | undefined,
  options: {
    nowMs: number;
    suppressDelivery: boolean;
  }
): {
  state: TeamBacklogNotificationState;
  notification: TeamLeadBacklogNotification | null;
} => {
  if (!teamId || !slotWorks?.length) {
    return { state, notification: null };
  }

  let leadSlot: ITeamSlotWork | undefined;
  for (const slot of slotWorks) {
    if (slot.role === 'lead') {
      leadSlot = slot;
    }
  }
  if (!leadSlot) {
    return { state, notification: null };
  }

  const backlog = getActiveTurnBacklog(leadSlot);
  const turnId = leadSlot.active_turn_id;

  if (!backlog || !turnId) {
    const hasActive = teamId in state.activeTurnByTeam;
    const hasPending = teamId in state.pendingTurnByTeam;
    if (!hasActive && !hasPending) {
      return { state, notification: null };
    }
    const nextActive = hasActive ? { ...state.activeTurnByTeam } : state.activeTurnByTeam;
    if (hasActive) delete nextActive[teamId];
    const nextPending = hasPending ? { ...state.pendingTurnByTeam } : state.pendingTurnByTeam;
    if (hasPending) delete nextPending[teamId];
    return {
      state: {
        ...state,
        pendingTurnByTeam: nextPending,
        activeTurnByTeam: nextActive,
      },
      notification: null,
    };
  }

  const nextActive =
    state.activeTurnByTeam[teamId] === turnId
      ? state.activeTurnByTeam
      : { ...state.activeTurnByTeam, [teamId]: turnId };

  const dedupeKey = buildNotificationDedupeKey('team-backlog', `${teamId}:${turnId}`);
  if (
    state.notifiedTurnByTeam[teamId] === turnId ||
    state.pendingTurnByTeam[teamId] === turnId ||
    options.suppressDelivery
  ) {
    let nextPending = state.pendingTurnByTeam;
    if (teamId in state.pendingTurnByTeam && state.pendingTurnByTeam[teamId] !== turnId) {
      nextPending = { ...state.pendingTurnByTeam };
      delete nextPending[teamId];
    }
    return {
      state:
        nextActive === state.activeTurnByTeam && nextPending === state.pendingTurnByTeam
          ? state
          : {
              ...state,
              pendingTurnByTeam: nextPending,
              activeTurnByTeam: nextActive,
            },
      notification: null,
    };
  }

  return {
    state: {
      notifiedTurnByTeam: state.notifiedTurnByTeam,
      pendingTurnByTeam: { ...state.pendingTurnByTeam, [teamId]: turnId },
      activeTurnByTeam: nextActive,
    },
    notification: {
      teamId,
      turnId,
      count: backlog.count,
      waitMinutes: getTeamBacklogWaitMinutes(backlog.oldest_queued_at_ms, options.nowMs),
      dedupeKey,
    },
  };
};

/**
 * Records that a backlog notification for `(teamId, turnId)` was actually delivered
 * within an active mount scope, clearing any matching in-flight pending marker.
 */
export const markTeamBacklogNotificationDelivered = (
  state: TeamBacklogNotificationState,
  teamId: string,
  turnId: string
): TeamBacklogNotificationState => {
  const alreadyNotified = state.notifiedTurnByTeam[teamId] === turnId;
  const hasMatchingPending = state.pendingTurnByTeam[teamId] === turnId;
  if (alreadyNotified && !hasMatchingPending) {
    return state;
  }

  const nextNotified = alreadyNotified ? state.notifiedTurnByTeam : { ...state.notifiedTurnByTeam, [teamId]: turnId };
  let nextPending = state.pendingTurnByTeam;
  if (hasMatchingPending) {
    nextPending = { ...state.pendingTurnByTeam };
    delete nextPending[teamId];
  }

  return {
    notifiedTurnByTeam: nextNotified,
    pendingTurnByTeam: nextPending,
    activeTurnByTeam: state.activeTurnByTeam,
  };
};

/**
 * Clears an in-flight pending backlog notification entry without marking it delivered
 * (e.g. when delivery is suppressed or fails before reaching Electron/browser APIs).
 */
export const clearPendingTeamBacklogNotification = (
  state: TeamBacklogNotificationState,
  teamId: string,
  turnId: string
): TeamBacklogNotificationState => {
  if (state.pendingTurnByTeam[teamId] !== turnId) {
    return state;
  }
  const nextPending = { ...state.pendingTurnByTeam };
  delete nextPending[teamId];
  return {
    ...state,
    pendingTurnByTeam: nextPending,
  };
};

/**
 * Clears mount-scoped active and in-flight pending backlog tracking on Layout unmount
 * while retaining actually-delivered `notifiedTurnByTeam` records for the current account.
 */
export const clearTransientTeamBacklogNotificationState = (
  state: TeamBacklogNotificationState
): TeamBacklogNotificationState => {
  if (Object.keys(state.activeTurnByTeam).length === 0 && Object.keys(state.pendingTurnByTeam).length === 0) {
    return state;
  }
  return {
    notifiedTurnByTeam: state.notifiedTurnByTeam,
    pendingTurnByTeam: {},
    activeTurnByTeam: {},
  };
};

export const pruneTeamBacklogNotificationState = (
  state: TeamBacklogNotificationState,
  removedTeamId: string
): TeamBacklogNotificationState => {
  const hasActive = removedTeamId in state.activeTurnByTeam;
  const hasPending = removedTeamId in state.pendingTurnByTeam;
  const hasNotified = removedTeamId in state.notifiedTurnByTeam;
  if (!hasActive && !hasPending && !hasNotified) return state;

  const nextActive = hasActive ? { ...state.activeTurnByTeam } : state.activeTurnByTeam;
  if (hasActive) delete nextActive[removedTeamId];

  const nextPending = hasPending ? { ...state.pendingTurnByTeam } : state.pendingTurnByTeam;
  if (hasPending) delete nextPending[removedTeamId];

  const nextNotified = hasNotified ? { ...state.notifiedTurnByTeam } : state.notifiedTurnByTeam;
  if (hasNotified) delete nextNotified[removedTeamId];

  return {
    notifiedTurnByTeam: nextNotified,
    pendingTurnByTeam: nextPending,
    activeTurnByTeam: nextActive,
  };
};

export const pruneTeamBacklogNotificationStates = (
  state: TeamBacklogNotificationState,
  existingTeamIds: readonly string[]
): TeamBacklogNotificationState => {
  const alive = new Set(existingTeamIds);
  const nextActive: Record<string, string> = {};
  let activeChanged = false;
  for (const [teamId, turnId] of Object.entries(state.activeTurnByTeam)) {
    if (alive.has(teamId)) {
      nextActive[teamId] = turnId;
    } else {
      activeChanged = true;
    }
  }

  const nextPending: Record<string, string> = {};
  let pendingChanged = false;
  for (const [teamId, turnId] of Object.entries(state.pendingTurnByTeam)) {
    if (alive.has(teamId)) {
      nextPending[teamId] = turnId;
    } else {
      pendingChanged = true;
    }
  }

  const nextNotified: Record<string, string> = {};
  let notifiedChanged = false;
  for (const [teamId, turnId] of Object.entries(state.notifiedTurnByTeam)) {
    if (alive.has(teamId)) {
      nextNotified[teamId] = turnId;
    } else {
      notifiedChanged = true;
    }
  }

  if (!activeChanged && !pendingChanged && !notifiedChanged) return state;
  return {
    notifiedTurnByTeam: notifiedChanged ? nextNotified : state.notifiedTurnByTeam,
    pendingTurnByTeam: pendingChanged ? nextPending : state.pendingTurnByTeam,
    activeTurnByTeam: activeChanged ? nextActive : state.activeTurnByTeam,
  };
};
