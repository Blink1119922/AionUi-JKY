import { act, renderHook, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type {
  ITeamAgentStatusEvent,
  ITeamChildTurnEvent,
  ITeamRunAck,
  ITeamRunEvent,
  ITeamSessionStatusChangedEvent,
  ITeamSlotWork,
  ITeamSlotWorkChangedEvent,
} from '@/common/types/team/teamTypes';
import { useTeamRunView } from '@/renderer/pages/team/hooks/useTeamRunView';
import {
  buildTeamSendRuntime,
  buildTeamStopHandler,
  getActiveTurnBacklog,
} from '@/renderer/pages/team/components/teamSendRuntime';
import { registerTeamBacklogObserver } from '@/renderer/pages/team/utils/teamBacklogNotificationCore';

type TeamRunHandler = (event: ITeamRunEvent) => void;
type ChildTurnHandler = (event: ITeamChildTurnEvent) => void;
type SessionStatusHandler = (event: ITeamSessionStatusChangedEvent) => void;
type AgentStatusHandler = (event: ITeamAgentStatusEvent) => void;

const teamEventMocks = vi.hoisted(() => {
  const handlers: Record<string, unknown> = {};
  const makeOn = (name: string) =>
    vi.fn((handler: unknown) => {
      handlers[name] = handler;
      return vi.fn();
    });
  return {
    handlers,
    invoke: { getRunState: vi.fn() },
    on: {
      runAccepted: makeOn('runAccepted'),
      runStarted: makeOn('runStarted'),
      runUpdated: makeOn('runUpdated'),
      runCompleted: makeOn('runCompleted'),
      runCancelled: makeOn('runCancelled'),
      runFailed: makeOn('runFailed'),
      childTurnStarted: makeOn('childTurnStarted'),
      childTurnCompleted: makeOn('childTurnCompleted'),
      childTurnCancelled: makeOn('childTurnCancelled'),
      listChanged: makeOn('listChanged'),
      sessionChanged: makeOn('sessionChanged'),
      agentSpawned: makeOn('agentSpawned'),
      agentRemoved: makeOn('agentRemoved'),
      agentRenamed: makeOn('agentRenamed'),
      agentStatusChanged: makeOn('agentStatusChanged'),
      sessionStatusChanged: makeOn('sessionStatusChanged'),
      slotWorkChanged: makeOn('slotWorkChanged'),
      reconnected: makeOn('reconnected'),
    },
  };
});

vi.mock('@/common', () => ({
  ipcBridge: {
    team: {
      getRunState: { invoke: teamEventMocks.invoke.getRunState },
      ...Object.fromEntries(
        Object.entries(teamEventMocks.on)
          .filter(([name]) => name !== 'reconnected')
          .map(([name, on]) => [name, { on }])
      ),
    },
    realtime: { reconnected: { on: teamEventMocks.on.reconnected } },
  },
}));

const slotWork = (slot_id: string, overrides: Partial<ITeamSlotWork> = {}): ITeamSlotWork => ({
  slot_id,
  role: slot_id === 'lead' ? 'lead' : 'teammate',
  state: 'queued',
  queued_foreground_count: 0,
  queued_background_count: 1,
  active_turn_id: null,
  active_turn_started_at_ms: null,
  active_turn_elapsed_ms: null,
  active_turn_slow: null,
  active_turn_slow_threshold_ms: null,
  blocked_reason: null,
  team_run_id: null,
  ...overrides,
});

const runEvent = (overrides: Partial<ITeamRunEvent> = {}): ITeamRunEvent => ({
  team_id: 'team-1',
  team_run_id: 'run-1',
  source: 'user_message',
  has_user_intervention: false,
  target_slot_id: 'lead',
  target_role: 'lead',
  status: 'running',
  queued_intent_count: 1,
  starting_batch_count: 0,
  running_batch_count: 1,
  active_enqueue_lease_count: 0,
  slot_work: [slotWork('lead', { state: 'running', team_run_id: 'run-1' })],
  ...overrides,
});

describe('useTeamRunView', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    teamEventMocks.invoke.getRunState.mockResolvedValue({
      session_generation: null,
      active_run: null,
      slot_work: [],
    });
    for (const key of Object.keys(teamEventMocks.handlers)) delete teamEventMocks.handlers[key];
  });

  it('ack_applies_the_exact_core_run_snapshot', () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const run = runEvent({
      has_user_intervention: true,
      queued_intent_count: 3,
      slot_work: [slotWork('lead', { queued_foreground_count: 2, team_run_id: 'run-1' })],
    });
    const ack: ITeamRunAck = { enqueue_status: 'queued', message_id: 'message-1', run };

    act(() => result.current.applyAck(ack));

    expect(result.current.state.activeRun).toEqual(run);
    expect(result.current.state.slotWorkBySlot).toEqual({ lead: run.slot_work[0] });
  });

  it('terminal_event_clears_only_active_run_and_keeps_global_slot_work', () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const pausedLead = slotWork('lead', { state: 'paused', queued_background_count: 1 });
    const runUpdated = teamEventMocks.handlers.runUpdated as TeamRunHandler;
    const terminalWork = slotWork('worker', { queued_background_count: 2 });
    const runCompleted = teamEventMocks.handlers.runCompleted as TeamRunHandler;

    act(() => runUpdated(runEvent({ slot_work: [pausedLead] })));
    act(() => runCompleted(runEvent({ status: 'completed', slot_work: [terminalWork] })));

    expect(result.current.state.activeRun).toBeUndefined();
    expect(result.current.state.slotWorkBySlot).toEqual({ lead: pausedLead, worker: terminalWork });
  });

  it('keeps_a_paused_teammate_when_a_lead_run_event_contains_only_lead_work', () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const runUpdated = teamEventMocks.handlers.runUpdated as TeamRunHandler;
    const pausedWorker = slotWork('worker', { state: 'paused', queued_background_count: 2 });

    act(() =>
      runUpdated(
        runEvent({
          slot_work: [pausedWorker],
          target_slot_id: 'worker',
          target_role: 'teammate',
        })
      )
    );
    act(() => runUpdated(runEvent({ team_run_id: 'run-2', slot_work: [slotWork('lead', { state: 'running' })] })));

    expect(result.current.state.slotWorkBySlot.worker).toEqual(pausedWorker);
  });

  it('child_events_do_not_invent_slot_work_counts', () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const work = slotWork('worker', { queued_background_count: 4 });
    const runUpdated = teamEventMocks.handlers.runUpdated as TeamRunHandler;
    const childStarted = teamEventMocks.handlers.childTurnStarted as ChildTurnHandler;
    const childCompleted = teamEventMocks.handlers.childTurnCompleted as ChildTurnHandler;
    const child: ITeamChildTurnEvent = {
      team_id: 'team-1',
      team_run_id: 'run-1',
      slot_id: 'worker',
      role: 'teammate',
      conversation_id: 'conv-worker',
      turn_id: 'turn-worker',
      status: 'running',
    };

    act(() => runUpdated(runEvent({ slot_work: [work] })));
    act(() => childStarted(child));
    expect(result.current.state.slotWorkBySlot.worker).toEqual(work);
    act(() => childCompleted({ ...child, status: 'completed' }));
    expect(result.current.state.slotWorkBySlot.worker).toEqual(work);
  });

  it('reconnect_replaces_all_slot_work_from_snapshot', async () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const runUpdated = teamEventMocks.handlers.runUpdated as TeamRunHandler;
    act(() => runUpdated(runEvent({ slot_work: [slotWork('lead')] })));
    const replacement = slotWork('worker', { state: 'blocked', blocked_reason: 'runtime_starting' });
    teamEventMocks.invoke.getRunState.mockResolvedValue({
      session_generation: 'generation-2',
      active_run: null,
      slot_work: [replacement],
    });

    await act(async () => {
      (teamEventMocks.handlers.reconnected as () => void)();
    });

    await waitFor(() => expect(result.current.state.slotWorkBySlot).toEqual({ worker: replacement }));
    expect(result.current.state.activeRun).toBeUndefined();
  });

  it('background_slot_work_is_kept_without_an_active_run', async () => {
    const background = slotWork('worker', { queued_background_count: 2 });
    teamEventMocks.invoke.getRunState.mockResolvedValue({
      session_generation: 'generation-1',
      active_run: null,
      slot_work: [background],
    });

    const { result } = renderHook(() => useTeamRunView('team-1'));

    await waitFor(() => expect(result.current.state.slotWorkBySlot.worker).toEqual(background));
    expect(result.current.state.activeRun).toBeUndefined();
  });

  it('full_snapshot_restores_a_paused_teammate_with_its_retained_queue', async () => {
    const pausedWorker = slotWork('worker', { state: 'paused', queued_background_count: 2 });
    teamEventMocks.invoke.getRunState.mockResolvedValue({
      session_generation: 'generation-1',
      active_run: null,
      slot_work: [pausedWorker],
    });

    const { result } = renderHook(() => useTeamRunView('team-1'));

    await waitFor(() => expect(result.current.state.slotWorkBySlot.worker).toEqual(pausedWorker));
    expect(result.current.state.activeRun).toBeUndefined();
  });

  it('treats omitted slot work in a new team snapshot as empty', async () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const runUpdated = teamEventMocks.handlers.runUpdated as TeamRunHandler;
    act(() => runUpdated(runEvent({ slot_work: [slotWork('lead')] })));
    teamEventMocks.invoke.getRunState.mockResolvedValue({ active_run: null });

    await act(async () => {
      expect(await result.current.reconcile('new-team')).toBe('applied');
    });

    expect(result.current.state.slotWorkBySlot).toEqual({});
    expect(result.current.state.activeRun).toBeUndefined();
  });

  it('slot_work_changed_clears_an_orphaned_running_slot_without_an_active_run', () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const runCompleted = teamEventMocks.handlers.runCompleted as TeamRunHandler;
    // A run completes while the leader is mid run-less trailing work, so the
    // terminal snapshot shows the leader still running and there is no active run
    // — the stuck-spinner condition.
    act(() =>
      runCompleted(
        runEvent({
          status: 'completed',
          slot_work: [
            slotWork('lead', { state: 'running', active_turn_id: 'turn-1', active_turn_started_at_ms: 1000 }),
          ],
        })
      )
    );
    expect(result.current.state.activeRun).toBeUndefined();
    expect(result.current.state.slotWorkBySlot.lead?.state).toBe('running');

    // The run-less batch finishes: a per-slot event flips the leader to idle.
    const slotWorkChanged = teamEventMocks.handlers.slotWorkChanged as (event: ITeamSlotWorkChangedEvent) => void;
    act(() => slotWorkChanged({ team_id: 'team-1', slot_work: slotWork('lead', { state: 'idle' }) }));

    expect(result.current.state.slotWorkBySlot.lead?.state).toBe('idle');
    expect(result.current.state.slotWorkBySlot.lead?.active_turn_id).toBeNull();
  });

  it('slot_work_changed_merges_one_slot_and_ignores_other_teams', () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const runUpdated = teamEventMocks.handlers.runUpdated as TeamRunHandler;
    act(() =>
      runUpdated(
        runEvent({
          slot_work: [slotWork('lead', { state: 'running' }), slotWork('worker', { state: 'running' })],
        })
      )
    );
    const slotWorkChanged = teamEventMocks.handlers.slotWorkChanged as (event: ITeamSlotWorkChangedEvent) => void;

    // Other-team events are ignored.
    act(() => slotWorkChanged({ team_id: 'other-team', slot_work: slotWork('lead', { state: 'idle' }) }));
    expect(result.current.state.slotWorkBySlot.lead?.state).toBe('running');

    // Updating one slot leaves the others untouched.
    act(() => slotWorkChanged({ team_id: 'team-1', slot_work: slotWork('worker', { state: 'idle' }) }));
    expect(result.current.state.slotWorkBySlot.worker?.state).toBe('idle');
    expect(result.current.state.slotWorkBySlot.lead?.state).toBe('running');
  });

  it('does_not_let_an_older_reconcile_overwrite_newer_idle_slot_work', async () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    await waitFor(() => expect(teamEventMocks.invoke.getRunState).toHaveBeenCalled());

    type Snapshot = {
      session_generation: string | null;
      active_run: ITeamRunEvent | null;
      slot_work: ITeamSlotWork[];
    };
    let resolveSnapshot!: (snapshot: Snapshot) => void;
    const pendingSnapshot = new Promise<Snapshot>((resolve) => {
      resolveSnapshot = resolve;
    });
    const idleWork = slotWork('lead', { state: 'idle', queued_background_count: 0 });
    teamEventMocks.invoke.getRunState.mockReturnValueOnce(pendingSnapshot).mockResolvedValueOnce({
      session_generation: 'generation-1',
      active_run: null,
      slot_work: [idleWork],
    });

    const reconcilePromise = result.current.reconcile('stale-snapshot');
    const slotWorkChanged = teamEventMocks.handlers.slotWorkChanged as (event: ITeamSlotWorkChangedEvent) => void;
    act(() =>
      slotWorkChanged({
        team_id: 'team-1',
        slot_work: slotWork('lead', { state: 'idle', queued_background_count: 0 }),
      })
    );

    await act(async () => {
      resolveSnapshot({
        session_generation: 'generation-1',
        active_run: runEvent(),
        slot_work: [slotWork('lead', { state: 'running', active_turn_id: 'turn-stale' })],
      });
      await reconcilePromise;
    });

    expect(await reconcilePromise).toBe('applied');
    expect(result.current.state.slotWorkBySlot.lead).toEqual(idleWork);
    expect(result.current.state.activeRun).toBeUndefined();
  });

  it('retries_a_snapshot_once_when_a_live_event_supersedes_the_first_request', async () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    await waitFor(() => expect(teamEventMocks.invoke.getRunState).toHaveBeenCalled());
    let resolveFirst!: (snapshot: {
      session_generation: string | null;
      active_run: ITeamRunEvent | null;
      slot_work: ITeamSlotWork[];
    }) => void;
    const first = new Promise<{
      session_generation: string | null;
      active_run: ITeamRunEvent | null;
      slot_work: ITeamSlotWork[];
    }>((resolve) => {
      resolveFirst = resolve;
    });
    const authoritative = slotWork('worker', { state: 'paused', queued_background_count: 2 });
    teamEventMocks.invoke.getRunState.mockReturnValueOnce(first).mockResolvedValueOnce({
      session_generation: 'generation-1',
      active_run: null,
      slot_work: [authoritative],
    });

    const reconcilePromise = result.current.reconcile('superseded-once');
    const slotWorkChanged = teamEventMocks.handlers.slotWorkChanged as (event: ITeamSlotWorkChangedEvent) => void;
    act(() => slotWorkChanged({ team_id: 'team-1', slot_work: slotWork('lead', { state: 'idle' }) }));
    await act(async () => {
      resolveFirst({
        session_generation: 'generation-1',
        active_run: runEvent(),
        slot_work: [slotWork('lead', { state: 'running' })],
      });
      expect(await reconcilePromise).toBe('applied');
    });

    expect(result.current.state.slotWorkBySlot).toEqual({ worker: authoritative });
  });

  it('treats_omitted_slot_work_in_a_full_snapshot_as_empty', async () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const runUpdated = teamEventMocks.handlers.runUpdated as TeamRunHandler;
    act(() => runUpdated(runEvent({ slot_work: [slotWork('lead')] })));
    teamEventMocks.invoke.getRunState.mockResolvedValueOnce({ active_run: null });

    await act(async () => {
      expect(await result.current.reconcile('omitted-slot-work')).toBe('applied');
    });

    expect(result.current.state.slotWorkBySlot).toEqual({});
  });

  it('marks_local_pause_as_stopping_without_optimistically_clearing_active_turn_metadata', async () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    await waitFor(() => expect(teamEventMocks.invoke.getRunState).toHaveBeenCalled());
    const runUpdated = teamEventMocks.handlers.runUpdated as TeamRunHandler;
    const slotWorkChanged = teamEventMocks.handlers.slotWorkChanged as (event: ITeamSlotWorkChangedEvent) => void;
    act(() =>
      runUpdated(
        runEvent({
          slot_work: [
            slotWork('worker', {
              state: 'running',
              active_turn_id: 'turn-worker',
              active_turn_started_at_ms: 1_000,
              active_turn_activity: {
                phase: 'tool_running',
                tool_name: 'run_command',
                tool_count: 1,
                since_ms: 1_000,
              },
            }),
          ],
        })
      )
    );

    act(() =>
      result.current.applyLocalPause({
        slotId: 'worker',
        turnId: 'turn-worker',
        teamRunId: 'run-1',
      })
    );

    expect(result.current.state.slotWorkBySlot.worker?.state).toBe('running');
    expect(result.current.state.slotWorkBySlot.worker?.active_turn_id).toBe('turn-worker');
    expect(result.current.state.slotWorkBySlot.worker?.active_turn_started_at_ms).toBe(1_000);
    expect(result.current.state.slotWorkBySlot.worker?.active_turn_activity?.phase).toBe('stopping');

    // Legacy backend or pre-stop snapshot for the same active_turn_id without active_turn_activity preserves local stopping.
    act(() =>
      slotWorkChanged({
        team_id: 'team-1',
        slot_work: slotWork('worker', {
          state: 'running',
          active_turn_id: 'turn-worker',
          active_turn_started_at_ms: 1_000,
        }),
      })
    );
    expect(result.current.state.slotWorkBySlot.worker?.active_turn_activity?.phase).toBe('stopping');

    // Authoritative terminal slotWorkChanged clears active_turn_id and surfaces last_turn_end.
    act(() =>
      slotWorkChanged({
        team_id: 'team-1',
        slot_work: slotWork('worker', {
          state: 'paused',
          active_turn_id: null,
          active_turn_started_at_ms: null,
          active_turn_activity: null,
          last_turn_end: { turn_id: 'turn-worker', cause: 'user_cancelled', at_ms: 5_000 },
        }),
      })
    );
    expect(result.current.state.slotWorkBySlot.worker?.state).toBe('paused');
    expect(result.current.state.slotWorkBySlot.worker?.active_turn_id).toBeNull();
    expect(result.current.state.slotWorkBySlot.worker?.active_turn_activity).toBeNull();
    expect(result.current.state.slotWorkBySlot.worker?.last_turn_end).toEqual({
      turn_id: 'turn-worker',
      cause: 'user_cancelled',
      at_ms: 5_000,
    });
  });

  it('discards_late_stop_ack_when_a_successor_turn_has_started_and_keeps_stop_enabled_after_reconnect', async () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    await waitFor(() => expect(teamEventMocks.invoke.getRunState).toHaveBeenCalled());
    const slotWorkChanged = teamEventMocks.handlers.slotWorkChanged as (event: ITeamSlotWorkChangedEvent) => void;
    const reconnected = teamEventMocks.handlers.reconnected as () => void;

    // Run-less turn A is running.
    act(() =>
      slotWorkChanged({
        team_id: 'team-1',
        slot_work: slotWork('worker', {
          state: 'running',
          active_turn_id: 'turn-A',
          active_turn_started_at_ms: 1_000,
          team_run_id: null,
        }),
      })
    );

    let resolveStopA!: () => void;
    const stopConversationTurn = vi.fn(
      () =>
        new Promise<{ runtime: Record<string, unknown> }>((resolve) => {
          resolveStopA = () => resolve({ runtime: {} });
        })
    );
    const stopAHandler = buildTeamStopHandler({
      team_id: 'team-1',
      slot_id: 'worker',
      conversation_id: 'conv-worker',
      runView: result.current.state,
      pauseSlotWork: vi.fn(async () => {}),
      stopConversationTurn,
      onStopSucceeded: result.current.applyLocalPause,
      onRunStateStale: () => result.current.reconcile('stop-a'),
      getLatestRunView: result.current.getLatestState,
    });

    // Click stop on A while request stays in flight.
    const stopPromise = stopAHandler();
    expect(stopConversationTurn).toHaveBeenCalledWith({
      conversation_id: 'conv-worker',
      turn_id: 'turn-A',
    });

    // Before A's stop ack returns, successor turn B starts.
    const turnBWork = slotWork('worker', {
      state: 'running',
      active_turn_id: 'turn-B',
      active_turn_started_at_ms: 2_000,
      team_run_id: null,
    });
    act(() => slotWorkChanged({ team_id: 'team-1', slot_work: turnBWork }));

    // Server returns B running on reconcile / reconnect.
    teamEventMocks.invoke.getRunState.mockResolvedValue({
      session_generation: 'generation-2',
      active_run: null,
      slot_work: [turnBWork],
    });

    // Late stop ack for A resolves now.
    await act(async () => {
      resolveStopA();
      await stopPromise;
    });

    // Reconnect and fetch authoritative snapshot showing B running.
    await act(async () => {
      reconnected();
    });
    await waitFor(() => expect(result.current.state.slotWorkBySlot.worker?.active_turn_id).toBe('turn-B'));

    expect(result.current.state.slotWorkBySlot.worker?.active_turn_activity).toBeUndefined();
    const runtime = buildTeamSendRuntime({ slot_id: 'worker', runView: result.current.state });
    expect(runtime.loading).toBe(true);
    expect(runtime.stopDisabled).toBe(false);
  });

  it('matches_queued_local_pause_without_turn_id_by_team_run_id_and_rejects_new_turns_or_runs', async () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    await waitFor(() => expect(teamEventMocks.invoke.getRunState).toHaveBeenCalled());
    const runStarted = teamEventMocks.handlers.runStarted as TeamRunHandler;
    const slotWorkChanged = teamEventMocks.handlers.slotWorkChanged as (event: ITeamSlotWorkChangedEvent) => void;

    act(() =>
      runStarted(
        runEvent({
          team_run_id: 'run-1',
          status: 'running',
          slot_work: [slotWork('worker', { state: 'queued', active_turn_id: null, team_run_id: 'run-1' })],
        })
      )
    );

    // Late ack from another run is discarded.
    act(() => result.current.applyLocalPause({ slotId: 'worker', turnId: null, teamRunId: 'run-old' }));
    expect(result.current.state.slotWorkBySlot.worker?.active_turn_activity).toBeUndefined();

    // Matching run-1 queued target applies local stopping.
    act(() => result.current.applyLocalPause({ slotId: 'worker', turnId: null, teamRunId: 'run-1' }));
    expect(result.current.state.slotWorkBySlot.worker?.active_turn_activity?.phase).toBe('stopping');

    // Replacement run-2 queued work clears the stale run-1 local stopping overlay instead of inheriting it.
    act(() =>
      runStarted(
        runEvent({
          team_run_id: 'run-2',
          status: 'running',
          slot_work: [slotWork('worker', { state: 'queued', active_turn_id: null, team_run_id: 'run-2' })],
        })
      )
    );
    expect(result.current.state.slotWorkBySlot.worker?.active_turn_activity).toBeUndefined();

    // Once a real turn starts under run-2, an unturned pause ack for run-2 is also discarded.
    act(() =>
      slotWorkChanged({
        team_id: 'team-1',
        slot_work: slotWork('worker', { state: 'running', active_turn_id: 'turn-2', team_run_id: 'run-2' }),
      })
    );
    act(() => result.current.applyLocalPause({ slotId: 'worker', turnId: null, teamRunId: 'run-2' }));
    expect(result.current.state.slotWorkBySlot.worker?.active_turn_activity).toBeUndefined();
  });

  it('converges_same_act_batched_run_transitions_and_triggers_post_commit_reconcile', async () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    await waitFor(() => expect(teamEventMocks.invoke.getRunState).toHaveBeenCalledTimes(1));

    const runStarted = teamEventMocks.handlers.runStarted as TeamRunHandler;
    const runCompleted = teamEventMocks.handlers.runCompleted as TeamRunHandler;
    const slotWorkChanged = teamEventMocks.handlers.slotWorkChanged as (event: ITeamSlotWorkChangedEvent) => void;

    const workA = slotWork('worker', { state: 'running', active_turn_id: 'turn-A', team_run_id: 'run-A' });
    const workB = slotWork('worker', { state: 'running', active_turn_id: 'turn-B', team_run_id: 'run-B' });
    const workIdle = slotWork('worker', {
      state: 'idle',
      active_turn_id: null,
      queued_background_count: 0,
      team_run_id: null,
    });

    act(() =>
      runStarted(
        runEvent({
          team_run_id: 'run-A',
          status: 'running',
          target_slot_id: 'worker',
          target_role: 'teammate',
          slot_work: [workA],
        })
      )
    );
    expect(result.current.state.activeRun?.team_run_id).toBe('run-A');

    // Keep post-commit reconcile pending so assertions prove the ordered reducer
    // itself converged the batched sequence without relying on getRunState.
    let resolveReconcile!: (snapshot: {
      session_generation: string | null;
      active_run: ITeamRunEvent | null;
      slot_work: ITeamSlotWork[];
    }) => void;
    teamEventMocks.invoke.getRunState.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveReconcile = resolve;
        })
    );
    const reconcileCallsBefore = teamEventMocks.invoke.getRunState.mock.calls.length;

    act(() => {
      slotWorkChanged({ team_id: 'team-1', slot_work: workA });
      runCompleted(
        runEvent({
          team_run_id: 'run-A',
          status: 'completed',
          target_slot_id: 'worker',
          target_role: 'teammate',
          slot_work: [workIdle],
        })
      );
      runStarted(
        runEvent({
          team_run_id: 'run-B',
          status: 'running',
          target_slot_id: 'worker',
          target_role: 'teammate',
          slot_work: [workB],
        })
      );
      runCompleted(
        runEvent({
          team_run_id: 'run-B',
          status: 'completed',
          target_slot_id: 'worker',
          target_role: 'teammate',
          slot_work: [workIdle],
        })
      );
    });

    expect(result.current.state.activeRun).toBeUndefined();
    expect(result.current.state.slotWorkBySlot.worker?.state).toBe('idle');
    expect(result.current.state.slotWorkBySlot.worker?.active_turn_id).toBeNull();
    expect(teamEventMocks.invoke.getRunState).toHaveBeenCalledTimes(reconcileCallsBefore + 1);

    await act(async () => {
      resolveReconcile({ session_generation: 'generation-2', active_run: null, slot_work: [workIdle] });
    });
  });

  it('ignores_same_act_stale_terminal_for_older_run_A_after_run_B_starts', async () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    await waitFor(() => expect(teamEventMocks.invoke.getRunState).toHaveBeenCalledTimes(1));

    const runStarted = teamEventMocks.handlers.runStarted as TeamRunHandler;
    const runCompleted = teamEventMocks.handlers.runCompleted as TeamRunHandler;
    const childStarted = teamEventMocks.handlers.childTurnStarted as ChildTurnHandler;

    const workA = slotWork('worker', { state: 'running', active_turn_id: 'turn-A', team_run_id: 'run-A' });
    const workB = slotWork('worker', { state: 'running', active_turn_id: 'turn-B', team_run_id: 'run-B' });
    const workIdle = slotWork('worker', {
      state: 'idle',
      active_turn_id: null,
      queued_background_count: 0,
      team_run_id: null,
    });

    act(() => {
      runStarted(runEvent({ team_run_id: 'run-A', status: 'running', slot_work: [workA] }));
      childStarted({
        team_id: 'team-1',
        team_run_id: 'run-A',
        slot_id: 'lead',
        role: 'lead',
        conversation_id: 'conv-lead',
        turn_id: 'turn-lead-A',
        status: 'running',
      });
    });

    const reconcileCallsBefore = teamEventMocks.invoke.getRunState.mock.calls.length;

    act(() => {
      runStarted(runEvent({ team_run_id: 'run-B', status: 'running', slot_work: [workB] }));
      childStarted({
        team_id: 'team-1',
        team_run_id: 'run-B',
        slot_id: 'worker',
        role: 'teammate',
        conversation_id: 'conv-worker',
        turn_id: 'turn-B',
        status: 'running',
      });
      runCompleted(runEvent({ team_run_id: 'run-A', status: 'completed', slot_work: [workIdle] }));
    });

    expect(result.current.state.activeRun?.team_run_id).toBe('run-B');
    expect(result.current.state.slotWorkBySlot.worker?.active_turn_id).toBe('turn-B');
    expect(result.current.state.slotWorkBySlot.worker?.state).toBe('running');
    expect(result.current.state.childTurnsBySlot.lead).toBeUndefined();
    expect(result.current.state.childTurnsBySlot.worker?.team_run_id).toBe('run-B');
    expect(teamEventMocks.invoke.getRunState).toHaveBeenCalledTimes(reconcileCallsBefore);
  });

  it('matches_child_turn_terminal_events_by_run_id_and_turn_id', () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const childStarted = teamEventMocks.handlers.childTurnStarted as ChildTurnHandler;
    const childCompleted = teamEventMocks.handlers.childTurnCompleted as ChildTurnHandler;
    const childCancelled = teamEventMocks.handlers.childTurnCancelled as ChildTurnHandler;

    const currentChild: ITeamChildTurnEvent = {
      team_id: 'team-1',
      team_run_id: 'run-2',
      slot_id: 'worker',
      role: 'teammate',
      conversation_id: 'conv-worker',
      turn_id: 'turn-2',
      status: 'running',
    };
    act(() => childStarted(currentChild));
    expect(result.current.state.childTurnsBySlot.worker).toEqual(currentChild);

    // Older run terminal event must NOT clear the newer child turn.
    act(() => childCancelled({ ...currentChild, team_run_id: 'run-1', turn_id: 'turn-1', status: 'cancelled' }));
    expect(result.current.state.childTurnsBySlot.worker).toEqual(currentChild);

    // Same run but older turn_id must NOT clear the newer child turn.
    act(() => childCompleted({ ...currentChild, turn_id: 'turn-1', status: 'completed' }));
    expect(result.current.state.childTurnsBySlot.worker).toEqual(currentChild);

    // Exact run_id + turn_id match clears it.
    act(() => childCompleted({ ...currentChild, status: 'completed' }));
    expect(result.current.state.childTurnsBySlot.worker).toBeUndefined();
  });

  it('ignores_stale_terminal_run_event_for_an_older_run_while_a_newer_run_is_active', () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const runStarted = teamEventMocks.handlers.runStarted as TeamRunHandler;
    const runCancelled = teamEventMocks.handlers.runCancelled as TeamRunHandler;
    const newerRun = runEvent({
      team_run_id: 'run-2',
      status: 'running',
      slot_work: [slotWork('worker', { state: 'running', active_turn_id: 'turn-2', team_run_id: 'run-2' })],
    });

    act(() => runStarted(newerRun));
    expect(result.current.state.activeRun?.team_run_id).toBe('run-2');

    // Stale terminal event from run-1 must NOT clear run-2 or overwrite run-2 slot work.
    act(() =>
      runCancelled(
        runEvent({
          team_run_id: 'run-1',
          status: 'cancelled',
          slot_work: [slotWork('worker', { state: 'paused', active_turn_id: null, team_run_id: null })],
        })
      )
    );

    expect(result.current.state.activeRun?.team_run_id).toBe('run-2');
    expect(result.current.state.slotWorkBySlot.worker?.active_turn_id).toBe('turn-2');
    expect(result.current.state.slotWorkBySlot.worker?.state).toBe('running');
  });

  it('handles_legacy_slot_work_payloads_missing_activity_and_last_turn_end_fields', () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const slotWorkChanged = teamEventMocks.handlers.slotWorkChanged as (event: ITeamSlotWorkChangedEvent) => void;
    const legacyWork = slotWork('worker', { state: 'running', active_turn_id: 'turn-legacy' });
    delete legacyWork.active_turn_activity;
    delete legacyWork.last_turn_end;

    act(() => slotWorkChanged({ team_id: 'team-1', slot_work: legacyWork }));

    expect(result.current.state.slotWorkBySlot.worker?.state).toBe('running');
    expect(result.current.state.slotWorkBySlot.worker?.active_turn_activity).toBeUndefined();
    expect(result.current.state.slotWorkBySlot.worker?.last_turn_end).toBeUndefined();
  });

  it('does_not_reconcile_a_paused_slot_only_because_it_retains_queued_work', async () => {
    const { result, unmount } = renderHook(() => useTeamRunView('team-1'));
    await waitFor(() => expect(teamEventMocks.invoke.getRunState).toHaveBeenCalledTimes(1));
    const slotWorkChanged = teamEventMocks.handlers.slotWorkChanged as (event: ITeamSlotWorkChangedEvent) => void;
    vi.useFakeTimers();

    try {
      act(() =>
        slotWorkChanged({
          team_id: 'team-1',
          slot_work: slotWork('worker', { state: 'paused', queued_background_count: 2 }),
        })
      );
      await act(async () => {
        await vi.advanceTimersByTimeAsync(1_000);
      });

      expect(teamEventMocks.invoke.getRunState).toHaveBeenCalledTimes(1);
      expect(result.current.state.slotWorkBySlot.worker?.state).toBe('paused');
    } finally {
      unmount();
      vi.useRealTimers();
    }
  });

  it('reconciles_orphaned_teammate_work_when_the_final_idle_event_is_missed', async () => {
    const { result, unmount } = renderHook(() => useTeamRunView('team-1'));
    await waitFor(() => expect(teamEventMocks.invoke.getRunState).toHaveBeenCalled());
    const idleWork = slotWork('worker', { state: 'idle', queued_background_count: 0 });
    teamEventMocks.invoke.getRunState.mockResolvedValue({
      session_generation: 'generation-1',
      active_run: null,
      slot_work: [idleWork],
    });
    vi.useFakeTimers();

    try {
      const runCompleted = teamEventMocks.handlers.runCompleted as TeamRunHandler;
      act(() =>
        runCompleted(
          runEvent({
            status: 'completed',
            target_slot_id: 'worker',
            target_role: 'teammate',
            slot_work: [slotWork('worker', { state: 'running', active_turn_id: 'turn-worker' })],
          })
        )
      );

      await act(async () => {
        await vi.advanceTimersByTimeAsync(500);
      });

      expect(result.current.state.slotWorkBySlot.worker).toEqual(idleWork);
      expect(result.current.state.activeRun).toBeUndefined();
    } finally {
      unmount();
      vi.useRealTimers();
    }
  });

  it('uses_idle_leader_status_to_reconcile_a_missed_terminal_run_event', async () => {
    const { result, unmount } = renderHook(() => useTeamRunView('team-1'));
    await waitFor(() => expect(teamEventMocks.invoke.getRunState).toHaveBeenCalled());
    const idleWork = slotWork('lead', { state: 'idle', queued_background_count: 0 });
    teamEventMocks.invoke.getRunState.mockResolvedValue({
      session_generation: 'generation-1',
      active_run: null,
      slot_work: [idleWork],
    });
    vi.useFakeTimers();

    try {
      const runUpdated = teamEventMocks.handlers.runUpdated as TeamRunHandler;
      const agentStatusChanged = teamEventMocks.handlers.agentStatusChanged as AgentStatusHandler;
      act(() => runUpdated(runEvent()));
      act(() => agentStatusChanged({ team_id: 'team-1', slot_id: 'lead', status: 'idle' }));

      await act(async () => {
        await vi.advanceTimersByTimeAsync(250);
      });

      expect(result.current.state.activeRun).toBeUndefined();
      expect(result.current.state.slotWorkBySlot.lead).toEqual(idleWork);
    } finally {
      unmount();
      vi.useRealTimers();
    }
  });

  it('retries_orphan_reconciliation_after_a_transient_snapshot_failure', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const { result, unmount } = renderHook(() => useTeamRunView('team-1'));
    await waitFor(() => expect(teamEventMocks.invoke.getRunState).toHaveBeenCalled());
    const idleWork = slotWork('worker', { state: 'idle', queued_background_count: 0 });
    teamEventMocks.invoke.getRunState
      .mockRejectedValueOnce(new Error('temporary network failure'))
      .mockResolvedValue({ session_generation: 'generation-1', active_run: null, slot_work: [idleWork] });
    vi.useFakeTimers();

    try {
      const runCompleted = teamEventMocks.handlers.runCompleted as TeamRunHandler;
      act(() =>
        runCompleted(
          runEvent({
            status: 'completed',
            target_slot_id: 'worker',
            target_role: 'teammate',
            slot_work: [slotWork('worker', { state: 'running', active_turn_id: 'turn-worker' })],
          })
        )
      );

      await act(async () => {
        await vi.advanceTimersByTimeAsync(1_000);
      });

      expect(result.current.state.slotWorkBySlot.worker).toEqual(idleWork);
      expect(warn).toHaveBeenCalledWith('[Renderer:teamRunView] run_state_reconcile_failed', expect.any(Object));
    } finally {
      unmount();
      warn.mockRestore();
      vi.useRealTimers();
    }
  });

  it('session_status_stopped_sets_session_stopped_flag', () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const sessionStatus = teamEventMocks.handlers.sessionStatusChanged as SessionStatusHandler;

    act(() => sessionStatus({ team_id: 'team-1', status: 'stopped' }));

    expect(result.current.state.sessionStopped).toBe(true);
  });

  it('session_status_ready_and_starting_clear_the_session_stopped_flag', () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const sessionStatus = teamEventMocks.handlers.sessionStatusChanged as SessionStatusHandler;

    act(() => sessionStatus({ team_id: 'team-1', status: 'stopped' }));
    expect(result.current.state.sessionStopped).toBe(true);

    act(() => sessionStatus({ team_id: 'team-1', status: 'starting' }));
    expect(result.current.state.sessionStopped).toBe(false);

    act(() => sessionStatus({ team_id: 'team-1', status: 'stopped' }));
    act(() => sessionStatus({ team_id: 'team-1', status: 'ready' }));
    expect(result.current.state.sessionStopped).toBe(false);
  });

  it('session_status_stopped_is_ignored_for_other_teams', () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const sessionStatus = teamEventMocks.handlers.sessionStatusChanged as SessionStatusHandler;

    act(() => sessionStatus({ team_id: 'other-team', status: 'stopped' }));

    expect(result.current.state.sessionStopped).toBe(false);
  });

  it('applied_active_run_event_self_heals_the_session_stopped_flag', () => {
    const { result } = renderHook(() => useTeamRunView('team-1'));
    const sessionStatus = teamEventMocks.handlers.sessionStatusChanged as SessionStatusHandler;
    const runUpdated = teamEventMocks.handlers.runUpdated as TeamRunHandler;

    act(() => sessionStatus({ team_id: 'team-1', status: 'stopped' }));
    expect(result.current.state.sessionStopped).toBe(true);

    act(() => runUpdated(runEvent()));

    expect(result.current.state.sessionStopped).toBe(false);
  });

  it('forwards reconciled run-state slot_work to the backlog observer and hides backlog on local pause', async () => {
    const observed: Array<{ teamId: string; count: number | undefined }> = [];
    const unregister = registerTeamBacklogObserver((teamId, slotWorks) => {
      const lead = slotWorks?.find((slot) => slot.role === 'lead');
      observed.push({ teamId, count: lead?.active_turn_backlog?.count });
    });

    try {
      const leadWithBacklog = slotWork('lead', {
        role: 'lead',
        state: 'running',
        active_turn_id: 'turn-backlog-1',
        team_run_id: 'run-1',
        active_turn_activity: {
          phase: 'tool_running',
          tool_name: 'run_command',
          tool_count: 1,
          since_ms: 1_700_000_000_000,
        },
        active_turn_backlog: {
          oldest_queued_at_ms: 1_700_000_010_000,
          count: 2,
        },
      });
      teamEventMocks.invoke.getRunState.mockResolvedValueOnce({
        session_generation: null,
        active_run: runEvent({ slot_work: [leadWithBacklog] }),
        slot_work: [leadWithBacklog],
      });

      const { result } = renderHook(() => useTeamRunView('team-1'));
      await waitFor(() => {
        expect(result.current.state.slotWorkBySlot.lead?.active_turn_backlog?.count).toBe(2);
      });
      expect(observed).toContainEqual({ teamId: 'team-1', count: 2 });
      expect(getActiveTurnBacklog(result.current.state.slotWorkBySlot.lead)?.count).toBe(2);

      // Local pause immediately transitions to stopping and suppresses backlog display
      act(() => {
        result.current.applyLocalPause({ slotId: 'lead', turnId: 'turn-backlog-1', teamRunId: 'run-1' });
      });
      expect(result.current.state.slotWorkBySlot.lead?.active_turn_activity?.phase).toBe('stopping');
      expect(getActiveTurnBacklog(result.current.state.slotWorkBySlot.lead)).toBeUndefined();
    } finally {
      unregister();
    }
  });
});
