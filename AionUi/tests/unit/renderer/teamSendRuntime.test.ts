import { describe, expect, it, vi } from 'vitest';
import type { ITeamSlotWork, TeamSlotBlockedReason } from '@/common/types/team/teamTypes';
import { BackendHttpError } from '@/common/adapter/httpBridge';
import {
  buildTeamRetryStartHandler,
  buildTeamSendRuntime,
  buildTeamStopHandler,
  buildTeamWorkStatusText,
  resolveTeamWorkStatusTone,
} from '@/renderer/pages/team/components/teamSendRuntime';
import type { TeamRunViewState } from '@/renderer/pages/team/hooks/useTeamRunView';
import { ipcBridge } from '@/common';

vi.mock('@/common', () => ({
  ipcBridge: { team: { attachAgent: { invoke: vi.fn(() => Promise.resolve()) } } },
}));

const work = (overrides: Partial<ITeamSlotWork> = {}): ITeamSlotWork => ({
  slot_id: 'lead',
  role: 'lead',
  state: 'idle',
  queued_foreground_count: 0,
  queued_background_count: 0,
  active_turn_id: null,
  active_turn_started_at_ms: null,
  active_turn_elapsed_ms: null,
  active_turn_slow: null,
  active_turn_slow_threshold_ms: null,
  blocked_reason: null,
  team_run_id: 'run-1',
  ...overrides,
});

const view = (slotWork?: ITeamSlotWork, sessionStopped = false): TeamRunViewState => ({
  activeRun: {
    team_id: 'team-1',
    team_run_id: 'run-1',
    source: 'user_message',
    has_user_intervention: false,
    target_slot_id: 'lead',
    target_role: 'lead',
    status: 'running',
    queued_intent_count: slotWork?.queued_foreground_count ?? 0,
    starting_batch_count: slotWork?.state === 'starting' ? 1 : 0,
    running_batch_count: slotWork?.state === 'running' ? 1 : 0,
    active_enqueue_lease_count: 0,
    slot_work: slotWork ? [slotWork] : [],
  },
  childTurnsBySlot: {},
  slotWorkBySlot: slotWork ? { [slotWork.slot_id]: slotWork } : {},
  sessionStopped,
});

describe('buildTeamSendRuntime', () => {
  it('treats the first queued user-visible team work item as processing', () => {
    const slotWork = work({
      state: 'queued',
      queued_foreground_count: 1,
    });
    const runtime = buildTeamSendRuntime({ slot_id: 'lead', runView: view(slotWork) });

    expect(runtime.loading).toBe(true);
    expect(runtime.queuedCount).toBe(1);
  });

  it('posts immediately while the slot is running with queued work', () => {
    const slotWork = work({
      state: 'running',
      queued_foreground_count: 2,
      queued_background_count: 3,
      active_turn_id: 'turn-1',
    });
    const runtime = buildTeamSendRuntime({ slot_id: 'lead', runView: view(slotWork), statusText: '5 queued' });

    expect(runtime.loading).toBe(true);
    expect(runtime.queuedCount).toBe(5);
    expect(runtime.statusText).toBe('5 queued');
    expect(runtime.runtimeGate).toEqual({ hydrated: true, canSendMessage: true, isProcessing: false });
  });

  it('keeps the stop affordance while a batch is starting', () => {
    const onStop = vi.fn(async () => {});
    const runtime = buildTeamSendRuntime({
      slot_id: 'lead',
      runView: view(work({ state: 'starting' })),
      onStop,
    });

    expect(runtime.loading).toBe(true);
    expect(runtime.onStop).toBe(onStop);
    expect(runtime.runtimeGate.canSendMessage).toBe(true);
  });

  it('does not show paused queued work as processing', () => {
    const slotWork = work({
      state: 'paused',
      queued_foreground_count: 2,
      queued_background_count: 3,
    });
    const runtime = buildTeamSendRuntime({ slot_id: 'lead', runView: view(slotWork) });

    expect(runtime.loading).toBe(false);
    expect(runtime.queuedCount).toBe(5);
  });

  it('allows sending while RuntimeStarting is blocked', () => {
    const runtime = buildTeamSendRuntime({
      slot_id: 'lead',
      runView: view(work({ state: 'blocked', blocked_reason: 'runtime_starting' })),
      statusText: 'Waiting for this assistant to start…',
    });

    expect(runtime.loading).toBe(false);
    expect(runtime.statusText).toBe('Waiting for this assistant to start…');
    expect(runtime.runtimeGate.canSendMessage).toBe(true);
  });

  it.each<TeamSlotBlockedReason>(['runtime_failed', 'removing'])(
    'blocks sending for fatal reason %s',
    (blocked_reason) => {
      const runtime = buildTeamSendRuntime({
        slot_id: 'lead',
        runView: view(work({ state: 'blocked', blocked_reason })),
        statusText: blocked_reason,
      });

      expect(runtime.runtimeGate.canSendMessage).toBe(false);
      expect(runtime.runtimeGate.isProcessing).toBe(false);
      expect(runtime.statusText).toBe(blocked_reason);
    }
  );

  it('keeps sending open for a stale session_stopped slot (recoverable, not fatal)', () => {
    const runtime = buildTeamSendRuntime({
      slot_id: 'lead',
      runView: view(work({ state: 'blocked', blocked_reason: 'session_stopped' })),
      statusText: 'session stopped',
    });

    expect(runtime.runtimeGate.canSendMessage).toBe(true);
    expect(runtime.statusText).toBe('session stopped');
  });

  it('forces the recoverable-stopped shape when sessionStopped is set', () => {
    const runtime = buildTeamSendRuntime({
      slot_id: 'lead',
      runView: view(work({ state: 'running', active_turn_id: 'turn-1' }), true),
      statusText: 'The team session has stopped.',
      sessionStopped: true,
    });

    expect(runtime.runtimeGate.canSendMessage).toBe(true);
    expect(runtime.loading).toBe(false);
    expect(runtime.statusText).toBe('The team session has stopped.');
  });

  it('overrides a residual fatal block when sessionStopped is set', () => {
    const runtime = buildTeamSendRuntime({
      slot_id: 'lead',
      runView: view(work({ state: 'blocked', blocked_reason: 'runtime_failed' }), true),
      statusText: 'The team session has stopped.',
      sessionStopped: true,
    });

    expect(runtime.runtimeGate.canSendMessage).toBe(true);
    expect(runtime.loading).toBe(false);
  });

  it('exposes the active turn start timestamp from slot work', () => {
    const slotWork = work({ state: 'running', active_turn_id: 'turn-1', active_turn_started_at_ms: 1_700_000_000_000 });
    const runtime = buildTeamSendRuntime({ slot_id: 'lead', runView: view(slotWork) });

    expect(runtime.startedAtMs).toBe(1_700_000_000_000);
  });

  it('normalizes a null start timestamp to null', () => {
    const slotWork = work({ state: 'running', active_turn_id: 'turn-1', active_turn_started_at_ms: null });
    const runtime = buildTeamSendRuntime({ slot_id: 'lead', runView: view(slotWork) });

    expect(runtime.startedAtMs).toBeNull();
  });

  it('returns a null start timestamp when the slot has no work', () => {
    const runtime = buildTeamSendRuntime({ slot_id: 'missing', runView: view() });

    expect(runtime.startedAtMs).toBeNull();
  });

  it('disables stop and stays loading during stopping phase', () => {
    const slotWork = work({
      state: 'running',
      active_turn_id: 'turn-1',
      active_turn_started_at_ms: 1_700_000_000_000,
      active_turn_activity: {
        phase: 'stopping',
        tool_count: 0,
        since_ms: 1_700_000_010_000,
      },
    });
    const runtime = buildTeamSendRuntime({
      slot_id: 'lead',
      runView: view(slotWork),
      statusText: 'Stopping…',
    });

    expect(runtime.loading).toBe(true);
    expect(runtime.stopDisabled).toBe(true);
    expect(runtime.startedAtMs).toBeNull();
    expect(runtime.statusText).toBe('Stopping…');
  });

  it('keeps stop enabled and suppresses duplicate startedAtMs during tool_running and quiet phases', () => {
    const toolWork = work({
      state: 'running',
      active_turn_id: 'turn-1',
      active_turn_started_at_ms: 1_700_000_000_000,
      active_turn_activity: {
        phase: 'tool_running',
        tool_name: 'run_command',
        tool_count: 1,
        since_ms: 1_700_000_060_000,
      },
    });
    const toolRuntime = buildTeamSendRuntime({ slot_id: 'lead', runView: view(toolWork) });
    expect(toolRuntime.loading).toBe(true);
    expect(toolRuntime.stopDisabled).toBe(false);
    expect(toolRuntime.startedAtMs).toBeNull();
    expect(toolRuntime.statusTone).toBe('default');

    const quietWork = work({
      state: 'running',
      active_turn_id: 'turn-1',
      active_turn_started_at_ms: 1_700_000_000_000,
      active_turn_activity: {
        phase: 'quiet',
        tool_count: 0,
        since_ms: 1_700_000_180_000,
        auto_stop_at_ms: 1_700_000_900_000,
      },
    });
    const quietRuntime = buildTeamSendRuntime({ slot_id: 'lead', runView: view(quietWork) });
    expect(quietRuntime.loading).toBe(true);
    expect(quietRuntime.stopDisabled).toBe(false);
    expect(quietRuntime.startedAtMs).toBeNull();
    expect(quietRuntime.statusTone).toBe('warning');
    expect(quietRuntime.prioritizeStatus).toBe(false);
  });

  it('marks turn_stalled and failed terminal states with warning tone while keeping user_cancelled neutral', () => {
    const stalled = work({
      state: 'paused',
      last_turn_end: { turn_id: 't1', cause: 'turn_stalled', at_ms: 1_700_000_900_000 },
    });
    const cancelled = work({
      state: 'paused',
      last_turn_end: { turn_id: 't2', cause: 'user_cancelled', at_ms: 1_700_000_900_000 },
    });
    const completed = work({
      state: 'idle',
      last_turn_end: { turn_id: 't3', cause: 'completed', at_ms: 1_700_000_900_000 },
    });

    expect(resolveTeamWorkStatusTone(stalled)).toBe('warning');
    expect(resolveTeamWorkStatusTone(cancelled)).toBe('default');
    expect(resolveTeamWorkStatusTone(completed)).toBe('default');
  });

  it('keeps warning tone and stalled copy while non-paused queued work waits after delivered turn_stalled until a new turn starts', () => {
    const stalledQueued = work({
      state: 'queued',
      queued_background_count: 1,
      active_turn_id: null,
      team_run_id: null,
      last_turn_end: {
        turn_id: 't3',
        cause: 'turn_stalled',
        at_ms: 1_700_000_900_000,
        reset_deferred: 'queued',
      },
    });
    expect(resolveTeamWorkStatusTone(stalledQueued)).toBe('warning');
    const runtime = buildTeamSendRuntime({ slot_id: 'lead', runView: view(stalledQueued) });
    expect(runtime.statusTone).toBe('warning');

    // Once a successor turn actually starts, tone returns to neutral active state.
    const startedNext = work({
      state: 'running',
      queued_background_count: 0,
      active_turn_id: 't4',
      last_turn_end: {
        turn_id: 't3',
        cause: 'turn_stalled',
        at_ms: 1_700_000_900_000,
        reset_deferred: 'queued',
      },
    });
    expect(resolveTeamWorkStatusTone(startedNext)).toBe('default');
  });

  it('switches statusTone to warning and suppresses duplicate startedAtMs when lead active_turn_backlog is present', () => {
    const backlogToolWork = work({
      role: 'lead',
      state: 'running',
      active_turn_id: 'turn-1',
      active_turn_started_at_ms: 1_700_000_000_000,
      queued_foreground_count: 2,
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
    });
    const runtime = buildTeamSendRuntime({
      slot_id: 'lead',
      runView: view(backlogToolWork),
      statusText: '2 queued',
    });
    expect(runtime.loading).toBe(true);
    expect(runtime.stopDisabled).toBe(false);
    expect(runtime.statusTone).toBe('warning');
    expect(runtime.prioritizeStatus).toBe(true);
    expect(runtime.startedAtMs).toBeNull();

    // Non-lead slot with active_turn_backlog is ignored (zero regression)
    const teammateBacklog = work({
      slot_id: 'worker-1',
      role: 'teammate',
      state: 'running',
      active_turn_id: 'turn-w1',
      active_turn_activity: {
        phase: 'tool_running',
        tool_name: 'run_command',
        tool_count: 1,
        since_ms: 1_700_000_010_000,
      },
      active_turn_backlog: { oldest_queued_at_ms: 1_700_000_020_000, count: 2 },
    });
    expect(resolveTeamWorkStatusTone(teammateBacklog)).toBe('default');

    // Stopping phase clears warning tone and disables stop even if stale active_turn_backlog remains
    const stoppingWithStaleBacklog = work({
      ...backlogToolWork,
      active_turn_activity: { phase: 'stopping', tool_count: 0, since_ms: 1_700_000_250_000 },
    });
    const stoppingRuntime = buildTeamSendRuntime({
      slot_id: 'lead',
      runView: view(stoppingWithStaleBacklog),
      statusText: 'Stopping…',
    });
    expect(stoppingRuntime.stopDisabled).toBe(true);
    expect(stoppingRuntime.prioritizeStatus).toBe(true);
    expect(stoppingRuntime.statusTone).toBe('default');
  });
});

describe('buildTeamWorkStatusText', () => {
  const text = (slotWork?: ITeamSlotWork) =>
    buildTeamWorkStatusText(slotWork, {
      processing: () => 'processing',
      processingWithQueued: (count) => `processing + ${count} queued`,
      runtimeStarting: () => 'runtime starting',
      runtimeFailed: () => 'runtime failed',
      removing: () => 'removing',
      sessionStopped: () => 'session stopped',
    });

  it('shows processing instead of queued for a freshly accepted single work item', () => {
    expect(text(work({ state: 'queued', queued_foreground_count: 1 }))).toBe('processing');
  });

  it('shows only additional queued work while a turn is already running', () => {
    expect(text(work({ state: 'running', queued_foreground_count: 1, active_turn_id: 'turn-1' }))).toBe(
      'processing + 1 queued'
    );
  });

  it('hides queued count while work has not started yet', () => {
    expect(text(work({ state: 'queued', queued_foreground_count: 2 }))).toBe('processing');
  });

  it('does not label paused queued work as processing', () => {
    expect(text(work({ state: 'paused', queued_background_count: 2 }))).toBeUndefined();
  });

  it('formats active turn activity phases (tool_running, quiet, waiting_user, stopping) and terminal states', () => {
    const nowMs = new Date(2026, 11, 27, 14, 20, 0).getTime();
    const autoStopAtMs = new Date(2026, 11, 27, 14, 30, 0).getTime();
    const formatters = {
      processing: () => 'processing',
      processingWithQueued: (count: number) => `processing + ${count} queued`,
      runtimeStarting: () => 'runtime starting',
      runtimeFailed: () => 'runtime failed',
      removing: () => 'removing',
      sessionStopped: () => 'session stopped',
      formatDuration: (secs: number) => `${secs}s`,
      formatClockTime: (ts: number) => {
        const d = new Date(ts);
        return `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`;
      },
      toolFallback: () => 'tool',
      toolRunning: (tool: string, duration: string) => `waiting ${tool} (${duration})`,
      toolRunningWithQueued: (tool: string, duration: string, count: number) =>
        `waiting ${tool} (${duration}), ${count} queued`,
      quiet: (duration: string) => `quiet ${duration}`,
      quietWithAutoStop: (duration: string, time: string) => `quiet ${duration}, auto-stop ${time}`,
      waitingUser: () => 'waiting user',
      waitingUserWithQueued: (count: number) => `waiting user, ${count} queued`,
      stopping: () => 'stopping…',
      turnEndedCancelled: () => 'turn stopped',
      turnEndedCancelledWithQueued: (count: number) => `turn stopped, ${count} paused`,
      turnEndedInterrupted: () => 'turn interrupted',
      turnEndedStalled: () => 'stalled check',
      turnEndedStalledPaused: () => 'stalled paused',
      turnEndedStalledDelivered: () => 'stalled delivered',
      turnEndedStalledDeliveredDeferredUnread: () => 'stalled delivered unread',
      turnEndedStalledDeliveredDeferredQueued: () => 'stalled delivered queued',
      turnEndedFailed: () => 'turn failed',
    };

    // tool_running with tool name, multi-tool count, and queued count
    expect(
      buildTeamWorkStatusText(
        work({
          state: 'running',
          active_turn_id: 't1',
          queued_foreground_count: 2,
          active_turn_activity: {
            phase: 'tool_running',
            tool_name: 'run_command',
            tool_count: 2,
            since_ms: nowMs - 95_000,
          },
        }),
        formatters,
        { nowMs }
      )
    ).toBe('waiting run_command (+1) (95s), 2 queued');

    // quiet with auto_stop_at_ms vs without auto_stop_at_ms
    expect(
      buildTeamWorkStatusText(
        work({
          state: 'running',
          active_turn_id: 't1',
          active_turn_activity: {
            phase: 'quiet',
            tool_count: 0,
            since_ms: nowMs - 200_000,
            auto_stop_at_ms: autoStopAtMs,
          },
        }),
        formatters,
        { nowMs }
      )
    ).toBe('quiet 200s, auto-stop 14:30');

    expect(
      buildTeamWorkStatusText(
        work({
          state: 'running',
          active_turn_id: 't1',
          active_turn_activity: {
            phase: 'quiet',
            tool_count: 0,
            since_ms: nowMs - 200_000,
            auto_stop_at_ms: null,
          },
        }),
        formatters,
        { nowMs }
      )
    ).toBe('quiet 200s');

    // waiting_user and stopping
    expect(
      buildTeamWorkStatusText(
        work({
          state: 'running',
          active_turn_id: 't1',
          active_turn_activity: { phase: 'waiting_user', tool_count: 0, since_ms: nowMs - 5_000 },
        }),
        formatters,
        { nowMs }
      )
    ).toBe('waiting user');

    expect(
      buildTeamWorkStatusText(
        work({
          state: 'running',
          active_turn_id: 't1',
          active_turn_activity: { phase: 'stopping', tool_count: 0, since_ms: nowMs - 2_000 },
        }),
        formatters,
        { nowMs }
      )
    ).toBe('stopping…');

    // Terminal states: completed is silent, cancelled is neutral, stalled distinguishes delivered/deferred/paused
    expect(
      buildTeamWorkStatusText(
        work({ state: 'idle', last_turn_end: { turn_id: 't1', cause: 'completed', at_ms: nowMs } }),
        formatters,
        { nowMs }
      )
    ).toBeUndefined();

    expect(
      buildTeamWorkStatusText(
        work({
          state: 'paused',
          queued_foreground_count: 1,
          last_turn_end: { turn_id: 't1', cause: 'user_cancelled', at_ms: nowMs },
        }),
        formatters,
        { nowMs }
      )
    ).toBe('turn stopped, 1 paused');

    expect(
      buildTeamWorkStatusText(
        work({
          state: 'idle',
          last_turn_end: { turn_id: 't1', cause: 'turn_stalled', at_ms: nowMs, reset_deferred: 'unread' },
        }),
        formatters,
        { nowMs, awaitingContextReset: true }
      )
    ).toBe('stalled delivered unread');

    expect(
      buildTeamWorkStatusText(
        work({
          state: 'paused',
          last_turn_end: { turn_id: 't1', cause: 'turn_stalled', at_ms: nowMs },
        }),
        formatters,
        { nowMs, awaitingContextReset: false }
      )
    ).toBe('stalled paused');

    // Non-paused queued work after delivered turn_stalled with reset_deferred=queued
    // keeps the stalled delivered warning visible until a new turn starts.
    expect(
      buildTeamWorkStatusText(
        work({
          state: 'queued',
          queued_background_count: 1,
          active_turn_id: null,
          last_turn_end: { turn_id: 't1', cause: 'turn_stalled', at_ms: nowMs, reset_deferred: 'queued' },
        }),
        formatters,
        { nowMs, awaitingContextReset: true }
      )
    ).toBe('stalled delivered queued');

    // Once the successor turn starts, status transitions back to active processing.
    expect(
      buildTeamWorkStatusText(
        work({
          state: 'starting',
          queued_background_count: 1,
          active_turn_id: null,
          last_turn_end: { turn_id: 't1', cause: 'turn_stalled', at_ms: nowMs, reset_deferred: 'queued' },
        }),
        formatters,
        { nowMs, awaitingContextReset: true }
      )
    ).toBe('processing + 1 queued');
  });

  it('formats lead active_turn_backlog prominently with count and wait minutes, yields to stopping, and stays silent for legacy payloads', () => {
    const nowMs = new Date(2026, 11, 31, 12, 30, 0).getTime();
    const formatters = {
      processing: () => 'processing',
      processingWithQueued: (count: number) => `processing + ${count} queued`,
      runtimeStarting: () => 'runtime starting',
      runtimeFailed: () => 'runtime failed',
      removing: () => 'removing',
      sessionStopped: () => 'session stopped',
      formatDuration: (secs: number) => `${secs}s`,
      toolFallback: () => 'tool',
      toolRunning: (tool: string, duration: string) => `waiting ${tool} (${duration})`,
      toolRunningWithQueued: (tool: string, duration: string, count: number) =>
        `waiting ${tool} (${duration}), ${count} queued`,
      waitingUser: () => 'waiting user',
      leadBacklog: (count: number, minutes: number) => `backlog ${count} queued (${minutes}m)`,
      stopping: () => 'stopping…',
    };

    // Lead with active_turn_backlog during tool_running -> shows backlog warning text
    expect(
      buildTeamWorkStatusText(
        work({
          role: 'lead',
          state: 'running',
          active_turn_id: 't-lead',
          queued_foreground_count: 2,
          active_turn_activity: {
            phase: 'tool_running',
            tool_name: 'run_command',
            tool_count: 1,
            since_ms: nowMs - 240_000,
          },
          active_turn_backlog: {
            oldest_queued_at_ms: nowMs - 195_000,
            count: 2,
          },
        }),
        formatters,
        { nowMs }
      )
    ).toBe('backlog 2 queued (3m)');

    // Stopping takes precedence over active_turn_backlog
    expect(
      buildTeamWorkStatusText(
        work({
          role: 'lead',
          state: 'running',
          active_turn_id: 't-lead',
          active_turn_activity: { phase: 'stopping', tool_count: 0, since_ms: nowMs - 1_000 },
          active_turn_backlog: { oldest_queued_at_ms: nowMs - 195_000, count: 2 },
        }),
        formatters,
        { nowMs }
      )
    ).toBe('stopping…');

    // Legacy payload omitting active_turn_backlog preserves original tool_running copy
    expect(
      buildTeamWorkStatusText(
        work({
          role: 'lead',
          state: 'running',
          active_turn_id: 't-lead',
          queued_foreground_count: 2,
          active_turn_activity: {
            phase: 'tool_running',
            tool_name: 'run_command',
            tool_count: 1,
            since_ms: nowMs - 240_000,
          },
        }),
        formatters,
        { nowMs }
      )
    ).toBe('waiting run_command (240s), 2 queued');
  });
});

describe('buildTeamStopHandler', () => {
  it.each([
    { turnA: 'turn-A', turnB: 'turn-B', runB: 'run-B' },
    { turnA: 'turn-A', turnB: 'turn-B', runB: 'run-1' },
    { turnA: null, turnB: null, runB: 'run-B' },
  ])('stops a successor once while the previous stop is pending ($turnB, $runB)', async ({ turnA, turnB, runB }) => {
    let release!: () => void;
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    const pauseSlotWork = vi.fn(() => pending);
    const inFlightKeysRef = { current: new Set<string>() };
    const stop = (turnId: string | null, runId: string) => {
      const runView = view(work({ state: 'running', active_turn_id: turnId, team_run_id: runId }));
      runView.activeRun!.team_run_id = runId;
      return buildTeamStopHandler({
        team_id: 'team-1',
        slot_id: 'lead',
        conversation_id: 'conv-lead',
        runView,
        pauseSlotWork,
        inFlightKeysRef,
      })();
    };

    const first = stop(turnA, 'run-1');
    const second = stop(turnB, runB);
    const repeats = [stop(turnA, 'run-1'), stop(turnB, runB)];
    expect(pauseSlotWork).toHaveBeenCalledTimes(2);
    expect(pauseSlotWork).toHaveBeenNthCalledWith(1, expect.objectContaining({ team_run_id: 'run-1' }));
    expect(pauseSlotWork).toHaveBeenNthCalledWith(2, expect.objectContaining({ team_run_id: runB }));

    release();
    await Promise.all([first, second, ...repeats]);
    await stop(turnB, runB);
    expect(pauseSlotWork).toHaveBeenCalledTimes(3);
  });

  it('deduplicates runless turns independently within one handler without a shared ref', async () => {
    const slotWork = work({ state: 'running', active_turn_id: 'turn-A', team_run_id: null });
    const stopConversationTurn = vi.fn(async () => {});
    const stop = buildTeamStopHandler({
      team_id: 'team-1',
      slot_id: 'lead',
      conversation_id: 'conv-lead',
      runView: { ...view(slotWork), activeRun: undefined },
      pauseSlotWork: vi.fn(),
      stopConversationTurn,
    });

    const first = [stop(), stop()];
    slotWork.active_turn_id = 'turn-B';
    await Promise.all([...first, stop(), stop()]);
    expect(stopConversationTurn.mock.calls).toEqual([
      [{ conversation_id: 'conv-lead', turn_id: 'turn-A' }],
      [{ conversation_id: 'conv-lead', turn_id: 'turn-B' }],
    ]);
  });

  it('uses authoritative state and queued counts rather than child events', async () => {
    const slotWork = work({ state: 'queued', queued_background_count: 2 });
    const pauseSlotWork = vi.fn(async () => {});
    const handler = buildTeamStopHandler({
      team_id: 'team-1',
      slot_id: 'lead',
      runView: view(slotWork),
      pauseSlotWork,
    });

    await handler();

    expect(pauseSlotWork).toHaveBeenCalledWith({
      team_id: 'team-1',
      team_run_id: 'run-1',
      slot_id: 'lead',
      reason: 'user_stop',
    });
  });

  it('converges locally before reconciling after a successful stop', async () => {
    const pauseSlotWork = vi.fn(async () => {});
    const onStopSucceeded = vi.fn();
    const onRunStateStale = vi.fn(async () => 'applied' as const);
    const handler = buildTeamStopHandler({
      team_id: 'team-1',
      slot_id: 'lead',
      runView: view(work({ state: 'running', active_turn_id: 'turn-1' })),
      pauseSlotWork,
      onStopSucceeded,
      onRunStateStale,
    });

    await handler();

    expect(onStopSucceeded).toHaveBeenCalledWith({
      slotId: 'lead',
      turnId: 'turn-1',
      teamRunId: 'run-1',
    });
    expect(onRunStateStale).toHaveBeenCalledOnce();
  });

  it('reuses conversation.stop when there is no activeRun but the slot has an active_turn_id', async () => {
    const pauseSlotWork = vi.fn(async () => {});
    const stopConversationTurn = vi.fn(async () => ({ runtime: {} }));
    const onStopSucceeded = vi.fn();
    const onRunStateStale = vi.fn(async () => 'applied' as const);
    const runlessView: TeamRunViewState = {
      activeRun: undefined,
      childTurnsBySlot: {},
      slotWorkBySlot: {
        lead: work({ state: 'running', active_turn_id: 'turn-runless', team_run_id: null }),
      },
      sessionStopped: false,
    };
    const handler = buildTeamStopHandler({
      team_id: 'team-1',
      slot_id: 'lead',
      conversation_id: 'conv-lead',
      runView: runlessView,
      pauseSlotWork,
      stopConversationTurn,
      onStopSucceeded,
      onRunStateStale,
    });

    await handler();

    expect(pauseSlotWork).not.toHaveBeenCalled();
    expect(stopConversationTurn).toHaveBeenCalledWith({
      conversation_id: 'conv-lead',
      turn_id: 'turn-runless',
    });
    expect(onStopSucceeded).toHaveBeenCalledWith({
      slotId: 'lead',
      turnId: 'turn-runless',
      teamRunId: null,
    });
    expect(onRunStateStale).toHaveBeenCalledOnce();
  });

  it('reconciles first on stale run pause error and degrades once to conversation.stop only when the same turn is still active without a replacement run', async () => {
    const staleError = new BackendHttpError({
      method: 'POST',
      path: '/api/teams/team-1/runs/run-1/agents/lead/pause',
      status: 400,
      body: { code: 'BAD_REQUEST', error: 'team run run-1 is not active' },
    });
    const pauseSlotWork = vi.fn(async () => {
      throw staleError;
    });
    const stopConversationTurn = vi.fn(async () => ({ runtime: {} }));
    const onStopSucceeded = vi.fn();
    const onStopFailed = vi.fn();
    const onRunStateStale = vi.fn(async () => 'applied' as const);
    const latestRunView: TeamRunViewState = {
      activeRun: undefined,
      childTurnsBySlot: {},
      slotWorkBySlot: {
        lead: work({ state: 'running', active_turn_id: 'turn-1', team_run_id: null }),
      },
      sessionStopped: false,
    };

    const handler = buildTeamStopHandler({
      team_id: 'team-1',
      slot_id: 'lead',
      conversation_id: 'conv-lead',
      runView: view(work({ state: 'running', active_turn_id: 'turn-1' })),
      pauseSlotWork,
      stopConversationTurn,
      onStopSucceeded,
      onStopFailed,
      onRunStateStale,
      getLatestRunView: () => latestRunView,
    });

    await handler();

    expect(pauseSlotWork).toHaveBeenCalledOnce();
    expect(onRunStateStale).toHaveBeenCalledTimes(2);
    expect(stopConversationTurn).toHaveBeenCalledOnce();
    expect(stopConversationTurn).toHaveBeenCalledWith({
      conversation_id: 'conv-lead',
      turn_id: 'turn-1',
    });
    expect(onStopSucceeded).toHaveBeenCalledWith({
      slotId: 'lead',
      turnId: 'turn-1',
      teamRunId: null,
    });
    expect(onStopFailed).not.toHaveBeenCalled();
  });

  it('never cancels a replacement turn B after stale run pause reconcile', async () => {
    const staleError = new BackendHttpError({
      method: 'POST',
      path: '/api/teams/team-1/runs/run-1/agents/lead/pause',
      status: 400,
      body: { code: 'BAD_REQUEST', error: 'team run run-1 is not active' },
    });
    const pauseSlotWork = vi.fn(async () => {
      throw staleError;
    });
    const stopConversationTurn = vi.fn(async () => ({ runtime: {} }));
    const onStopSucceeded = vi.fn();
    const onStopFailed = vi.fn();
    const onRunStateStale = vi.fn(async () => 'applied' as const);
    const replacementTurnView: TeamRunViewState = {
      activeRun: undefined,
      childTurnsBySlot: {},
      slotWorkBySlot: {
        lead: work({ state: 'running', active_turn_id: 'turn-B', team_run_id: null }),
      },
      sessionStopped: false,
    };

    const handler = buildTeamStopHandler({
      team_id: 'team-1',
      slot_id: 'lead',
      conversation_id: 'conv-lead',
      runView: view(work({ state: 'running', active_turn_id: 'turn-A' })),
      pauseSlotWork,
      stopConversationTurn,
      onStopSucceeded,
      onStopFailed,
      onRunStateStale,
      getLatestRunView: () => replacementTurnView,
    });

    await handler();

    expect(onRunStateStale).toHaveBeenCalledOnce();
    expect(stopConversationTurn).not.toHaveBeenCalled();
    expect(onStopSucceeded).not.toHaveBeenCalled();
    expect(onStopFailed).not.toHaveBeenCalled();
  });

  it('never degrades to conversation.stop when reconcile returns superseded', async () => {
    const staleError = new BackendHttpError({
      method: 'POST',
      path: '/api/teams/team-1/runs/run-1/agents/lead/pause',
      status: 400,
      body: { code: 'BAD_REQUEST', error: 'team run run-1 is not active' },
    });
    const pauseSlotWork = vi.fn(async () => {
      throw staleError;
    });
    const stopConversationTurn = vi.fn(async () => ({ runtime: {} }));
    const onStopSucceeded = vi.fn();
    const onStopFailed = vi.fn();
    const onRunStateStale = vi.fn(async () => 'superseded' as const);
    const sameTurnView: TeamRunViewState = {
      activeRun: undefined,
      childTurnsBySlot: {},
      slotWorkBySlot: {
        lead: work({ state: 'running', active_turn_id: 'turn-A', team_run_id: null }),
      },
      sessionStopped: false,
    };

    const handler = buildTeamStopHandler({
      team_id: 'team-1',
      slot_id: 'lead',
      conversation_id: 'conv-lead',
      runView: view(work({ state: 'running', active_turn_id: 'turn-A' })),
      pauseSlotWork,
      stopConversationTurn,
      onStopSucceeded,
      onStopFailed,
      onRunStateStale,
      getLatestRunView: () => sameTurnView,
    });

    await handler();

    expect(onRunStateStale).toHaveBeenCalledOnce();
    expect(stopConversationTurn).not.toHaveBeenCalled();
    expect(onStopSucceeded).not.toHaveBeenCalled();
    expect(onStopFailed).not.toHaveBeenCalled();
  });

  it('never degrades to conversation.stop when a replacement activeRun is present after reconcile', async () => {
    const staleError = new BackendHttpError({
      method: 'POST',
      path: '/api/teams/team-1/runs/run-1/agents/lead/pause',
      status: 400,
      body: { code: 'BAD_REQUEST', error: 'team run run-1 is not active' },
    });
    const pauseSlotWork = vi.fn(async () => {
      throw staleError;
    });
    const stopConversationTurn = vi.fn(async () => ({ runtime: {} }));
    const onStopSucceeded = vi.fn();
    const onRunStateStale = vi.fn(async () => 'applied' as const);
    const replacementRunView: TeamRunViewState = {
      activeRun: {
        ...view().activeRun!,
        team_run_id: 'run-2',
      },
      childTurnsBySlot: {},
      slotWorkBySlot: {
        lead: work({ state: 'running', active_turn_id: 'turn-A', team_run_id: 'run-2' }),
      },
      sessionStopped: false,
    };

    const handler = buildTeamStopHandler({
      team_id: 'team-1',
      slot_id: 'lead',
      conversation_id: 'conv-lead',
      runView: view(work({ state: 'running', active_turn_id: 'turn-A', team_run_id: 'run-1' })),
      pauseSlotWork,
      stopConversationTurn,
      onStopSucceeded,
      onRunStateStale,
      getLatestRunView: () => replacementRunView,
    });

    await handler();

    expect(onRunStateStale).toHaveBeenCalledOnce();
    expect(stopConversationTurn).not.toHaveBeenCalled();
    expect(onStopSucceeded).not.toHaveBeenCalled();
  });

  it('never degrades to conversation.stop when clicked on queued work with no turn_id', async () => {
    const staleError = new BackendHttpError({
      method: 'POST',
      path: '/api/teams/team-1/runs/run-1/agents/lead/pause',
      status: 400,
      body: { code: 'BAD_REQUEST', error: 'no active team run to pause' },
    });
    const pauseSlotWork = vi.fn(async () => {
      throw staleError;
    });
    const stopConversationTurn = vi.fn(async () => ({ runtime: {} }));
    const onRunStateStale = vi.fn(async () => 'applied' as const);
    const startedLaterView: TeamRunViewState = {
      activeRun: undefined,
      childTurnsBySlot: {},
      slotWorkBySlot: {
        lead: work({ state: 'running', active_turn_id: 'turn-new', team_run_id: null }),
      },
      sessionStopped: false,
    };

    const handler = buildTeamStopHandler({
      team_id: 'team-1',
      slot_id: 'lead',
      conversation_id: 'conv-lead',
      runView: view(work({ state: 'queued', queued_background_count: 1, active_turn_id: null })),
      pauseSlotWork,
      stopConversationTurn,
      onRunStateStale,
      getLatestRunView: () => startedLaterView,
    });

    await handler();

    expect(onRunStateStale).toHaveBeenCalledOnce();
    expect(stopConversationTurn).not.toHaveBeenCalled();
  });

  it('does not call conversation.stop after stale-run reconcile when the turn has already ended', async () => {
    const staleError = new BackendHttpError({
      method: 'POST',
      path: '/api/teams/team-1/runs/run-1/agents/lead/pause',
      status: 400,
      body: { code: 'BAD_REQUEST', error: 'no active team run to pause' },
    });
    const pauseSlotWork = vi.fn(async () => {
      throw staleError;
    });
    const stopConversationTurn = vi.fn(async () => ({ runtime: {} }));
    const onStopFailed = vi.fn();
    const onRunStateStale = vi.fn(async () => 'applied' as const);
    const endedRunView: TeamRunViewState = {
      activeRun: undefined,
      childTurnsBySlot: {},
      slotWorkBySlot: {
        lead: work({ state: 'idle', active_turn_id: null, team_run_id: null }),
      },
      sessionStopped: false,
    };

    const handler = buildTeamStopHandler({
      team_id: 'team-1',
      slot_id: 'lead',
      conversation_id: 'conv-lead',
      runView: view(work({ state: 'running', active_turn_id: 'turn-1' })),
      pauseSlotWork,
      stopConversationTurn,
      onStopFailed,
      onRunStateStale,
      getLatestRunView: () => endedRunView,
    });

    await handler();

    expect(onRunStateStale).toHaveBeenCalledOnce();
    expect(stopConversationTurn).not.toHaveBeenCalled();
    expect(onStopFailed).not.toHaveBeenCalled();
  });

  it('ignores stop attempts while already in stopping phase', async () => {
    const pauseSlotWork = vi.fn(async () => {});
    const stopConversationTurn = vi.fn(async () => {});
    const handler = buildTeamStopHandler({
      team_id: 'team-1',
      slot_id: 'lead',
      conversation_id: 'conv-lead',
      runView: view(
        work({
          state: 'running',
          active_turn_id: 'turn-1',
          active_turn_activity: { phase: 'stopping', tool_count: 0, since_ms: 1_000 },
        })
      ),
      pauseSlotWork,
      stopConversationTurn,
    });

    await handler();

    expect(pauseSlotWork).not.toHaveBeenCalled();
    expect(stopConversationTurn).not.toHaveBeenCalled();
  });
});

describe('buildTeamRetryStartHandler', () => {
  it('invokes the directed per-member attach route (not warmupSession)', async () => {
    const invoke = vi.mocked(ipcBridge.team.attachAgent.invoke);
    invoke.mockClear();
    await buildTeamRetryStartHandler({ team_id: 't1', slot_id: 's2' })();
    expect(invoke).toHaveBeenCalledWith({ team_id: 't1', slot_id: 's2' });
  });
});
