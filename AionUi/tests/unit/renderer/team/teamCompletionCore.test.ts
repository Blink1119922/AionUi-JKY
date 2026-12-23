/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { describe, expect, it } from 'vitest';
import type { ITeamChildTurnEvent, ITeamRunEvent, ITeamSlotWorkChangedEvent } from '@/common/types/team/teamTypes';
import { buildNotificationDedupeKey } from '@/renderer/hooks/system/notification/browserNotificationCore';
import {
  teamCompletionStorageKey,
  createInitialTeamCompletionState,
  extractActiveTeamId,
  markAllTeamCompletionsViewed,
  markTeamCompletionViewed,
  pruneTeamCompletions,
  readStoredTeamCompletionUnread,
  reduceTeamChildTurnEvent,
  reduceTeamRunEvent,
  reduceTeamRunStateReconcile,
  reduceTeamSlotWorkChanged,
  writeStoredTeamCompletionUnread,
} from '@/renderer/pages/team/utils/teamCompletionCore';

const runEvent = (overrides: Partial<ITeamRunEvent> = {}): ITeamRunEvent => ({
  team_id: 'team-1',
  team_run_id: 'run-1',
  source: 'user_message',
  has_user_intervention: false,
  target_slot_id: 'lead-1',
  target_role: 'lead',
  status: 'running',
  queued_intent_count: 0,
  starting_batch_count: 0,
  running_batch_count: 1,
  active_enqueue_lease_count: 0,
  slot_work: [],
  ...overrides,
});

const slotWork = (
  slot_id: string,
  state: ITeamRunEvent['slot_work'][number]['state'],
  role: 'lead' | 'teammate' = 'teammate'
) => ({
  slot_id,
  role,
  state,
  queued_foreground_count: state === 'queued' ? 1 : 0,
  queued_background_count: 0,
  active_turn_id: state === 'running' ? `turn-${slot_id}` : null,
  active_turn_started_at_ms: state === 'running' ? 1000 : null,
  active_turn_elapsed_ms: null,
  active_turn_slow: null,
  active_turn_slow_threshold_ms: null,
  blocked_reason: null,
  team_run_id: 'run-1',
});

const slotChangedEvent = (
  team_id: string,
  slot_id: string,
  state: ITeamRunEvent['slot_work'][number]['state'],
  role: 'lead' | 'teammate' = 'teammate'
): ITeamSlotWorkChangedEvent => ({
  team_id,
  slot_work: slotWork(slot_id, state, role),
});

const childTurnEvent = (overrides: Partial<ITeamChildTurnEvent> = {}): ITeamChildTurnEvent => ({
  team_id: 'team-1',
  team_run_id: 'run-1',
  slot_id: 'worker-1',
  role: 'teammate',
  conversation_id: 'conv-worker-1',
  turn_id: 'turn-1',
  status: 'completed',
  ...overrides,
});

const createMemoryStorage = () => {
  const data = new Map<string, string>();
  return {
    getItem: (key: string) => data.get(key) ?? null,
    setItem: (key: string, value: string) => {
      data.set(key, value);
    },
    removeItem: (key: string) => {
      data.delete(key);
    },
  };
};

describe('teamCompletionCore', () => {
  it('extracts active team id accurately without prefix collisions', () => {
    expect(extractActiveTeamId('/team/team-1')).toBe('team-1');
    expect(extractActiveTeamId('/team/team-1/activity')).toBe('team-1');
    expect(extractActiveTeamId('/team/team-10')).toBe('team-10');
    expect(extractActiveTeamId('/conversation/c1')).toBeNull();
    expect(extractActiveTeamId('/guid')).toBeNull();
  });

  it('marks two teams sequentially and clears only the opened one', () => {
    const ctx = { activeTeamId: null, isWindowForeground: true, now: 1000 };
    let state = createInitialTeamCompletionState();

    state = reduceTeamRunEvent(state, runEvent({ team_id: 'team-1', team_run_id: 'r1', status: 'running' }), ctx).state;
    const done1 = reduceTeamRunEvent(
      state,
      runEvent({ team_id: 'team-1', team_run_id: 'r1', status: 'completed', running_batch_count: 0 }),
      { ...ctx, now: 2000 }
    );
    state = done1.state;
    expect(done1.notification).toEqual({
      teamId: 'team-1',
      runId: 'r1',
      outcome: 'completed',
      dedupeKey: buildNotificationDedupeKey('team-completion', 'team-1:r1'),
    });

    state = reduceTeamRunEvent(state, runEvent({ team_id: 'team-2', team_run_id: 'r2', status: 'running' }), ctx).state;
    const done2 = reduceTeamRunEvent(
      state,
      runEvent({ team_id: 'team-2', team_run_id: 'r2', status: 'completed', running_batch_count: 0 }),
      { ...ctx, now: 3000 }
    );
    state = done2.state;
    expect(done2.notification?.teamId).toBe('team-2');
    expect(Object.keys(state.unreadByTeam).toSorted()).toEqual(['team-1', 'team-2']);

    const afterOpen1 = markTeamCompletionViewed(state, 'team-1');
    expect(afterOpen1.unreadByTeam['team-1']).toBeUndefined();
    expect(afterOpen1.unreadByTeam['team-2']?.outcome).toBe('completed');

    const afterMarkAll = markAllTeamCompletionsViewed(afterOpen1);
    expect(afterMarkAll.unreadByTeam).toEqual({});
  });

  it('does not mark completion early when a teammate becomes idle while lead or another teammate still works', () => {
    const ctx = { activeTeamId: null, isWindowForeground: true, now: 1000 };
    let state = createInitialTeamCompletionState();

    state = reduceTeamRunEvent(
      state,
      runEvent({
        status: 'running',
        running_batch_count: 2,
        slot_work: [slotWork('lead-1', 'idle', 'lead'), slotWork('w1', 'running'), slotWork('w2', 'running')],
      }),
      ctx
    ).state;

    // Teammate w1 finishes mid-run; w2 is still running
    const midIdle = reduceTeamSlotWorkChanged(state, slotChangedEvent('team-1', 'w1', 'idle'), ctx);
    state = midIdle.state;
    expect(midIdle.notification).toBeNull();
    expect(state.unreadByTeam['team-1']).toBeUndefined();

    // w2 finishes, lead wakes up to wrap up
    state = reduceTeamRunEvent(
      state,
      runEvent({
        status: 'running',
        running_batch_count: 1,
        slot_work: [slotWork('lead-1', 'running', 'lead'), slotWork('w1', 'idle'), slotWork('w2', 'idle')],
      }),
      ctx
    ).state;
    expect(state.unreadByTeam['team-1']).toBeUndefined();

    // Whole team finishes after lead wrap-up
    const finalDone = reduceTeamRunEvent(
      state,
      runEvent({
        status: 'completed',
        running_batch_count: 0,
        slot_work: [slotWork('lead-1', 'idle', 'lead'), slotWork('w1', 'idle'), slotWork('w2', 'idle')],
      }),
      { ...ctx, now: 5000 }
    );
    expect(finalDone.notification?.outcome).toBe('completed');
    expect(finalDone.state.unreadByTeam['team-1']?.outcome).toBe('completed');
  });

  it('defers early runFailed while another slot is still active and marks failed only once all slots settle', () => {
    const ctx = { activeTeamId: null, isWindowForeground: true, now: 1000 };
    let state = createInitialTeamCompletionState();

    state = reduceTeamRunEvent(
      state,
      runEvent({
        status: 'running',
        running_batch_count: 2,
        slot_work: [slotWork('lead-1', 'running', 'lead'), slotWork('w1', 'running')],
      }),
      ctx
    ).state;

    // AionCore emits runFailed early when w1 fails while lead-1 is still running
    const earlyFail = reduceTeamRunEvent(
      state,
      runEvent({
        status: 'failed',
        running_batch_count: 1,
        slot_work: [slotWork('lead-1', 'running', 'lead'), slotWork('w1', 'idle')],
      }),
      { ...ctx, now: 2000 }
    );
    state = earlyFail.state;
    expect(earlyFail.notification).toBeNull();
    expect(state.unreadByTeam['team-1']).toBeUndefined();

    // Once lead-1 settles to idle, failed outcome fires once
    const settled = reduceTeamSlotWorkChanged(state, slotChangedEvent('team-1', 'lead-1', 'idle', 'lead'), {
      ...ctx,
      now: 3000,
    });
    expect(settled.notification).toEqual({
      teamId: 'team-1',
      runId: 'run-1',
      outcome: 'failed',
      dedupeKey: buildNotificationDedupeKey('team-completion', 'team-1:run-1'),
    });
    expect(settled.state.unreadByTeam['team-1']?.outcome).toBe('failed');
  });

  it('replaces failed outcome with completed when an automatic retry run starts and succeeds', () => {
    const ctx = { activeTeamId: null, isWindowForeground: true, now: 1000 };
    let state = createInitialTeamCompletionState();

    state = reduceTeamRunEvent(state, runEvent({ team_run_id: 'r-fail', status: 'running' }), ctx).state;
    const failed = reduceTeamRunEvent(
      state,
      runEvent({ team_run_id: 'r-fail', status: 'failed', running_batch_count: 0 }),
      { ...ctx, now: 2000 }
    );
    state = failed.state;
    expect(state.unreadByTeam['team-1']?.outcome).toBe('failed');

    // Retry run starts -> clears failed mark immediately
    const retryStarted = reduceTeamRunEvent(
      state,
      runEvent({
        team_run_id: 'r-retry',
        source: 'system_lifecycle',
        status: 'accepted',
        running_batch_count: 0,
        queued_intent_count: 1,
      }),
      { ...ctx, now: 2100 }
    );
    state = retryStarted.state;
    expect(state.unreadByTeam['team-1']).toBeUndefined();

    // Retry run succeeds -> final outcome is completed with no residual failed mark
    const retryDone = reduceTeamRunEvent(
      state,
      runEvent({ team_run_id: 'r-retry', source: 'system_lifecycle', status: 'completed', running_batch_count: 0 }),
      { ...ctx, now: 3000 }
    );
    expect(retryDone.notification?.outcome).toBe('completed');
    expect(retryDone.state.unreadByTeam['team-1']?.outcome).toBe('completed');
  });

  it('classifies runCompleted after childTurnCancelled with no subsequent completed turn as cancelled', () => {
    const ctx = { activeTeamId: null, isWindowForeground: true, now: 1000 };
    let state = createInitialTeamCompletionState();

    state = reduceTeamRunEvent(state, runEvent({ team_run_id: 'r1', status: 'running' }), ctx).state;
    state = reduceTeamChildTurnEvent(
      state,
      childTurnEvent({ team_run_id: 'r1', slot_id: 'lead-1', role: 'lead', status: 'cancelled' })
    );
    const ended = reduceTeamRunEvent(
      state,
      runEvent({ team_run_id: 'r1', status: 'completed', running_batch_count: 0 }),
      { ...ctx, now: 2000 }
    );
    expect(ended.notification?.outcome).toBe('cancelled');
    expect(ended.state.unreadByTeam['team-1']?.outcome).toBe('cancelled');
  });

  it('classifies runCompleted as completed when a replacement turn on the same slot completes after an earlier childTurnCancelled', () => {
    const ctx = { activeTeamId: null, isWindowForeground: true, now: 1000 };
    let state = createInitialTeamCompletionState();

    state = reduceTeamRunEvent(state, runEvent({ team_run_id: 'r1', status: 'running' }), ctx).state;
    state = reduceTeamChildTurnEvent(state, childTurnEvent({ team_run_id: 'r1', slot_id: 'w1', status: 'cancelled' }));
    state = reduceTeamChildTurnEvent(
      state,
      childTurnEvent({ team_run_id: 'r1', slot_id: 'w1', turn_id: 'replacement', status: 'completed' })
    );
    const ended = reduceTeamRunEvent(
      state,
      runEvent({ team_run_id: 'r1', status: 'completed', running_batch_count: 0 }),
      { ...ctx, now: 2000 }
    );
    expect(ended.notification?.outcome).toBe('completed');
    expect(ended.state.unreadByTeam['team-1']?.outcome).toBe('completed');
  });

  it.each([true, false])('keeps sibling cancellation independent of finish order (cancel first: %s)', (first) => {
    const ctx = { activeTeamId: null, isWindowForeground: true, now: 1000 };
    const cancelled = childTurnEvent({ status: 'cancelled' });
    const completed = childTurnEvent({ slot_id: 'lead-1', role: 'lead', turn_id: 'other' });
    const state = (first ? [cancelled, completed] : [completed, cancelled]).reduce(
      reduceTeamChildTurnEvent,
      createInitialTeamCompletionState()
    );
    const ended = reduceTeamRunEvent(state, runEvent({ status: 'completed', running_batch_count: 0 }), ctx);
    expect(ended.notification?.outcome).toBe('cancelled');
    expect(ended.state.unreadByTeam['team-1']?.outcome).toBe('cancelled');
  });

  it('does not mark or notify when actively viewing the team in foreground, but does when window is backgrounded', () => {
    let state = createInitialTeamCompletionState();
    state = reduceTeamRunEvent(state, runEvent({ team_run_id: 'r1', status: 'running' }), {
      activeTeamId: 'team-1',
      isWindowForeground: true,
      now: 1000,
    }).state;

    const fgDone = reduceTeamRunEvent(
      state,
      runEvent({ team_run_id: 'r1', status: 'completed', running_batch_count: 0 }),
      { activeTeamId: 'team-1', isWindowForeground: true, now: 2000 }
    );
    expect(fgDone.notification).toBeNull();
    expect(fgDone.state.unreadByTeam['team-1']).toBeUndefined();

    // Same team completes while window is backgrounded -> marks unread and notifies
    state = reduceTeamRunEvent(fgDone.state, runEvent({ team_run_id: 'r2', status: 'running' }), {
      activeTeamId: 'team-1',
      isWindowForeground: false,
      now: 3000,
    }).state;
    const bgDone = reduceTeamRunEvent(
      state,
      runEvent({ team_run_id: 'r2', status: 'completed', running_batch_count: 0 }),
      { activeTeamId: 'team-1', isWindowForeground: false, now: 4000 }
    );
    expect(bgDone.notification?.runId).toBe('r2');
    expect(bgDone.state.unreadByTeam['team-1']?.outcome).toBe('completed');
  });

  it('deduplicates replayed terminal events for the same run id', () => {
    const ctx = { activeTeamId: null, isWindowForeground: true, now: 1000 };
    let state = createInitialTeamCompletionState();
    state = reduceTeamRunEvent(state, runEvent({ team_run_id: 'r1', status: 'running' }), ctx).state;
    const first = reduceTeamRunEvent(
      state,
      runEvent({ team_run_id: 'r1', status: 'completed', running_batch_count: 0 }),
      ctx
    );
    expect(first.notification).not.toBeNull();

    const viewed = markTeamCompletionViewed(first.state, 'team-1');
    const replay = reduceTeamRunEvent(
      viewed,
      runEvent({ team_run_id: 'r1', status: 'completed', running_batch_count: 0 }),
      ctx
    );
    expect(replay.notification).toBeNull();
    expect(replay.state.unreadByTeam['team-1']).toBeUndefined();
  });

  it('clears unread mark when reconcile observes an active run on the team', () => {
    const initial = createInitialTeamCompletionState({
      'team-1': { outcome: 'completed', runId: 'r-old', completedAt: 1000 },
    });
    const reconciled = reduceTeamRunStateReconcile(
      initial,
      'team-1',
      { active_run: runEvent({ team_id: 'team-1', team_run_id: 'r-live', status: 'running' }), slot_work: [] },
      { activeTeamId: null, isWindowForeground: true, now: 2000 }
    );
    expect(reconciled.state.unreadByTeam['team-1']).toBeUndefined();
    expect(reconciled.unreadChanged).toBe(true);
  });

  it('persists unread entries across restart and prunes removed teams', () => {
    const storage = createMemoryStorage();
    const entries = {
      'team-1': { outcome: 'completed' as const, runId: 'r1', completedAt: 1234 },
      'team-2': { outcome: 'failed' as const, runId: 'r2', completedAt: 5678 },
    };
    writeStoredTeamCompletionUnread('system_default_user', entries, storage);
    expect(storage.getItem(teamCompletionStorageKey('system_default_user'))).toBeTruthy();

    const restored = readStoredTeamCompletionUnread('system_default_user', storage);
    expect(restored).toEqual(entries);

    const pruned = pruneTeamCompletions(createInitialTeamCompletionState(restored), ['team-1']);
    expect(Object.keys(pruned.state.unreadByTeam)).toEqual(['team-1']);
  });

  it('uses distinct kind-scoped dedupe keys for team completion vs cross-team notifications', () => {
    const k1 = buildNotificationDedupeKey('team-completion', 'team-1:ev-1');
    const k2 = buildNotificationDedupeKey('cross-team', 'team-1:ev-1');
    expect(k1).not.toBe(k2);
  });
});
