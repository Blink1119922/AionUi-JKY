import { ipcBridge } from '@/common';
import { isBackendHttpError } from '@/common/adapter/httpBridge';
import type { ConversationCommandQueueRuntimeGate } from '@/renderer/pages/conversation/platforms/useConversationCommandQueue';
import type { ITeamSlotWork, ITeamTurnActivity, TeamSlotBlockedReason } from '@/common/types/team/teamTypes';
import type { ChatFileRef } from '@/common/types/chatFile';
import {
  canDegradeStopToConversationTurn,
  type TeamRunReconcileResult,
  type TeamRunViewState,
  type TeamStopTarget,
} from '../hooks/useTeamRunView';
import { getActiveTurnBacklog, getTeamBacklogWaitMinutes } from '../utils/teamBacklogNotificationCore';

export { getActiveTurnBacklog, getTeamBacklogWaitMinutes };

export type TeamWorkStatusTone = 'default' | 'warning';

export type TeamSendBoxRuntime = {
  runtimeGate: ConversationCommandQueueRuntimeGate;
  loading: boolean;
  stopDisabled?: boolean;
  /** True when statusText should override thought.subject (stopping or active leader turn backlog). */
  prioritizeStatus?: boolean;
  queuedCount: number;
  statusText?: string;
  statusTone?: TeamWorkStatusTone;
  startedAtMs: number | null;
  onStop?: () => Promise<void>;
  onInterruptSend?: (payload: { input: string; files: ChatFileRef[] }) => Promise<void>;
  /**
   * Present only when the slot is in `runtime_failed`; triggers a directed
   * per-member attach retry (NOT warmupSession/ensure_session).
   */
  onRetryStart?: () => Promise<void>;
  /** True when this slot is the team's active/selected tab; drives sendbox focus. */
  isActive?: boolean;
  /** Called when this slot's sendbox gains focus, to sync tab selection. */
  onFocus?: () => void;
};

/**
 * Build the send-box "retry start" handler. Calls the directed per-member
 * attach route so a single failed teammate runtime is retried in place,
 * without re-running the whole-team ensure/warmup.
 */
export const buildTeamRetryStartHandler =
  ({ team_id, slot_id }: { team_id: string; slot_id: string }): (() => Promise<void>) =>
  async () => {
    await ipcBridge.team.attachAgent.invoke({ team_id, slot_id });
  };

type BuildTeamSendRuntimeOptions = {
  slot_id: string;
  runView: TeamRunViewState;
  statusText?: string;
  onStop?: () => Promise<void>;
  /**
   * True when the team session was idle-reclaimed (see
   * `TeamRunViewState.sessionStopped`). Stopped is recoverable-and-sendable: the
   * next send triggers lazy recovery, so the gate stays open and no spinner is
   * shown, regardless of any stale `session_stopped` slot work.
   */
  sessionStopped?: boolean;
};

type PauseSlotWorkParams = {
  team_id: string;
  team_run_id: string;
  slot_id: string;
  reason: 'user_stop';
};

type StopConversationTurnParams = {
  conversation_id: string;
  turn_id: string;
};

type BuildTeamStopHandlerOptions = {
  team_id: string;
  slot_id: string;
  conversation_id?: string;
  runView: TeamRunViewState;
  pauseSlotWork: (params: PauseSlotWorkParams) => Promise<void>;
  stopConversationTurn?: (params: StopConversationTurnParams) => Promise<unknown>;
  onStopSucceeded?: (target: TeamStopTarget) => void;
  onStopFailed?: () => void;
  onRunStateStale?: () => Promise<TeamRunReconcileResult>;
  getLatestRunView?: () => TeamRunViewState;
  inFlightKeysRef?: { current: Set<string> };
};

// `session_stopped` is intentionally NOT fatal: an idle-reclaimed session is
// recoverable and must stay sendable so the lazy-recovery send path can fire.
// A stale `session_stopped` slot still shows the stopped status text (see
// `buildTeamWorkStatusText`) but no longer blocks sending.
const FATAL_BLOCK_REASONS = new Set<TeamSlotBlockedReason>(['runtime_failed', 'removing']);

export type TeamWorkStatusTextFormatters = {
  processing: () => string;
  processingWithQueued: (count: number) => string;
  runtimeStarting: () => string;
  runtimeFailed: () => string;
  removing: () => string;
  sessionStopped: () => string;
  formatDuration?: (seconds: number) => string;
  formatClockTime?: (timestampMs: number) => string;
  toolFallback?: () => string;
  toolRunning?: (tool: string, duration: string) => string;
  toolRunningWithQueued?: (tool: string, duration: string, count: number) => string;
  quiet?: (duration: string) => string;
  quietWithAutoStop?: (duration: string, time: string) => string;
  waitingUser?: () => string;
  waitingUserWithQueued?: (count: number) => string;
  leadBacklog?: (count: number, minutes: number) => string;
  stopping?: () => string;
  turnEndedCancelled?: () => string;
  turnEndedCancelledWithQueued?: (count: number) => string;
  turnEndedInterrupted?: () => string;
  turnEndedStalled?: () => string;
  turnEndedStalledPaused?: () => string;
  turnEndedStalledDelivered?: () => string;
  turnEndedStalledDeliveredDeferredUnread?: () => string;
  turnEndedStalledDeliveredDeferredQueued?: () => string;
  turnEndedFailed?: () => string;
};

export type TeamWorkStatusTextOptions = {
  nowMs?: number;
  awaitingContextReset?: boolean;
};

export const formatTeamElapsedDuration = (
  seconds: number,
  units: { hour: string; minute: string; second: string }
): string => {
  const safeSeconds = Math.max(0, Math.floor(seconds));
  if (safeSeconds < 60) {
    return `${safeSeconds}${units.second}`;
  }
  if (safeSeconds < 3600) {
    const minutes = Math.floor(safeSeconds / 60);
    const remainingSeconds = safeSeconds % 60;
    return `${minutes}${units.minute} ${remainingSeconds}${units.second}`;
  }
  const hours = Math.floor(safeSeconds / 3600);
  const minutes = Math.floor((safeSeconds % 3600) / 60);
  return `${hours}${units.hour} ${minutes}${units.minute}`;
};

export const formatTeamClockTime = (timestampMs: number, nowMs = Date.now()): string => {
  const date = new Date(timestampMs);
  const now = new Date(nowMs);
  const hours = date.getHours().toString().padStart(2, '0');
  const minutes = date.getMinutes().toString().padStart(2, '0');
  const time = `${hours}:${minutes}`;
  if (
    date.getFullYear() !== now.getFullYear() ||
    date.getMonth() !== now.getMonth() ||
    date.getDate() !== now.getDate()
  ) {
    const month = (date.getMonth() + 1).toString().padStart(2, '0');
    const day = date.getDate().toString().padStart(2, '0');
    return `${month}-${day} ${time}`;
  }
  return time;
};

export const getTeamWorkQueuedCount = (work?: ITeamSlotWork): number =>
  (work?.queued_foreground_count ?? 0) + (work?.queued_background_count ?? 0);

export const getActiveTurnActivity = (work?: ITeamSlotWork): ITeamTurnActivity | undefined => {
  const activity = work?.active_turn_activity;
  if (!activity) return undefined;
  if (activity.phase === 'stopping') return activity;
  if (work?.active_turn_id || work?.state === 'running' || work?.state === 'starting') {
    return activity;
  }
  return undefined;
};

export const isTeamWorkStopping = (work?: ITeamSlotWork): boolean => getActiveTurnActivity(work)?.phase === 'stopping';

const hasActiveTurn = (work?: ITeamSlotWork): boolean =>
  Boolean(work?.active_turn_id) || work?.state === 'starting' || work?.state === 'running';

const hasVisibleStalledTurnEnd = (work?: ITeamSlotWork): boolean =>
  !hasActiveTurn(work) && !isTeamWorkStopping(work) && work?.last_turn_end?.cause === 'turn_stalled';

const isTeamWorkProcessing = (work?: ITeamSlotWork): boolean => {
  if (isTeamWorkStopping(work)) return true;
  if (work?.state === 'starting' || work?.state === 'running') return true;
  if (work?.active_turn_id && work?.state !== 'paused' && work?.state !== 'blocked') return true;
  return work?.state === 'queued' && getTeamWorkQueuedCount(work) > 0;
};

export const resolveTeamWorkStatusTone = (work?: ITeamSlotWork, sessionStopped = false): TeamWorkStatusTone => {
  if (sessionStopped || work?.blocked_reason) return 'default';
  if (getActiveTurnBacklog(work)) return 'warning';
  const activity = getActiveTurnActivity(work);
  if (activity?.phase === 'quiet') return 'warning';
  if (activity) return 'default';
  if (hasVisibleStalledTurnEnd(work)) return 'warning';
  if (isTeamWorkProcessing(work)) return 'default';
  if (work?.last_turn_end?.cause === 'failed') {
    return 'warning';
  }
  return 'default';
};

const formatActivityElapsedSeconds = (sinceMs: number, nowMs: number): number => {
  if (typeof sinceMs !== 'number' || !Number.isFinite(sinceMs) || sinceMs <= 0) return 0;
  return Math.max(0, Math.floor((nowMs - sinceMs) / 1000));
};

export const buildTeamWorkStatusText = (
  work: ITeamSlotWork | undefined,
  format: TeamWorkStatusTextFormatters,
  options?: TeamWorkStatusTextOptions
): string | undefined => {
  switch (work?.blocked_reason) {
    case 'runtime_starting':
      return format.runtimeStarting();
    case 'runtime_failed':
      return format.runtimeFailed();
    case 'removing':
      return format.removing();
    case 'session_stopped':
      return format.sessionStopped();
    default:
      break;
  }

  const queuedCount = getTeamWorkQueuedCount(work);
  const nowMs = options?.nowMs ?? Date.now();
  const activity = getActiveTurnActivity(work);

  if (activity?.phase === 'stopping') {
    return format.stopping?.();
  }

  const backlog = getActiveTurnBacklog(work);
  if (backlog && format.leadBacklog) {
    const waitMinutes = getTeamBacklogWaitMinutes(backlog.oldest_queued_at_ms, nowMs);
    return format.leadBacklog(backlog.count, waitMinutes);
  }

  if (activity) {
    switch (activity.phase) {
      case 'waiting_user':
        return queuedCount > 0
          ? (format.waitingUserWithQueued?.(queuedCount) ?? format.waitingUser?.())
          : format.waitingUser?.();
      case 'tool_running': {
        const elapsedSeconds = formatActivityElapsedSeconds(activity.since_ms, nowMs);
        const duration = format.formatDuration ? format.formatDuration(elapsedSeconds) : `${elapsedSeconds}s`;
        const rawTool = activity.tool_name?.trim();
        const baseTool = rawTool || format.toolFallback?.() || 'tool';
        const toolLabel = rawTool && activity.tool_count > 1 ? `${rawTool} (+${activity.tool_count - 1})` : baseTool;
        if (queuedCount > 0) {
          return (
            format.toolRunningWithQueued?.(toolLabel, duration, queuedCount) ??
            format.toolRunning?.(toolLabel, duration)
          );
        }
        return format.toolRunning?.(toolLabel, duration);
      }
      case 'quiet': {
        const elapsedSeconds = formatActivityElapsedSeconds(activity.since_ms, nowMs);
        const duration = format.formatDuration ? format.formatDuration(elapsedSeconds) : `${elapsedSeconds}s`;
        if (
          typeof activity.auto_stop_at_ms === 'number' &&
          Number.isFinite(activity.auto_stop_at_ms) &&
          activity.auto_stop_at_ms > 0 &&
          format.quietWithAutoStop
        ) {
          const clock = format.formatClockTime
            ? format.formatClockTime(activity.auto_stop_at_ms)
            : formatTeamClockTime(activity.auto_stop_at_ms, nowMs);
          return format.quietWithAutoStop(duration, clock);
        }
        return format.quiet?.(duration);
      }
      default:
        break;
    }
  }

  if (hasActiveTurn(work)) {
    return queuedCount > 0 ? format.processingWithQueued(queuedCount) : undefined;
  }

  const lastTurnEnd = work?.last_turn_end;
  if (lastTurnEnd?.cause === 'turn_stalled') {
    if (options?.awaitingContextReset) {
      if (lastTurnEnd.reset_deferred === 'unread') {
        return (
          format.turnEndedStalledDeliveredDeferredUnread?.() ??
          format.turnEndedStalledDelivered?.() ??
          format.turnEndedStalled?.()
        );
      }
      if (lastTurnEnd.reset_deferred === 'queued') {
        return (
          format.turnEndedStalledDeliveredDeferredQueued?.() ??
          format.turnEndedStalledDelivered?.() ??
          format.turnEndedStalled?.()
        );
      }
      return format.turnEndedStalledDelivered?.() ?? format.turnEndedStalled?.();
    }
    if (work?.state === 'paused') {
      return format.turnEndedStalledPaused?.() ?? format.turnEndedStalled?.();
    }
    return format.turnEndedStalled?.();
  }

  if (work?.state !== 'paused' && queuedCount > 0) {
    return format.processing();
  }

  if (lastTurnEnd) {
    switch (lastTurnEnd.cause) {
      case 'completed':
        return undefined;
      case 'user_cancelled':
        return work?.state === 'paused' && queuedCount > 0
          ? (format.turnEndedCancelledWithQueued?.(queuedCount) ?? format.turnEndedCancelled?.())
          : format.turnEndedCancelled?.();
      case 'interrupted':
        return format.turnEndedInterrupted?.();
      case 'failed':
        return format.turnEndedFailed?.();
      default:
        return undefined;
    }
  }

  return undefined;
};

export const isStaleTeamRunPauseError = (error: unknown): boolean => {
  return (
    isBackendHttpError(error) &&
    error.status === 400 &&
    error.code === 'BAD_REQUEST' &&
    (error.backendMessage.includes('no active team run to pause') || error.backendMessage.includes('is not active'))
  );
};

export const buildTeamStopHandler = ({
  team_id,
  slot_id,
  conversation_id,
  runView,
  pauseSlotWork,
  stopConversationTurn,
  onStopSucceeded,
  onStopFailed,
  onRunStateStale,
  getLatestRunView,
  inFlightKeysRef = { current: new Set<string>() },
}: BuildTeamStopHandlerOptions): (() => Promise<void>) => {
  return async () => {
    const work = runView.slotWorkBySlot[slot_id];
    if (isTeamWorkStopping(work)) return;

    // Lock the exact click-time target identity so stale reconcile responses
    // or late acks can never cancel or mark a successor turn as stopping.
    const clickedConversationId = conversation_id;
    const clickedTurnId = work?.active_turn_id ?? null;
    const clickedRunId = runView.activeRun?.team_run_id ?? null;
    const targetKey = clickedTurnId ? `turn:${clickedTurnId}` : `run:${clickedRunId ?? ''}`;
    const flightKey = `${clickedConversationId ?? ''}:${slot_id}:${targetKey}`;
    const inFlightKeys = inFlightKeysRef.current;
    if (inFlightKeys.has(flightKey)) return;

    const clickedTarget: TeamStopTarget = {
      slotId: slot_id,
      turnId: clickedTurnId,
      teamRunId: clickedRunId,
    };

    const stopActiveConversationTurn = async (turnId: string): Promise<void> => {
      if (!clickedConversationId || !stopConversationTurn) return;
      const degradedTarget: TeamStopTarget = {
        slotId: slot_id,
        turnId,
        teamRunId: null,
      };
      try {
        await stopConversationTurn({ conversation_id: clickedConversationId, turn_id: turnId });
        onStopSucceeded?.(degradedTarget);
        void onRunStateStale?.();
      } catch (error) {
        console.warn('[TeamChatView] stop conversation turn failed', error);
        onStopFailed?.();
        void onRunStateStale?.();
      }
    };

    if (!clickedRunId) {
      if (!clickedTurnId) return;
      inFlightKeys.add(flightKey);
      try {
        await stopActiveConversationTurn(clickedTurnId);
      } finally {
        inFlightKeys.delete(flightKey);
      }
      return;
    }

    const hasSlotWork =
      Boolean(work?.active_turn_id) ||
      (work?.queued_foreground_count ?? 0) > 0 ||
      (work?.queued_background_count ?? 0) > 0 ||
      work?.state === 'starting' ||
      work?.state === 'running' ||
      work?.state === 'paused';
    if (!hasSlotWork) return;

    inFlightKeys.add(flightKey);
    try {
      await pauseSlotWork({
        team_id,
        team_run_id: clickedRunId,
        slot_id,
        reason: 'user_stop',
      });
      onStopSucceeded?.(clickedTarget);
      void onRunStateStale?.();
    } catch (error) {
      console.warn('[TeamChatView] pause slot work failed', error);
      if (isStaleTeamRunPauseError(error)) {
        const reconciled = await onRunStateStale?.();
        if (!reconciled || reconciled === 'failed') {
          onStopFailed?.();
          return;
        }
        if (reconciled !== 'applied') {
          return;
        }
        const latestRunView = getLatestRunView?.();
        if (!latestRunView || !clickedTurnId || !canDegradeStopToConversationTurn(latestRunView, clickedTarget)) {
          return;
        }
        await stopActiveConversationTurn(clickedTurnId);
        return;
      }
      onStopFailed?.();
    } finally {
      inFlightKeys.delete(flightKey);
    }
  };
};

export const buildTeamSendRuntime = ({
  slot_id,
  runView,
  statusText,
  onStop,
  sessionStopped,
}: BuildTeamSendRuntimeOptions): TeamSendBoxRuntime => {
  const work = runView.slotWorkBySlot[slot_id];
  const queuedCount = getTeamWorkQueuedCount(work);
  const fatalBlock = work?.blocked_reason ? FATAL_BLOCK_REASONS.has(work.blocked_reason) : false;
  // Stopped session: force the recoverable-stopped shape — keep the gate open
  // and suppress the spinner, overriding any residual fatal block or active work.
  const effectiveFatalBlock = sessionStopped ? false : fatalBlock;
  const effectiveActivity = sessionStopped || fatalBlock ? undefined : getActiveTurnActivity(work);
  const effectiveBacklog = sessionStopped || fatalBlock ? undefined : getActiveTurnBacklog(work);
  const stopping = effectiveActivity?.phase === 'stopping';
  const loading = sessionStopped ? false : !fatalBlock && isTeamWorkProcessing(work);
  return {
    loading,
    stopDisabled: stopping,
    prioritizeStatus: stopping || Boolean(effectiveBacklog),
    queuedCount,
    statusText,
    statusTone: resolveTeamWorkStatusTone(work, sessionStopped),
    startedAtMs: effectiveActivity || effectiveBacklog ? null : (work?.active_turn_started_at_ms ?? null),
    runtimeGate: {
      hydrated: true,
      canSendMessage: !effectiveFatalBlock,
      isProcessing: false,
    },
    onStop,
  };
};
