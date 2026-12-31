/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { describe, expect, it } from 'vitest';
import type { ITeamSlotWork } from '@/common/types/team/teamTypes';
import { buildNotificationDedupeKey } from '@/renderer/hooks/system/notification/browserNotificationCore';
import {
  clearPendingTeamBacklogNotification,
  clearTransientTeamBacklogNotificationState,
  collectSlotWorkFromRunState,
  createInitialTeamBacklogNotificationState,
  evaluateLeadBacklogNotification,
  getActiveTurnBacklog,
  getTeamBacklogWaitMinutes,
  markTeamBacklogNotificationDelivered,
  pruneTeamBacklogNotificationState,
  pruneTeamBacklogNotificationStates,
} from '@/renderer/pages/team/utils/teamBacklogNotificationCore';

const makeSlotWork = (overrides: Partial<ITeamSlotWork> = {}): ITeamSlotWork => ({
  slot_id: 'lead-1',
  role: 'lead',
  state: 'running',
  queued_foreground_count: 2,
  queued_background_count: 0,
  active_turn_id: 'turn-1',
  active_turn_started_at_ms: 1_700_000_000_000,
  active_turn_elapsed_ms: null,
  active_turn_slow: null,
  active_turn_slow_threshold_ms: null,
  blocked_reason: null,
  team_run_id: 'run-1',
  active_turn_activity: {
    phase: 'tool_running',
    tool_name: 'run_command',
    tool_count: 1,
    since_ms: 1_700_000_010_000,
  },
  active_turn_backlog: {
    oldest_queued_at_ms: 1_700_000_020_000,
    count: 2,
  },
  ...overrides,
});

describe('teamBacklogNotificationCore', () => {
  it('validates active_turn_backlog strictly for active lead turns and rejects legacy, non-lead, stopping, waiting_user, or malformed payloads', () => {
    expect(getActiveTurnBacklog(makeSlotWork())).toEqual({
      oldest_queued_at_ms: 1_700_000_020_000,
      count: 2,
    });
    expect(
      getActiveTurnBacklog(
        makeSlotWork({
          active_turn_activity: { phase: 'quiet', tool_count: 0, since_ms: 1_700_000_010_000 },
        })
      )
    ).toEqual({
      oldest_queued_at_ms: 1_700_000_020_000,
      count: 2,
    });

    // Legacy backend omitting active_turn_backlog or sending null
    expect(getActiveTurnBacklog(makeSlotWork({ active_turn_backlog: undefined }))).toBeUndefined();
    expect(getActiveTurnBacklog(makeSlotWork({ active_turn_backlog: null }))).toBeUndefined();

    // Non-lead, missing active_turn_id, blocked, paused/idle, stopping, waiting_user
    expect(getActiveTurnBacklog(makeSlotWork({ role: 'teammate' }))).toBeUndefined();
    expect(getActiveTurnBacklog(makeSlotWork({ active_turn_id: null }))).toBeUndefined();
    expect(getActiveTurnBacklog(makeSlotWork({ state: 'blocked', blocked_reason: 'runtime_failed' }))).toBeUndefined();
    expect(getActiveTurnBacklog(makeSlotWork({ state: 'paused' }))).toBeUndefined();
    expect(getActiveTurnBacklog(makeSlotWork({ state: 'idle' }))).toBeUndefined();
    expect(
      getActiveTurnBacklog(
        makeSlotWork({
          active_turn_activity: { phase: 'stopping', tool_count: 0, since_ms: 1_700_000_050_000 },
        })
      )
    ).toBeUndefined();
    expect(
      getActiveTurnBacklog(
        makeSlotWork({
          active_turn_activity: { phase: 'waiting_user', tool_count: 0, since_ms: 1_700_000_050_000 },
        })
      )
    ).toBeUndefined();

    // Invalid numeric fields
    expect(
      getActiveTurnBacklog(makeSlotWork({ active_turn_backlog: { oldest_queued_at_ms: 1_700_000_020_000, count: 0 } }))
    ).toBeUndefined();
    expect(
      getActiveTurnBacklog(makeSlotWork({ active_turn_backlog: { oldest_queued_at_ms: 0, count: 1 } }))
    ).toBeUndefined();
  });

  it('computes whole wait minutes clamped to >= 1 min for valid timestamps', () => {
    const base = 1_700_000_000_000;
    expect(getTeamBacklogWaitMinutes(base, base + 180_000)).toBe(3);
    expect(getTeamBacklogWaitMinutes(base, base + 239_999)).toBe(3);
    expect(getTeamBacklogWaitMinutes(base, base + 240_000)).toBe(4);
    expect(getTeamBacklogWaitMinutes(base, base + 10_000)).toBe(1);
    expect(getTeamBacklogWaitMinutes(base, base - 5_000)).toBe(1);
    expect(getTeamBacklogWaitMinutes(0, base)).toBe(0);
  });

  it('prefers top-level slot_work over active_run.slot_work when merging run-state snapshots', () => {
    const staleLead = makeSlotWork({ active_turn_backlog: null });
    const freshLead = makeSlotWork({
      active_turn_backlog: { oldest_queued_at_ms: 1_700_000_020_000, count: 3 },
    });
    const worker = makeSlotWork({ slot_id: 'w1', role: 'teammate', active_turn_backlog: null });

    const merged = collectSlotWorkFromRunState({
      active_run: {
        team_id: 'team-1',
        team_run_id: 'run-1',
        source: 'user_message',
        has_user_intervention: false,
        target_slot_id: 'lead-1',
        target_role: 'lead',
        status: 'running',
        queued_intent_count: 3,
        starting_batch_count: 0,
        running_batch_count: 1,
        active_enqueue_lease_count: 0,
        slot_work: [staleLead, worker],
      },
      slot_work: [freshLead],
    });

    const lead = merged.find((slot) => slot.slot_id === 'lead-1');
    expect(lead?.active_turn_backlog?.count).toBe(3);
    expect(merged.some((slot) => slot.slot_id === 'w1')).toBe(true);
  });

  it('fires at most once per (teamId, turnId), re-notifies on a new turnId, and keeps dedupe keys distinct from 035', () => {
    const nowMs = 1_700_000_200_000;
    let state = createInitialTeamBacklogNotificationState();

    const first = evaluateLeadBacklogNotification(state, 'team-1', [makeSlotWork()], {
      nowMs,
      suppressDelivery: false,
    });
    state = first.state;
    expect(first.notification).toEqual({
      teamId: 'team-1',
      turnId: 'turn-1',
      count: 2,
      waitMinutes: 3,
      dedupeKey: 'team-backlog:team-1:turn-1',
    });
    expect(first.notification?.dedupeKey).not.toBe(buildNotificationDedupeKey('team-completion', 'team-1:turn-1'));
    expect(state.pendingTurnByTeam).toEqual({ 'team-1': 'turn-1' });
    expect(state.notifiedTurnByTeam).toEqual({});

    // Repeated update while still pending -> suppressed without double dispatch
    const repeatWhilePending = evaluateLeadBacklogNotification(
      state,
      'team-1',
      [makeSlotWork({ active_turn_backlog: { oldest_queued_at_ms: 1_700_000_020_000, count: 3 } })],
      { nowMs: nowMs + 10_000, suppressDelivery: false }
    );
    state = repeatWhilePending.state;
    expect(repeatWhilePending.notification).toBeNull();

    // Mark actually delivered -> moves from pending to notifiedTurnByTeam
    state = markTeamBacklogNotificationDelivered(state, 'team-1', 'turn-1');
    expect(state.pendingTurnByTeam).toEqual({});
    expect(state.notifiedTurnByTeam).toEqual({ 'team-1': 'turn-1' });

    // Repeated update for the same turn with higher count -> suppressed
    const repeat = evaluateLeadBacklogNotification(
      state,
      'team-1',
      [makeSlotWork({ active_turn_backlog: { oldest_queued_at_ms: 1_700_000_020_000, count: 4 } })],
      { nowMs: nowMs + 30_000, suppressDelivery: false }
    );
    state = repeat.state;
    expect(repeat.notification).toBeNull();

    // Backlog clears when turn completes
    const cleared = evaluateLeadBacklogNotification(
      state,
      'team-1',
      [makeSlotWork({ state: 'idle', active_turn_id: null, active_turn_backlog: null })],
      { nowMs: nowMs + 60_000, suppressDelivery: false }
    );
    state = cleared.state;
    expect(cleared.notification).toBeNull();
    expect(state.activeTurnByTeam['team-1']).toBeUndefined();

    // New turn hitting backlog fires again
    const secondTurn = evaluateLeadBacklogNotification(
      state,
      'team-1',
      [
        makeSlotWork({
          active_turn_id: 'turn-2',
          active_turn_backlog: { oldest_queued_at_ms: nowMs + 100_000, count: 1 },
        }),
      ],
      { nowMs: nowMs + 280_000, suppressDelivery: false }
    );
    expect(secondTurn.notification).toEqual({
      teamId: 'team-1',
      turnId: 'turn-2',
      count: 1,
      waitMinutes: 3,
      dedupeKey: 'team-backlog:team-1:turn-2',
    });
  });

  it('does not burn the per-turn dedupe key when delivery is suppressed (e.g. actively viewing team)', () => {
    const nowMs = 1_700_000_200_000;
    let state = createInitialTeamBacklogNotificationState();

    const suppressed = evaluateLeadBacklogNotification(state, 'team-1', [makeSlotWork()], {
      nowMs,
      suppressDelivery: true,
    });
    state = suppressed.state;
    expect(suppressed.notification).toBeNull();
    expect(state.activeTurnByTeam['team-1']).toBe('turn-1');
    expect(state.notifiedTurnByTeam).toEqual({});

    // Later unsuppressed update for the same turn notifies once
    const unsuppressed = evaluateLeadBacklogNotification(state, 'team-1', [makeSlotWork()], {
      nowMs: nowMs + 60_000,
      suppressDelivery: false,
    });
    expect(unsuppressed.notification?.dedupeKey).toBe('team-backlog:team-1:turn-1');
    expect(unsuppressed.notification?.waitMinutes).toBe(4);
  });

  it('prunes only the removed team state', () => {
    const nowMs = 1_700_000_200_000;
    let state = createInitialTeamBacklogNotificationState();
    state = evaluateLeadBacklogNotification(state, 'team-1', [makeSlotWork()], {
      nowMs,
      suppressDelivery: false,
    }).state;
    state = markTeamBacklogNotificationDelivered(state, 'team-1', 'turn-1');
    state = evaluateLeadBacklogNotification(state, 'team-2', [makeSlotWork()], {
      nowMs,
      suppressDelivery: false,
    }).state;
    state = markTeamBacklogNotificationDelivered(state, 'team-2', 'turn-1');
    state = evaluateLeadBacklogNotification(state, 'team-3', [makeSlotWork()], {
      nowMs,
      suppressDelivery: false,
    }).state;

    const pruned = pruneTeamBacklogNotificationState(state, 'team-1');
    expect(pruned.activeTurnByTeam).toEqual({ 'team-2': 'turn-1', 'team-3': 'turn-1' });
    expect(pruned.pendingTurnByTeam).toEqual({ 'team-3': 'turn-1' });
    expect(pruned.notifiedTurnByTeam).toEqual({ 'team-2': 'turn-1' });

    const bulkPruned = pruneTeamBacklogNotificationStates(state, ['team-1']);
    expect(bulkPruned.activeTurnByTeam).toEqual({ 'team-1': 'turn-1' });
    expect(bulkPruned.pendingTurnByTeam).toEqual({});
    expect(bulkPruned.notifiedTurnByTeam).toEqual({ 'team-1': 'turn-1' });
  });

  it('clears transient active and pending state on unmount while preserving delivered turns, and releases failed pending turns', () => {
    const nowMs = 1_700_000_200_000;
    let state = createInitialTeamBacklogNotificationState();

    // team-delivered actually delivers turn-1; team-pending stays in-flight
    state = evaluateLeadBacklogNotification(state, 'team-delivered', [makeSlotWork({ active_turn_id: 'turn-1' })], {
      nowMs,
      suppressDelivery: false,
    }).state;
    state = markTeamBacklogNotificationDelivered(state, 'team-delivered', 'turn-1');
    state = evaluateLeadBacklogNotification(state, 'team-pending', [makeSlotWork({ active_turn_id: 'turn-2' })], {
      nowMs,
      suppressDelivery: false,
    }).state;

    const afterUnmount = clearTransientTeamBacklogNotificationState(state);
    expect(afterUnmount.activeTurnByTeam).toEqual({});
    expect(afterUnmount.pendingTurnByTeam).toEqual({});
    expect(afterUnmount.notifiedTurnByTeam).toEqual({ 'team-delivered': 'turn-1' });

    // Reconcile after unmount: delivered turn stays suppressed, previously-pending turn can dispatch again
    const retryDelivered = evaluateLeadBacklogNotification(
      afterUnmount,
      'team-delivered',
      [makeSlotWork({ active_turn_id: 'turn-1' })],
      { nowMs: nowMs + 5_000, suppressDelivery: false }
    );
    expect(retryDelivered.notification).toBeNull();

    const retryPending = evaluateLeadBacklogNotification(
      retryDelivered.state,
      'team-pending',
      [makeSlotWork({ active_turn_id: 'turn-2' })],
      { nowMs: nowMs + 5_000, suppressDelivery: false }
    );
    expect(retryPending.notification?.dedupeKey).toBe('team-backlog:team-pending:turn-2');

    // Aborted delivery clears pending without marking delivered
    const released = clearPendingTeamBacklogNotification(retryPending.state, 'team-pending', 'turn-2');
    expect(released.pendingTurnByTeam).toEqual({});
    expect(released.notifiedTurnByTeam['team-pending']).toBeUndefined();
  });

  it('retains per-team notified turn across temporary alert drop and 200+ other-team turns, and re-notifies on a new turnId', () => {
    const nowMs = 1_700_000_200_000;
    let state = createInitialTeamBacklogNotificationState();

    // Team A notifies for turn-a1
    const firstA = evaluateLeadBacklogNotification(state, 'team-a', [makeSlotWork({ active_turn_id: 'turn-a1' })], {
      nowMs,
      suppressDelivery: false,
    });
    state = markTeamBacklogNotificationDelivered(firstA.state, 'team-a', 'turn-a1');
    expect(firstA.notification?.dedupeKey).toBe('team-backlog:team-a:turn-a1');

    // Team A temporarily drops backlog alert while same turn-a1 is still active (e.g. waiting_user or cleared backlog)
    const droppedA = evaluateLeadBacklogNotification(
      state,
      'team-a',
      [makeSlotWork({ active_turn_id: 'turn-a1', active_turn_backlog: null })],
      { nowMs: nowMs + 10_000, suppressDelivery: false }
    );
    state = droppedA.state;
    expect(droppedA.notification).toBeNull();
    expect(state.activeTurnByTeam['team-a']).toBeUndefined();

    // Team B triggers 210 distinct backlog turns
    for (let i = 1; i <= 210; i++) {
      const resB = evaluateLeadBacklogNotification(state, 'team-b', [makeSlotWork({ active_turn_id: `turn-b-${i}` })], {
        nowMs: nowMs + 10_000 + i * 1_000,
        suppressDelivery: false,
      });
      state = markTeamBacklogNotificationDelivered(resB.state, 'team-b', `turn-b-${i}`);
      expect(resB.notification?.dedupeKey).toBe(`team-backlog:team-b:turn-b-${i}`);
    }

    // Team A re-enters backlog on the SAME turn-a1 -> must still be deduplicated
    const resumedSameTurnA = evaluateLeadBacklogNotification(
      state,
      'team-a',
      [
        makeSlotWork({
          active_turn_id: 'turn-a1',
          active_turn_backlog: { oldest_queued_at_ms: 1_700_000_020_000, count: 3 },
        }),
      ],
      { nowMs: nowMs + 300_000, suppressDelivery: false }
    );
    state = resumedSameTurnA.state;
    expect(resumedSameTurnA.notification).toBeNull();
    expect(state.activeTurnByTeam['team-a']).toBe('turn-a1');

    // Team A starts a brand-new turn-a2 -> notifies again
    const nextTurnA = evaluateLeadBacklogNotification(state, 'team-a', [makeSlotWork({ active_turn_id: 'turn-a2' })], {
      nowMs: nowMs + 400_000,
      suppressDelivery: false,
    });
    expect(nextTurnA.notification?.dedupeKey).toBe('team-backlog:team-a:turn-a2');
  });
});
