/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type {
  ITeamChildTurnEvent,
  ITeamRunEvent,
  ITeamRunStateResponse,
  ITeamSlotWork,
  ITeamSlotWorkChangedEvent,
  TeamRunStatus,
  TeamSlotWorkState,
} from '@/common/types/team/teamTypes';
import { buildNotificationDedupeKey } from '@/renderer/hooks/system/notification/browserNotificationCore';

export const teamCompletionStorageKey = (userId: string): string => `team-completion-unread:${userId}`;

export type TeamCompletionOutcome = 'completed' | 'failed' | 'cancelled';

export type TeamCompletionUnreadEntry = {
  outcome: TeamCompletionOutcome;
  runId: string;
  completedAt: number;
};

export type TeamCompletionUnreadMap = Record<string, TeamCompletionUnreadEntry>;

export type TeamCompletionNotification = {
  teamId: string;
  runId: string;
  outcome: TeamCompletionOutcome;
  dedupeKey: string;
};

export type TeamCompletionContext = {
  activeTeamId: string | null;
  isWindowForeground: boolean;
  now: number;
};

type PendingSettlement = {
  runId: string;
  outcome: TeamCompletionOutcome;
};

export type TeamCompletionState = {
  unreadByTeam: TeamCompletionUnreadMap;
  activeRunsByTeam: Record<string, string[]>;
  slotStatesByTeam: Record<string, Record<string, TeamSlotWorkState>>;
  pendingSettlementByTeam: Record<string, PendingSettlement>;
  cancelledSlotsByRun: Record<string, string[]>;
  notifiedRunKeys: string[];
};

export type TeamCompletionReduction = {
  state: TeamCompletionState;
  notification: TeamCompletionNotification | null;
  unreadChanged: boolean;
};

export type StorageLike = Pick<Storage, 'getItem' | 'setItem' | 'removeItem'>;

const ACTIVE_RUN_STATUSES = new Set<TeamRunStatus>(['accepted', 'running', 'cancelling']);
const TERMINAL_RUN_STATUSES = new Set<TeamRunStatus>(['completed', 'cancelled', 'failed']);
const ACTIVE_SLOT_STATES = new Set<TeamSlotWorkState>(['queued', 'starting', 'running']);
const VALID_OUTCOMES = new Set<TeamCompletionOutcome>(['completed', 'failed', 'cancelled']);
const OUTCOME_PRIORITY: Record<TeamCompletionOutcome, number> = {
  completed: 1,
  cancelled: 2,
  failed: 3,
};
const MAX_NOTIFIED_RUN_KEYS = 200;

const runKeyOf = (teamId: string, runId: string): string => `${teamId}:${runId}`;

export const extractActiveTeamId = (pathname: string): string | null => {
  const match = pathname.match(/^\/team\/([^/?#]+)/);
  if (!match?.[1]) return null;
  try {
    return decodeURIComponent(match[1]);
  } catch {
    return match[1];
  }
};

export const isTeamActivelyViewed = (
  teamId: string,
  activeTeamId: string | null,
  isWindowForeground: boolean
): boolean => isWindowForeground && activeTeamId === teamId;

const resolveStorage = (storage?: StorageLike | null): StorageLike | null => {
  if (storage !== undefined) return storage;
  try {
    return typeof localStorage === 'undefined' ? null : localStorage;
  } catch {
    return null;
  }
};

const isValidUnreadEntry = (value: unknown): value is TeamCompletionUnreadEntry => {
  if (!value || typeof value !== 'object') return false;
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate.outcome === 'string' &&
    VALID_OUTCOMES.has(candidate.outcome as TeamCompletionOutcome) &&
    typeof candidate.runId === 'string' &&
    candidate.runId.length > 0 &&
    typeof candidate.completedAt === 'number' &&
    Number.isFinite(candidate.completedAt)
  );
};

export const readStoredTeamCompletionUnread = (
  userId: string,
  storage?: StorageLike | null
): TeamCompletionUnreadMap => {
  const target = resolveStorage(storage);
  if (!target) return {};
  try {
    const raw = target.getItem(teamCompletionStorageKey(userId));
    if (!raw) return {};
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return {};
    const entries: TeamCompletionUnreadMap = {};
    for (const [teamId, entry] of Object.entries(parsed as Record<string, unknown>)) {
      if (teamId && isValidUnreadEntry(entry)) {
        entries[teamId] = {
          outcome: entry.outcome,
          runId: entry.runId,
          completedAt: entry.completedAt,
        };
      }
    }
    return entries;
  } catch {
    return {};
  }
};

export const writeStoredTeamCompletionUnread = (
  userId: string,
  entries: TeamCompletionUnreadMap,
  storage?: StorageLike | null
): void => {
  const target = resolveStorage(storage);
  if (!target) return;
  try {
    if (Object.keys(entries).length === 0) {
      target.removeItem(teamCompletionStorageKey(userId));
      return;
    }
    target.setItem(teamCompletionStorageKey(userId), JSON.stringify(entries));
  } catch {
    // ignore storage failures
  }
};

export const pruneStoredTeamCompletionUnread = (existingTeamIds: string[], userId: string): void => {
  const stored = readStoredTeamCompletionUnread(userId);
  const alive = new Set(existingTeamIds);
  let changed = false;
  const next: TeamCompletionUnreadMap = {};
  for (const [teamId, entry] of Object.entries(stored)) {
    if (alive.has(teamId)) {
      next[teamId] = entry;
    } else {
      changed = true;
    }
  }
  if (changed) {
    writeStoredTeamCompletionUnread(userId, next);
  }
};

export const createInitialTeamCompletionState = (initialUnread: TeamCompletionUnreadMap = {}): TeamCompletionState => ({
  unreadByTeam: { ...initialUnread },
  activeRunsByTeam: {},
  slotStatesByTeam: {},
  pendingSettlementByTeam: {},
  cancelledSlotsByRun: {},
  notifiedRunKeys: [],
});

const mergeSlotStates = (
  existing: Record<string, TeamSlotWorkState> | undefined,
  incoming: ITeamSlotWork[] | undefined
): Record<string, TeamSlotWorkState> => {
  const next: Record<string, TeamSlotWorkState> = { ...existing };
  for (const slot of incoming ?? []) {
    next[slot.slot_id] = slot.state;
  }
  return next;
};

const hasActiveSlot = (slots: Record<string, TeamSlotWorkState> | undefined): boolean => {
  if (!slots) return false;
  return Object.values(slots).some((slotState) => ACTIVE_SLOT_STATES.has(slotState));
};

const hasRemainingEventWork = (event: ITeamRunEvent): boolean =>
  event.queued_intent_count > 0 ||
  event.starting_batch_count > 0 ||
  event.running_batch_count > 0 ||
  event.active_enqueue_lease_count > 0;

const appendBounded = (list: string[], value: string, limit: number): string[] => {
  if (list.includes(value)) return list;
  const next = [...list, value];
  return next.length > limit ? next.slice(next.length - limit) : next;
};

const pickHigherPriorityOutcome = (
  first: TeamCompletionOutcome,
  second: TeamCompletionOutcome
): TeamCompletionOutcome => (OUTCOME_PRIORITY[second] >= OUTCOME_PRIORITY[first] ? second : first);

const settleTeamOutcome = (
  state: TeamCompletionState,
  teamId: string,
  runId: string,
  outcome: TeamCompletionOutcome,
  ctx: TeamCompletionContext
): TeamCompletionReduction => {
  const key = runKeyOf(teamId, runId);
  const nextPending = { ...state.pendingSettlementByTeam };
  delete nextPending[teamId];

  if (state.notifiedRunKeys.includes(key)) {
    return {
      state: {
        ...state,
        pendingSettlementByTeam: nextPending,
      },
      notification: null,
      unreadChanged: false,
    };
  }

  const nextNotified = appendBounded(state.notifiedRunKeys, key, MAX_NOTIFIED_RUN_KEYS);
  if (isTeamActivelyViewed(teamId, ctx.activeTeamId, ctx.isWindowForeground)) {
    return {
      state: {
        ...state,
        pendingSettlementByTeam: nextPending,
        notifiedRunKeys: nextNotified,
      },
      notification: null,
      unreadChanged: false,
    };
  }

  const nextUnread: TeamCompletionUnreadMap = {
    ...state.unreadByTeam,
    [teamId]: {
      outcome,
      runId,
      completedAt: ctx.now,
    },
  };

  return {
    state: {
      ...state,
      unreadByTeam: nextUnread,
      pendingSettlementByTeam: nextPending,
      notifiedRunKeys: nextNotified,
    },
    notification: {
      teamId,
      runId,
      outcome,
      dedupeKey: buildNotificationDedupeKey('team-completion', `${teamId}:${runId}`),
    },
    unreadChanged: true,
  };
};

export const reduceTeamRunEvent = (
  state: TeamCompletionState,
  event: ITeamRunEvent,
  ctx: TeamCompletionContext
): TeamCompletionReduction => {
  const teamId = event.team_id;
  const runId = event.team_run_id;
  const mergedSlots = mergeSlotStates(state.slotStatesByTeam[teamId], event.slot_work);
  const nextSlotsByTeam = {
    ...state.slotStatesByTeam,
    [teamId]: mergedSlots,
  };

  if (ACTIVE_RUN_STATUSES.has(event.status)) {
    const existingRuns = state.activeRunsByTeam[teamId] ?? [];
    const nextRuns = existingRuns.includes(runId) ? existingRuns : [...existingRuns, runId];
    const nextPending = { ...state.pendingSettlementByTeam };
    delete nextPending[teamId];

    const hadUnread = teamId in state.unreadByTeam;
    const nextUnread = hadUnread ? { ...state.unreadByTeam } : state.unreadByTeam;
    if (hadUnread) {
      delete nextUnread[teamId];
    }

    return {
      state: {
        ...state,
        unreadByTeam: nextUnread,
        activeRunsByTeam: {
          ...state.activeRunsByTeam,
          [teamId]: nextRuns,
        },
        slotStatesByTeam: nextSlotsByTeam,
        pendingSettlementByTeam: nextPending,
      },
      notification: null,
      unreadChanged: hadUnread,
    };
  }

  if (!TERMINAL_RUN_STATUSES.has(event.status)) {
    return { state, notification: null, unreadChanged: false };
  }

  const key = runKeyOf(teamId, runId);
  const remainingRuns = (state.activeRunsByTeam[teamId] ?? []).filter((id) => id !== runId);
  const nextActiveRuns = { ...state.activeRunsByTeam };
  if (remainingRuns.length > 0) {
    nextActiveRuns[teamId] = remainingRuns;
  } else {
    delete nextActiveRuns[teamId];
  }

  const cancelledSlotsByRun = { ...state.cancelledSlotsByRun };
  const hadChildCancel = !!cancelledSlotsByRun[key]?.length;
  delete cancelledSlotsByRun[key];

  let outcome: TeamCompletionOutcome;
  if (event.status === 'failed') {
    outcome = 'failed';
  } else if (event.status === 'cancelled') {
    outcome = 'cancelled';
  } else {
    outcome = hadChildCancel ? 'cancelled' : 'completed';
  }

  const intermediateState: TeamCompletionState = {
    ...state,
    activeRunsByTeam: nextActiveRuns,
    slotStatesByTeam: nextSlotsByTeam,
    cancelledSlotsByRun,
  };

  // Defer marking/notifying when other runs or slots in the team are still
  // active (e.g. AionCore emitting `team.runFailed` before sibling slots finish).
  if (remainingRuns.length > 0 || hasRemainingEventWork(event) || hasActiveSlot(mergedSlots)) {
    const existingPending = intermediateState.pendingSettlementByTeam[teamId];
    const combinedOutcome = existingPending ? pickHigherPriorityOutcome(existingPending.outcome, outcome) : outcome;
    return {
      state: {
        ...intermediateState,
        pendingSettlementByTeam: {
          ...intermediateState.pendingSettlementByTeam,
          [teamId]: {
            runId,
            outcome: combinedOutcome,
          },
        },
      },
      notification: null,
      unreadChanged: false,
    };
  }

  const existingPending = intermediateState.pendingSettlementByTeam[teamId];
  const finalOutcome =
    existingPending && existingPending.runId === runId
      ? pickHigherPriorityOutcome(existingPending.outcome, outcome)
      : outcome;

  return settleTeamOutcome(intermediateState, teamId, runId, finalOutcome, ctx);
};

export const reduceTeamSlotWorkChanged = (
  state: TeamCompletionState,
  event: ITeamSlotWorkChangedEvent,
  ctx: TeamCompletionContext
): TeamCompletionReduction => {
  const teamId = event.team_id;
  const mergedSlots = mergeSlotStates(state.slotStatesByTeam[teamId], [event.slot_work]);
  const nextState: TeamCompletionState = {
    ...state,
    slotStatesByTeam: {
      ...state.slotStatesByTeam,
      [teamId]: mergedSlots,
    },
  };

  const pending = nextState.pendingSettlementByTeam[teamId];
  if (!pending) {
    return { state: nextState, notification: null, unreadChanged: false };
  }

  const hasActiveRuns = (nextState.activeRunsByTeam[teamId]?.length ?? 0) > 0;
  if (hasActiveRuns || hasActiveSlot(mergedSlots)) {
    return { state: nextState, notification: null, unreadChanged: false };
  }

  return settleTeamOutcome(nextState, teamId, pending.runId, pending.outcome, ctx);
};

export const reduceTeamChildTurnEvent = (
  state: TeamCompletionState,
  event: ITeamChildTurnEvent
): TeamCompletionState => {
  const key = runKeyOf(event.team_id, event.team_run_id);
  const slots = state.cancelledSlotsByRun[key] ?? [];
  if (event.status !== 'cancelled' && event.status !== 'completed') return state;
  if (slots.includes(event.slot_id) === (event.status === 'cancelled')) return state;
  const next =
    event.status === 'cancelled' ? [...slots, event.slot_id] : slots.filter((slot) => slot !== event.slot_id);
  const cancelledSlotsByRun = { ...state.cancelledSlotsByRun };
  if (next.length) {
    cancelledSlotsByRun[key] = next;
    // Bound orphaned entries if a terminal run event was lost.
    const keys = Object.keys(cancelledSlotsByRun);
    if (keys.length > MAX_NOTIFIED_RUN_KEYS) delete cancelledSlotsByRun[keys[0]];
  } else delete cancelledSlotsByRun[key];
  return { ...state, cancelledSlotsByRun };
};

export const reduceTeamRunStateReconcile = (
  state: TeamCompletionState,
  teamId: string,
  snapshot: ITeamRunStateResponse,
  ctx: TeamCompletionContext
): TeamCompletionReduction => {
  const nextSlots: Record<string, TeamSlotWorkState> = {};
  for (const slot of snapshot.slot_work ?? []) {
    nextSlots[slot.slot_id] = slot.state;
  }
  for (const slot of snapshot.active_run?.slot_work ?? []) {
    nextSlots[slot.slot_id] = slot.state;
  }

  const activeRun =
    snapshot.active_run && ACTIVE_RUN_STATUSES.has(snapshot.active_run.status) ? snapshot.active_run : null;

  const nextActiveRuns = { ...state.activeRunsByTeam };
  if (activeRun) {
    nextActiveRuns[teamId] = [activeRun.team_run_id];
  } else {
    delete nextActiveRuns[teamId];
  }

  const nextSlotsByTeam = {
    ...state.slotStatesByTeam,
    [teamId]: nextSlots,
  };

  if (activeRun) {
    const hadUnread = teamId in state.unreadByTeam;
    const nextUnread = hadUnread ? { ...state.unreadByTeam } : state.unreadByTeam;
    if (hadUnread) delete nextUnread[teamId];

    const nextPending = { ...state.pendingSettlementByTeam };
    delete nextPending[teamId];

    return {
      state: {
        ...state,
        unreadByTeam: nextUnread,
        activeRunsByTeam: nextActiveRuns,
        slotStatesByTeam: nextSlotsByTeam,
        pendingSettlementByTeam: nextPending,
      },
      notification: null,
      unreadChanged: hadUnread,
    };
  }

  const reconciledState: TeamCompletionState = {
    ...state,
    activeRunsByTeam: nextActiveRuns,
    slotStatesByTeam: nextSlotsByTeam,
  };

  const pending = reconciledState.pendingSettlementByTeam[teamId];
  if (pending && !hasActiveSlot(nextSlots)) {
    return settleTeamOutcome(reconciledState, teamId, pending.runId, pending.outcome, ctx);
  }

  return { state: reconciledState, notification: null, unreadChanged: false };
};

export const markTeamCompletionViewed = (state: TeamCompletionState, teamId: string): TeamCompletionState => {
  if (!(teamId in state.unreadByTeam)) return state;
  const nextUnread = { ...state.unreadByTeam };
  delete nextUnread[teamId];
  return {
    ...state,
    unreadByTeam: nextUnread,
  };
};

export const markAllTeamCompletionsViewed = (state: TeamCompletionState): TeamCompletionState => {
  if (Object.keys(state.unreadByTeam).length === 0) return state;
  return {
    ...state,
    unreadByTeam: {},
  };
};

export const pruneTeamCompletions = (
  state: TeamCompletionState,
  existingTeamIds: string[]
): { state: TeamCompletionState; unreadChanged: boolean } => {
  const alive = new Set(existingTeamIds);
  let unreadChanged = false;
  const nextUnread: TeamCompletionUnreadMap = {};
  for (const [teamId, entry] of Object.entries(state.unreadByTeam)) {
    if (alive.has(teamId)) {
      nextUnread[teamId] = entry;
    } else {
      unreadChanged = true;
    }
  }

  const nextActiveRuns: Record<string, string[]> = {};
  for (const [teamId, runs] of Object.entries(state.activeRunsByTeam)) {
    if (alive.has(teamId)) nextActiveRuns[teamId] = runs;
  }

  const nextSlotStates: Record<string, Record<string, TeamSlotWorkState>> = {};
  for (const [teamId, slots] of Object.entries(state.slotStatesByTeam)) {
    if (alive.has(teamId)) nextSlotStates[teamId] = slots;
  }

  const nextPending: Record<string, PendingSettlement> = {};
  for (const [teamId, pending] of Object.entries(state.pendingSettlementByTeam)) {
    if (alive.has(teamId)) nextPending[teamId] = pending;
  }

  return {
    state: {
      ...state,
      unreadByTeam: unreadChanged ? nextUnread : state.unreadByTeam,
      activeRunsByTeam: nextActiveRuns,
      slotStatesByTeam: nextSlotStates,
      pendingSettlementByTeam: nextPending,
    },
    unreadChanged,
  };
};
