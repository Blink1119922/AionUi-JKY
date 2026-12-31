import { ipcBridge } from '@/common';
import { normalizeTeamStatus } from '@/common/adapter/teamMapper';
import type {
  ITeamChildTurnEvent,
  ITeamRunAck,
  ITeamRunEvent,
  ITeamRunStateResponse,
  ITeamSlotWork,
  ITeamSlotWorkChangedEvent,
  TeamRunStatus,
  TeamSessionStatus,
} from '@/common/types/team/teamTypes';
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { collectSlotWorkFromRunState, observeTeamSlotWorkForBacklog } from '../utils/teamBacklogNotificationCore';

export type TeamRunViewRun = ITeamRunEvent;
export type TeamRunViewChildTurn = ITeamChildTurnEvent;
export type TeamRunReconcileResult = 'applied' | 'superseded' | 'failed';

export type TeamStopTarget = {
  slotId: string;
  turnId: string | null;
  teamRunId: string | null;
};

const TERMINAL_RUN_STATUSES = new Set<TeamRunStatus>(['completed', 'cancelled', 'failed']);
const TERMINAL_AGENT_STATUSES = new Set(['idle', 'completed', 'failed', 'dormant']);
export const ORPHAN_RECONCILE_DELAY_MS = 500;
const AGENT_STATUS_RECONCILE_DELAY_MS = 250;

export type TeamRunViewState = {
  activeRun?: TeamRunViewRun;
  childTurnsBySlot: Record<string, TeamRunViewChildTurn | undefined>;
  slotWorkBySlot: Record<string, ITeamSlotWork | undefined>;
  /**
   * True when the team session was reclaimed by idle-cleanup (backend broadcast
   * `sessionStatusChanged` with status `stopped`). Event-driven and independent
   * of `slotWorkBySlot`, which is re-derived/emptied on reconcile and would
   * otherwise lose the stopped signal. Cleared on recovery (`starting`/`ready`)
   * or on any applied active run event (self-heal).
   */
  sessionStopped: boolean;
};

type LocalStoppingEntry = {
  turn_id: string | null;
  team_run_id: string | null;
  since_ms: number;
};

type PendingTerminalReconcile = {
  seq: number;
  reason: string;
};

type TeamRunViewInternalState = {
  view: TeamRunViewState;
  localStoppingBySlot: Record<string, LocalStoppingEntry | undefined>;
  pendingTerminalReconcile: PendingTerminalReconcile | null;
};

type TeamRunViewAction =
  | { type: 'reconcile_snapshot'; snapshot: ITeamRunStateResponse }
  | { type: 'run_event'; event: ITeamRunEvent; source: string; nextTerminalReconcileSeq: number }
  | { type: 'child_started'; event: ITeamChildTurnEvent }
  | { type: 'child_terminal'; event: ITeamChildTurnEvent }
  | { type: 'slot_work_changed'; event: ITeamSlotWorkChangedEvent }
  | { type: 'local_pause'; target: TeamStopTarget; nowMs: number }
  | { type: 'session_status'; status: TeamSessionStatus };

type ReduceResult = {
  state: TeamRunViewInternalState;
  liveEventApplied: boolean;
  staleTerminalIgnored: boolean;
};

const emptyState: TeamRunViewState = {
  activeRun: undefined,
  childTurnsBySlot: {},
  slotWorkBySlot: {},
  sessionStopped: false,
};

const emptyInternalState: TeamRunViewInternalState = {
  view: emptyState,
  localStoppingBySlot: {},
  pendingTerminalReconcile: null,
};

const isTeamRunDebugEnabled = process.env.NODE_ENV !== 'production';

const debugTeamRunEvent = (source: string, event: ITeamRunEvent) => {
  if (!isTeamRunDebugEnabled) return;
  console.debug('[Renderer:teamRunView] team_run_event_applied', {
    source,
    team_id: event.team_id,
    team_run_id: event.team_run_id,
    target_slot_id: event.target_slot_id,
    target_role: event.target_role,
    status: event.status,
    queued_intent_count: event.queued_intent_count,
    starting_batch_count: event.starting_batch_count,
    running_batch_count: event.running_batch_count,
    active_enqueue_lease_count: event.active_enqueue_lease_count,
  });
};

const debugTeamChildTurnEvent = (source: string, event: ITeamChildTurnEvent) => {
  if (!isTeamRunDebugEnabled) return;
  console.debug('[Renderer:teamRunView] team_child_turn_event_applied', {
    source,
    team_id: event.team_id,
    team_run_id: event.team_run_id,
    slot_id: event.slot_id,
    role: event.role,
    conversation_id: event.conversation_id,
    turn_id: event.turn_id,
    status: event.status,
  });
};

const indexSlotWork = (slotWork?: ITeamSlotWork[] | null): Record<string, ITeamSlotWork | undefined> => {
  const indexed: Record<string, ITeamSlotWork | undefined> = {};
  for (const work of slotWork ?? []) {
    indexed[work.slot_id] = work;
  }
  return indexed;
};

const isSlotWorkActive = (work: ITeamSlotWork): boolean =>
  work.state === 'running' || work.state === 'starting' || work.state === 'queued';

const matchesStopIdentity = (
  work: ITeamSlotWork,
  activeRunId: string | null,
  target: { turnId: string | null; teamRunId: string | null }
): boolean => {
  if (!isSlotWorkActive(work)) return false;
  if (target.turnId !== null) {
    return work.active_turn_id === target.turnId;
  }
  // Queued/starting work without an active_turn_id must still have no active
  // turn and belong to the same team_run_id.
  if (work.active_turn_id !== null || target.teamRunId === null) {
    return false;
  }
  if (work.team_run_id !== null) {
    return work.team_run_id === target.teamRunId && (activeRunId === null || activeRunId === target.teamRunId);
  }
  return activeRunId === target.teamRunId;
};

export const doesSlotWorkMatchStopTarget = (state: TeamRunViewState, target: TeamStopTarget): boolean => {
  const work = state.slotWorkBySlot[target.slotId];
  if (!work) return false;
  return matchesStopIdentity(work, state.activeRun?.team_run_id ?? null, target);
};

export const canDegradeStopToConversationTurn = (state: TeamRunViewState, target: TeamStopTarget): boolean => {
  if (state.sessionStopped || state.activeRun || target.turnId === null) {
    return false;
  }
  const work = state.slotWorkBySlot[target.slotId];
  if (!work || !isSlotWorkActive(work)) {
    return false;
  }
  if (work.active_turn_id !== target.turnId) {
    return false;
  }
  if (work.active_turn_activity?.phase === 'stopping') {
    return false;
  }
  if (work.team_run_id !== null && work.team_run_id !== target.teamRunId) {
    return false;
  }
  return true;
};

const applyLocalStoppingOverlay = (
  work: ITeamSlotWork,
  activeRunId: string | null,
  pending?: LocalStoppingEntry
): { work: ITeamSlotWork; nextEntry?: LocalStoppingEntry } => {
  if (!pending) return { work, nextEntry: undefined };

  if (
    !matchesStopIdentity(work, activeRunId, {
      turnId: pending.turn_id,
      teamRunId: pending.team_run_id,
    })
  ) {
    return { work, nextEntry: undefined };
  }

  if (work.active_turn_activity?.phase === 'stopping') {
    return { work, nextEntry: undefined };
  }

  return {
    work: {
      ...work,
      active_turn_activity: {
        phase: 'stopping',
        tool_name: work.active_turn_activity?.tool_name ?? null,
        tool_count: work.active_turn_activity?.tool_count ?? 0,
        since_ms: pending.since_ms,
      },
    },
    nextEntry: pending,
  };
};

const mergeSlotWorkWithLocalStopping = (
  currentSlotWork: Record<string, ITeamSlotWork | undefined>,
  currentLocalStopping: Record<string, LocalStoppingEntry | undefined>,
  incoming: ITeamSlotWork[] | null | undefined,
  activeRunId: string | null,
  options?: { clearUnturnedLocalStopping?: boolean }
): {
  slotWorkBySlot: Record<string, ITeamSlotWork | undefined>;
  localStoppingBySlot: Record<string, LocalStoppingEntry | undefined>;
} => {
  const indexed = indexSlotWork(incoming);
  const nextSlotWork: Record<string, ITeamSlotWork | undefined> = { ...currentSlotWork };
  const nextLocalStopping: Record<string, LocalStoppingEntry | undefined> = { ...currentLocalStopping };

  for (const [slotId, work] of Object.entries(indexed)) {
    if (!work) {
      nextSlotWork[slotId] = undefined;
      delete nextLocalStopping[slotId];
      continue;
    }
    const existingPending =
      options?.clearUnturnedLocalStopping && nextLocalStopping[slotId]?.turn_id === null
        ? undefined
        : nextLocalStopping[slotId];
    const overlaid = applyLocalStoppingOverlay(work, activeRunId, existingPending);
    nextSlotWork[slotId] = overlaid.work;
    if (overlaid.nextEntry) {
      nextLocalStopping[slotId] = overlaid.nextEntry;
    } else {
      delete nextLocalStopping[slotId];
    }
  }

  return {
    slotWorkBySlot: nextSlotWork,
    localStoppingBySlot: nextLocalStopping,
  };
};

const pruneChildTurnsForRun = (
  childTurnsBySlot: Record<string, TeamRunViewChildTurn | undefined>,
  teamRunId: string
): Record<string, TeamRunViewChildTurn | undefined> => {
  let changed = false;
  const next: Record<string, TeamRunViewChildTurn | undefined> = {};
  for (const [slotId, child] of Object.entries(childTurnsBySlot)) {
    if (child && child.team_run_id === teamRunId) {
      changed = true;
      continue;
    }
    if (child) next[slotId] = child;
  }
  return changed ? next : childTurnsBySlot;
};

const hasOrphanedProcessingWork = (state: TeamRunViewState): boolean => {
  if (state.activeRun || state.sessionStopped) return false;
  return Object.values(state.slotWorkBySlot).some(
    (work) =>
      work &&
      work.state !== 'paused' &&
      (work.state === 'queued' ||
        work.state === 'starting' ||
        work.state === 'running' ||
        work.active_turn_activity?.phase === 'stopping' ||
        work.queued_foreground_count > 0 ||
        work.queued_background_count > 0)
  );
};

const reduceTeamRunViewState = (prev: TeamRunViewInternalState, action: TeamRunViewAction): ReduceResult => {
  switch (action.type) {
    case 'reconcile_snapshot': {
      const activeRun = action.snapshot.active_run ?? undefined;
      const activeRunId = activeRun?.team_run_id ?? null;
      const rawSlotWork = indexSlotWork(action.snapshot.slot_work);
      const nextSlotWork: Record<string, ITeamSlotWork | undefined> = {};
      const nextLocalStopping: Record<string, LocalStoppingEntry | undefined> = {};

      for (const [slotId, work] of Object.entries(rawSlotWork)) {
        if (!work) {
          nextSlotWork[slotId] = undefined;
          continue;
        }
        const overlaid = applyLocalStoppingOverlay(work, activeRunId, prev.localStoppingBySlot[slotId]);
        nextSlotWork[slotId] = overlaid.work;
        if (overlaid.nextEntry) {
          nextLocalStopping[slotId] = overlaid.nextEntry;
        }
      }

      return {
        state: {
          view: {
            activeRun,
            childTurnsBySlot: {},
            slotWorkBySlot: nextSlotWork,
            sessionStopped: false,
          },
          localStoppingBySlot: nextLocalStopping,
          pendingTerminalReconcile: prev.pendingTerminalReconcile,
        },
        liveEventApplied: false,
        staleTerminalIgnored: false,
      };
    }

    case 'run_event': {
      const { event, source, nextTerminalReconcileSeq } = action;
      const isTerminal = TERMINAL_RUN_STATUSES.has(event.status);

      if (isTerminal) {
        if (prev.view.activeRun && prev.view.activeRun.team_run_id !== event.team_run_id) {
          const nextChildTurns = pruneChildTurnsForRun(prev.view.childTurnsBySlot, event.team_run_id);
          if (nextChildTurns === prev.view.childTurnsBySlot) {
            return { state: prev, liveEventApplied: false, staleTerminalIgnored: true };
          }
          return {
            state: {
              ...prev,
              view: {
                ...prev.view,
                childTurnsBySlot: nextChildTurns,
              },
            },
            liveEventApplied: false,
            staleTerminalIgnored: true,
          };
        }

        const merged = mergeSlotWorkWithLocalStopping(
          prev.view.slotWorkBySlot,
          prev.localStoppingBySlot,
          event.slot_work,
          null
        );
        return {
          state: {
            view: {
              activeRun: undefined,
              childTurnsBySlot: pruneChildTurnsForRun(prev.view.childTurnsBySlot, event.team_run_id),
              slotWorkBySlot: merged.slotWorkBySlot,
              sessionStopped: false,
            },
            localStoppingBySlot: merged.localStoppingBySlot,
            pendingTerminalReconcile: {
              seq: nextTerminalReconcileSeq,
              reason: `terminal-run:${event.status}`,
            },
          },
          liveEventApplied: true,
          staleTerminalIgnored: false,
        };
      }

      const merged = mergeSlotWorkWithLocalStopping(
        prev.view.slotWorkBySlot,
        prev.localStoppingBySlot,
        event.slot_work,
        event.team_run_id,
        { clearUnturnedLocalStopping: source === 'ack' }
      );
      return {
        state: {
          view: {
            activeRun: event,
            childTurnsBySlot: prev.view.childTurnsBySlot,
            slotWorkBySlot: merged.slotWorkBySlot,
            sessionStopped: false,
          },
          localStoppingBySlot: merged.localStoppingBySlot,
          pendingTerminalReconcile: prev.pendingTerminalReconcile,
        },
        liveEventApplied: true,
        staleTerminalIgnored: false,
      };
    }

    case 'child_started':
      return {
        state: {
          ...prev,
          view: {
            ...prev.view,
            childTurnsBySlot: {
              ...prev.view.childTurnsBySlot,
              [action.event.slot_id]: action.event,
            },
          },
        },
        liveEventApplied: false,
        staleTerminalIgnored: false,
      };

    case 'child_terminal': {
      const existing = prev.view.childTurnsBySlot[action.event.slot_id];
      if (!existing || existing.team_run_id !== action.event.team_run_id || existing.turn_id !== action.event.turn_id) {
        return { state: prev, liveEventApplied: false, staleTerminalIgnored: false };
      }
      const nextChildTurns = { ...prev.view.childTurnsBySlot };
      delete nextChildTurns[action.event.slot_id];
      return {
        state: {
          ...prev,
          view: {
            ...prev.view,
            childTurnsBySlot: nextChildTurns,
          },
        },
        liveEventApplied: false,
        staleTerminalIgnored: false,
      };
    }

    case 'slot_work_changed': {
      const slotId = action.event.slot_work.slot_id;
      const activeRunId = prev.view.activeRun?.team_run_id ?? null;
      const overlaid = applyLocalStoppingOverlay(action.event.slot_work, activeRunId, prev.localStoppingBySlot[slotId]);
      const nextLocalStopping = { ...prev.localStoppingBySlot };
      if (overlaid.nextEntry) {
        nextLocalStopping[slotId] = overlaid.nextEntry;
      } else {
        delete nextLocalStopping[slotId];
      }
      return {
        state: {
          ...prev,
          view: {
            ...prev.view,
            slotWorkBySlot: {
              ...prev.view.slotWorkBySlot,
              [slotId]: overlaid.work,
            },
          },
          localStoppingBySlot: nextLocalStopping,
        },
        liveEventApplied: true,
        staleTerminalIgnored: false,
      };
    }

    case 'local_pause': {
      const { target, nowMs } = action;
      if (!doesSlotWorkMatchStopTarget(prev.view, target)) {
        return { state: prev, liveEventApplied: false, staleTerminalIgnored: false };
      }
      const work = prev.view.slotWorkBySlot[target.slotId];
      if (!work) {
        return { state: prev, liveEventApplied: false, staleTerminalIgnored: false };
      }
      const sinceMs = work.active_turn_activity?.phase === 'stopping' ? work.active_turn_activity.since_ms : nowMs;
      const nextLocalStopping: Record<string, LocalStoppingEntry | undefined> = {
        ...prev.localStoppingBySlot,
        [target.slotId]: {
          turn_id: target.turnId,
          team_run_id: target.teamRunId,
          since_ms: sinceMs,
        },
      };
      return {
        state: {
          ...prev,
          view: {
            ...prev.view,
            slotWorkBySlot: {
              ...prev.view.slotWorkBySlot,
              [target.slotId]: {
                ...work,
                active_turn_activity: {
                  phase: 'stopping',
                  tool_name: work.active_turn_activity?.tool_name ?? null,
                  tool_count: work.active_turn_activity?.tool_count ?? 0,
                  since_ms: sinceMs,
                },
              },
            },
          },
          localStoppingBySlot: nextLocalStopping,
        },
        liveEventApplied: true,
        staleTerminalIgnored: false,
      };
    }

    case 'session_status': {
      if (action.status === 'stopped') {
        return {
          state: {
            ...prev,
            view: { ...prev.view, sessionStopped: true },
          },
          liveEventApplied: false,
          staleTerminalIgnored: false,
        };
      }
      if (action.status === 'starting' || action.status === 'ready') {
        return {
          state: {
            ...prev,
            view: { ...prev.view, sessionStopped: false },
          },
          liveEventApplied: false,
          staleTerminalIgnored: false,
        };
      }
      // 'failed' leaves sessionStopped unchanged.
      return { state: prev, liveEventApplied: false, staleTerminalIgnored: false };
    }
  }
};

export const useTeamRunView = (team_id: string) => {
  const [internalState, setInternalState] = useState<TeamRunViewInternalState>(emptyInternalState);
  const internalRef = useRef<TeamRunViewInternalState>(emptyInternalState);
  const activeTeamIdRef = useRef(team_id);
  const mountedRef = useRef(true);
  const reconcileSeq = useRef(0);
  const liveEventVersion = useRef(0);
  const terminalReconcileSeq = useRef(0);
  const lastTriggeredTerminalReconcileSeq = useRef(0);

  activeTeamIdRef.current = team_id;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const dispatch = useCallback((action: TeamRunViewAction): ReduceResult => {
    const prev = internalRef.current;
    const result = reduceTeamRunViewState(prev, action);
    if (result.liveEventApplied) {
      liveEventVersion.current += 1;
    }
    if (result.state !== prev) {
      internalRef.current = result.state;
      if (mountedRef.current) {
        setInternalState(result.state);
      }
    }
    return result;
  }, []);

  useEffect(() => {
    reconcileSeq.current += 1;
    liveEventVersion.current += 1;
    terminalReconcileSeq.current = 0;
    lastTriggeredTerminalReconcileSeq.current = 0;
    internalRef.current = emptyInternalState;
    setInternalState(emptyInternalState);
  }, [team_id]);

  const getLatestState = useCallback((): TeamRunViewState => internalRef.current.view, []);

  const reconcile = useCallback(
    async (source = 'manual'): Promise<TeamRunReconcileResult> => {
      const requestSnapshot = async (attempt: 0 | 1): Promise<TeamRunReconcileResult> => {
        const seq = ++reconcileSeq.current;
        const requestedAtLiveEventVersion = liveEventVersion.current;
        let snapshot: ITeamRunStateResponse;
        try {
          snapshot = await ipcBridge.team.getRunState.invoke({ team_id });
        } catch (error) {
          console.warn('[Renderer:teamRunView] run_state_reconcile_failed', { source, team_id, error });
          return 'failed';
        }

        if (!mountedRef.current || activeTeamIdRef.current !== team_id) {
          return 'superseded';
        }

        if (seq !== reconcileSeq.current || requestedAtLiveEventVersion !== liveEventVersion.current) {
          return attempt === 0 ? requestSnapshot(1) : 'superseded';
        }

        const activeRun = snapshot.active_run ?? undefined;
        if (activeRun) debugTeamRunEvent(`reconcile:${source}`, activeRun);
        dispatch({ type: 'reconcile_snapshot', snapshot });
        observeTeamSlotWorkForBacklog(team_id, collectSlotWorkFromRunState(snapshot));
        return 'applied';
      };
      return requestSnapshot(0);
    },
    [dispatch, team_id]
  );

  const applyRunEvent = useCallback(
    (event: ITeamRunEvent, source = 'websocket') => {
      if (event.team_id !== team_id) return;
      const nextTerminalReconcileSeq = terminalReconcileSeq.current + 1;
      const result = dispatch({
        type: 'run_event',
        event,
        source,
        nextTerminalReconcileSeq,
      });
      if (
        result.state.pendingTerminalReconcile &&
        result.state.pendingTerminalReconcile.seq > terminalReconcileSeq.current
      ) {
        terminalReconcileSeq.current = result.state.pendingTerminalReconcile.seq;
      }
      if (result.staleTerminalIgnored) {
        debugTeamRunEvent(`${source}:ignored-stale-terminal`, event);
      } else {
        debugTeamRunEvent(source, event);
      }
    },
    [dispatch, team_id]
  );

  const applyAck = useCallback(
    (ack: ITeamRunAck) => {
      applyRunEvent(ack.run, 'ack');
    },
    [applyRunEvent]
  );

  const applyChildStarted = useCallback(
    (event: ITeamChildTurnEvent) => {
      if (event.team_id !== team_id) return;
      debugTeamChildTurnEvent('websocket', event);
      dispatch({ type: 'child_started', event });
    },
    [dispatch, team_id]
  );

  const applyChildTerminal = useCallback(
    (event: ITeamChildTurnEvent) => {
      if (event.team_id !== team_id) return;
      debugTeamChildTurnEvent('websocket', event);
      dispatch({ type: 'child_terminal', event });
    },
    [dispatch, team_id]
  );

  // Per-slot work update, independent of any team run. Run events only carry
  // slot_work for slots bound to the active tracked run, so run-less work (e.g.
  // a leader self-wake draining its mailbox) reaches us only here. Merge the one
  // slot so an orphaned "running" snapshot from a completed run's terminal event
  // clears without a full reconcile.
  const applySlotWork = useCallback(
    (event: ITeamSlotWorkChangedEvent) => {
      if (event.team_id !== team_id) return;
      dispatch({ type: 'slot_work_changed', event });
    },
    [dispatch, team_id]
  );

  const applyLocalPause = useCallback(
    (target: TeamStopTarget) => {
      dispatch({ type: 'local_pause', target, nowMs: Date.now() });
    },
    [dispatch]
  );

  const state = internalState.view;

  useEffect(() => {
    void reconcile('load');
  }, [reconcile]);

  // Trigger terminal-run reconciliation after React commits the ordered reduced
  // state, so same-batch event sequences (e.g. completed(A) -> started(B) ->
  // completed(B)) are reduced in order first without mutating side-channel flags
  // inside state updaters.
  useEffect(() => {
    const pending = internalState.pendingTerminalReconcile;
    if (!pending || pending.seq <= lastTriggeredTerminalReconcileSeq.current) return;
    lastTriggeredTerminalReconcileSeq.current = pending.seq;
    void reconcile(pending.reason);
  }, [internalState.pendingTerminalReconcile, reconcile]);

  // A terminal run can legitimately carry one last running slot snapshot while
  // run-less trailing work finishes. If its final slot event is missed, poll the
  // authoritative snapshot at a bounded interval until the orphaned busy shape
  // clears. One timer per render avoids overlapping requests.
  useEffect(() => {
    if (!hasOrphanedProcessingWork(state)) return;
    let cancelled = false;
    let retryTimer: ReturnType<typeof setTimeout> | undefined;
    const reconcileOrphan = async () => {
      const reconciled = await reconcile('orphaned-slot-work');
      if (!cancelled && reconciled !== 'applied') {
        retryTimer = setTimeout(() => void reconcileOrphan(), ORPHAN_RECONCILE_DELAY_MS);
      }
    };
    retryTimer = setTimeout(() => void reconcileOrphan(), ORPHAN_RECONCILE_DELAY_MS);
    return () => {
      cancelled = true;
      if (retryTimer) clearTimeout(retryTimer);
    };
  }, [reconcile, state]);

  useEffect(() => {
    let agentStatusReconcileTimer: ReturnType<typeof setTimeout> | undefined;
    const unsubs = [
      ipcBridge.team.runAccepted.on(applyRunEvent),
      ipcBridge.team.runStarted.on(applyRunEvent),
      ipcBridge.team.runUpdated.on(applyRunEvent),
      ipcBridge.team.runCompleted.on(applyRunEvent),
      ipcBridge.team.runCancelled.on(applyRunEvent),
      ipcBridge.team.runFailed.on(applyRunEvent),
      ipcBridge.team.childTurnStarted.on(applyChildStarted),
      ipcBridge.team.childTurnCompleted.on(applyChildTerminal),
      ipcBridge.team.childTurnCancelled.on(applyChildTerminal),
      ipcBridge.team.slotWorkChanged.on(applySlotWork),
      ipcBridge.team.agentStatusChanged.on((event) => {
        if (event.team_id !== team_id) return;
        const status = normalizeTeamStatus(event.status);
        if (!TERMINAL_AGENT_STATUSES.has(status)) return;
        if (agentStatusReconcileTimer) clearTimeout(agentStatusReconcileTimer);
        agentStatusReconcileTimer = setTimeout(() => {
          agentStatusReconcileTimer = undefined;
          void reconcile(`team.agentStatusChanged:${status}`);
        }, AGENT_STATUS_RECONCILE_DELAY_MS);
      }),
      ipcBridge.realtime.reconnected.on(() => {
        void reconcile('realtime.reconnected');
      }),
      ipcBridge.team.listChanged.on((event) => {
        if (event.team_id === team_id) void reconcile('team.listChanged');
      }),
      ipcBridge.team.sessionChanged.on((event) => {
        if (event.team_id === team_id) void reconcile('team.sessionChanged');
      }),
      ipcBridge.team.agentSpawned.on((event) => {
        if (event.team_id === team_id) void reconcile('team.agentSpawned');
      }),
      ipcBridge.team.agentRemoved.on((event) => {
        if (event.team_id === team_id) void reconcile('team.agentRemoved');
      }),
      ipcBridge.team.agentRenamed.on((event) => {
        if (event.team_id === team_id) void reconcile('team.agentRenamed');
      }),
      ipcBridge.team.sessionStatusChanged.on((event) => {
        if (event.team_id !== team_id) return;
        dispatch({ type: 'session_status', status: event.status });
      }),
    ];
    return () => {
      if (agentStatusReconcileTimer) clearTimeout(agentStatusReconcileTimer);
      unsubs.forEach((unsubscribe) => unsubscribe());
    };
  }, [applyChildStarted, applyChildTerminal, applySlotWork, applyRunEvent, dispatch, reconcile, team_id]);

  return useMemo(
    () => ({
      state,
      applyAck,
      applyLocalPause,
      reconcile,
      getLatestState,
    }),
    [applyAck, applyLocalPause, getLatestState, reconcile, state]
  );
};
