import { ipcBridge } from '@/common';
import type { ChatFileRef } from '@/common/types/chatFile';
import type { IConversationMcpStatus, IProvider, TChatConversation, TProviderWithModel } from '@/common/config/storage';
import { Message, Spin } from '@arco-design/web-react';
import React, { Suspense, useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useAionrsModelSelection } from '@/renderer/pages/conversation/platforms/aionrs/useAionrsModelSelection';
import { isLegacyReadOnlyConversationType } from '@/renderer/pages/conversation/utils/conversationRuntime';
import type { ITeamRunAck } from '@/common/types/team/teamTypes';
import {
  buildTeamRetryStartHandler,
  buildTeamSendRuntime,
  buildTeamStopHandler,
  buildTeamWorkStatusText,
  formatTeamClockTime,
  formatTeamElapsedDuration,
  getActiveTurnActivity,
  getActiveTurnBacklog,
  isTeamWorkStopping,
} from './teamSendRuntime';
import type { TeamSendBoxRuntime } from './teamSendRuntime';
import type { TeamRunReconcileResult, TeamRunViewState, TeamStopTarget } from '../hooks/useTeamRunView';
import TeamChatEmptyState from './TeamChatEmptyState';
import { useTeamTabs } from '@/renderer/pages/team/hooks/TeamTabsContext';
import { usePresetAssistantInfo } from '@/renderer/hooks/agent/usePresetAssistantInfo';
import { resolveConversationBackend } from '@/renderer/pages/conversation/utils/conversationAssistantIdentity';

const AcpChat = React.lazy(() => import('@/renderer/pages/conversation/platforms/acp/AcpChat'));
const AionrsChat = React.lazy(() => import('@/renderer/pages/conversation/platforms/aionrs/AionrsChat'));
const LegacyReadOnlyConversation = React.lazy(
  () => import('@/renderer/pages/conversation/platforms/legacy/LegacyReadOnlyConversation')
);

// Narrow to Aionrs conversations so model field is always available
type AionrsConversation = Extract<TChatConversation, { type: 'aionrs' }>;
type TeamSendOverride = (payload: { input: string; files: ChatFileRef[] }) => Promise<void>;
type TeamConversationCapabilitySnapshot = {
  skills?: string[];
  mcp_servers?: string[];
  mcp_statuses?: IConversationMcpStatus[];
};
const EMPTY_TEAM_RUN_VIEW: TeamRunViewState = {
  activeRun: undefined,
  childTurnsBySlot: {},
  slotWorkBySlot: {},
  sessionStopped: false,
};

const resolveAssistantDisplayName = (
  conversation: TChatConversation,
  presetAssistantName: string | null,
  explicitAssistantName?: string
): string | undefined => {
  if (presetAssistantName) return presetAssistantName;
  const trimmedExplicitAssistantName = explicitAssistantName?.trim();
  if (trimmedExplicitAssistantName) return trimmedExplicitAssistantName;
  const extraAgentName = (conversation.extra as { agent_name?: string } | undefined)?.agent_name;
  if (extraAgentName?.trim()) return extraAgentName.trim();
  return undefined;
};

/** Aionrs sub-component manages model selection state without adding a ChatLayout wrapper */
const AionrsTeamChat: React.FC<{
  conversation: AionrsConversation;
  emptySlot?: React.ReactNode;
  assistant_name?: string;
  teamSendMessage?: TeamSendOverride;
  teamRuntime?: ReturnType<typeof buildTeamSendRuntime>;
  contextUsageMode?: 'single' | 'team';
  compactionCount?: number;
  loadedSkills?: string[];
  loadedMcpServers?: string[];
  loadedMcpStatuses?: IConversationMcpStatus[];
}> = ({
  conversation,
  emptySlot,
  assistant_name,
  teamSendMessage,
  teamRuntime,
  contextUsageMode,
  compactionCount,
  loadedSkills,
  loadedMcpServers,
  loadedMcpStatuses,
}) => {
  const onSelectModel = useCallback(
    async (_provider: IProvider, modelName: string) => {
      const selected = { ..._provider, use_model: modelName } as TProviderWithModel;
      const ok = await ipcBridge.conversation.update.invoke({ id: conversation.id, updates: { model: selected } });
      return Boolean(ok);
    },
    [conversation.id]
  );

  const modelSelection = useAionrsModelSelection({ initialModel: conversation.model, onSelectModel });

  return (
    <AionrsChat
      conversation_id={conversation.id}
      workspace={conversation.extra.workspace}
      modelSelection={modelSelection}
      emptySlot={emptySlot}
      agent_name={assistant_name}
      teamSendMessage={teamSendMessage}
      teamRuntime={teamRuntime}
      contextUsageMode={contextUsageMode}
      compactionCount={compactionCount}
      loadedSkills={loadedSkills}
      loadedMcpServers={loadedMcpServers}
      loadedMcpStatuses={loadedMcpStatuses}
    />
  );
};

type TeamChatViewProps = {
  conversation: TChatConversation;
  hideSendBox?: boolean;
  /** When set, shows the team greeting empty state */
  team_id?: string;
  slot_id?: string;
  assistant_name?: string;
  assistant_backend?: string;
  agent_icon?: string;
  isLeader?: boolean;
  awaitingContextReset?: boolean;
  compactionCount?: number;
  contextResetEpoch?: number;
  lastAutoIdleResetAtMs?: number | null;
  teamSnapshotSeq?: number;
  teamRunView?: TeamRunViewState;
  onTeamRunAck?: (ack: ITeamRunAck) => void;
  onRunStateStale?: () => Promise<TeamRunReconcileResult>;
  onTeamSlotPaused?: (target: TeamStopTarget) => void;
  getLatestRunView?: () => TeamRunViewState;
};

/**
 * Routes to the correct platform chat component based on conversation type.
 * Does NOT wrap in ChatLayout — that is done by the parent TeamPage.
 */
const TeamChatView: React.FC<TeamChatViewProps> = ({
  conversation,
  hideSendBox,
  team_id,
  slot_id,
  assistant_name,
  assistant_backend,
  agent_icon,
  isLeader,
  awaitingContextReset = false,
  compactionCount = 0,
  contextResetEpoch,
  lastAutoIdleResetAtMs,
  teamSnapshotSeq,
  teamRunView = EMPTY_TEAM_RUN_VIEW,
  onTeamRunAck,
  onRunStateStale,
  onTeamSlotPaused,
  getLatestRunView,
}) => {
  const { t } = useTranslation();
  const { activeSlotId, switchTab } = useTeamTabs();
  const { info: presetAssistantInfo } = usePresetAssistantInfo(conversation);
  const stopInFlightKeysRef = useRef<Set<string>>(new Set());

  const capabilitySnapshot = conversation.extra as TeamConversationCapabilitySnapshot | undefined;
  // Single source of truth for the team greeting. Each *Chat simply forwards
  // `emptySlot` to MessageList. The empty state can derive preset assistant
  // details from the shared SWR-cached conversation record, but it should
  // prefer the assistant identity already carried by the team runtime.
  const resolvedHideSendBox = hideSendBox || isLegacyReadOnlyConversationType(conversation.type);
  const emptySlot = team_id ? (
    <TeamChatEmptyState
      conversation_id={conversation.id}
      assistant_name={assistant_name}
      assistant_backend={assistant_backend}
      icon={agent_icon}
      isLeader={isLeader}
    />
  ) : undefined;
  const teamSendMessage = useCallback<TeamSendOverride>(
    async ({ input, files }) => {
      if (!team_id) throw new Error('Missing team id for team send');
      if (isLeader) {
        const ack = await ipcBridge.team.sendMessage.invoke({ team_id, input, files });
        onTeamRunAck?.(ack);
        return;
      }
      if (!slot_id) throw new Error('Missing slot id for team agent send');
      const ack = await ipcBridge.team.sendMessageToAgent.invoke({ team_id, slot_id, input, files });
      onTeamRunAck?.(ack);
    },
    [isLeader, onTeamRunAck, slot_id, team_id]
  );
  const teamSendMessageOverride = team_id ? teamSendMessage : undefined;
  const resolvedAssistantBackend =
    resolveConversationBackend(conversation, assistant_backend || presetAssistantInfo?.backend) || 'claude';
  const resolvedAssistantName = resolveAssistantDisplayName(
    conversation,
    presetAssistantInfo?.name ?? null,
    assistant_name
  );
  const slotWork = slot_id ? teamRunView.slotWorkBySlot[slot_id] : undefined;
  const activeActivity = !teamRunView.sessionStopped ? getActiveTurnActivity(slotWork) : undefined;
  const activeBacklog = !teamRunView.sessionStopped ? getActiveTurnBacklog(slotWork) : undefined;
  const needsLiveActivityTick =
    activeActivity?.phase === 'tool_running' || activeActivity?.phase === 'quiet' || Boolean(activeBacklog);
  const [, setActivityTick] = useState(0);
  useEffect(() => {
    if (!needsLiveActivityTick) return;
    const timer = setInterval(() => {
      setActivityTick((tick) => tick + 1);
    }, 1000);
    return () => clearInterval(timer);
  }, [needsLiveActivityTick, activeActivity?.phase, activeActivity?.since_ms, activeBacklog?.oldest_queued_at_ms]);

  const effectiveNowMs = Date.now();
  const durationUnits = {
    hour: t('team.work.hourShort', { defaultValue: 'h' }),
    minute: t('common.unit.minute_short', { defaultValue: 'm' }),
    second: t('common.unit.second_short', { defaultValue: 's' }),
  };

  // Prefer the event-driven stopped flag so the prompt shows even when the stale
  // slot has no `blocked_reason`; fall back to slot-derived status text otherwise.
  const teamWorkStatusText = teamRunView.sessionStopped
    ? t('team.work.sessionStopped', { defaultValue: 'The team session has stopped.' })
    : buildTeamWorkStatusText(
        slotWork,
        {
          processing: () => t('conversation.chat.processing', { defaultValue: 'Processing…' }),
          processingWithQueued: (count) =>
            t('team.work.processingWithQueued', {
              count,
              defaultValue: `Processing… ${count} queued`,
            }),
          runtimeStarting: () =>
            t('team.work.runtimeStarting', { defaultValue: 'Waiting for this assistant to start…' }),
          runtimeFailed: () => t('team.work.runtimeFailed', { defaultValue: 'This assistant failed to start.' }),
          removing: () => t('team.work.removing', { defaultValue: 'Removing this assistant…' }),
          sessionStopped: () => t('team.work.sessionStopped', { defaultValue: 'The team session has stopped.' }),
          formatDuration: (seconds) => formatTeamElapsedDuration(seconds, durationUnits),
          formatClockTime: (timestampMs) => formatTeamClockTime(timestampMs, effectiveNowMs),
          toolFallback: () => t('team.work.toolFallback', { defaultValue: 'tool' }),
          toolRunning: (tool, duration) =>
            t('team.work.toolRunning', {
              tool,
              duration,
              defaultValue: 'Waiting for {{tool}}, {{duration}} elapsed',
            }),
          toolRunningWithQueued: (tool, duration, count) =>
            t('team.work.toolRunningWithQueued', {
              tool,
              duration,
              count,
              defaultValue: 'Waiting for {{tool}}, {{duration}} elapsed, {{count}} queued',
            }),
          quiet: (duration) =>
            t('team.work.quiet', {
              duration,
              defaultValue: 'No progress for {{duration}}',
            }),
          quietWithAutoStop: (duration, time) =>
            t('team.work.quietWithAutoStop', {
              duration,
              time,
              defaultValue: 'No progress for {{duration}}, will auto-stop at {{time}}',
            }),
          waitingUser: () => t('team.work.waitingUser', { defaultValue: 'Waiting for your confirmation' }),
          waitingUserWithQueued: (count) =>
            t('team.work.waitingUserWithQueued', {
              count,
              defaultValue: 'Waiting for your confirmation, {{count}} queued',
            }),
          leadBacklog: (count, minutes) =>
            t('team.work.leadBacklog', {
              count,
              minutes,
              defaultValue:
                '{{count}} message(s) waiting in queue, longest wait {{minutes}} min (click Stop to release if needed)',
            }),
          stopping: () => t('team.work.stopping', { defaultValue: 'Stopping…' }),
          turnEndedCancelled: () => t('team.work.turnEndedCancelled', { defaultValue: 'Turn stopped.' }),
          turnEndedCancelledWithQueued: (count) =>
            t('team.work.turnEndedCancelledWithQueued', {
              count,
              defaultValue: 'Turn stopped. {{count}} queued message(s) paused.',
            }),
          turnEndedInterrupted: () =>
            t('team.work.turnEndedInterrupted', { defaultValue: 'Turn interrupted by a new instruction.' }),
          turnEndedStalled: () =>
            t('team.work.turnEndedStalled', {
              defaultValue:
                'Previous turn auto-stopped after prolonged silence. Check the output and retry or start a new context if needed.',
            }),
          turnEndedStalledPaused: () =>
            t('team.work.turnEndedStalledPaused', {
              defaultValue:
                'Previous turn auto-stopped after prolonged silence and this member is paused. Check the output, then send a message or start a new context to resume.',
            }),
          turnEndedStalledDelivered: () =>
            t('team.work.turnEndedStalledDelivered', {
              defaultValue:
                'Previous turn auto-stopped after prolonged silence. Work was delivered; verify or start a new context to resume.',
            }),
          turnEndedStalledDeliveredDeferredUnread: () =>
            t('team.work.turnEndedStalledDeliveredDeferredUnread', {
              defaultValue:
                'Previous turn auto-stopped after prolonged silence. Work was delivered; auto context reset was deferred due to unread messages.',
            }),
          turnEndedStalledDeliveredDeferredQueued: () =>
            t('team.work.turnEndedStalledDeliveredDeferredQueued', {
              defaultValue:
                'Previous turn auto-stopped after prolonged silence. Work was delivered; auto context reset was deferred due to queued work.',
            }),
          turnEndedFailed: () =>
            t('team.work.turnEndedFailed', {
              defaultValue: 'Previous turn ended with an error. Check the output and try again.',
            }),
        },
        {
          nowMs: effectiveNowMs,
          awaitingContextReset,
        }
      );
  const isRuntimeFailed = slot_id ? slotWork?.blocked_reason === 'runtime_failed' : false;
  const isStopping = isTeamWorkStopping(slotWork);
  const interruptAndSend =
    team_id && slot_id && !isLeader && slotWork?.active_turn_id && !isStopping
      ? async ({ input, files }: Parameters<NonNullable<TeamSendBoxRuntime['onInterruptSend']>>[0]) => {
          try {
            await ipcBridge.team.interruptAgent.invoke({
              team_id,
              slot_id,
              input,
              files,
              reason: 'leader_intervention',
              queued_policy: 'retain',
            });
          } catch (error) {
            console.error('[TeamChatView] interrupt agent failed', error);
            Message.error(t('team.interruptAgentFailed'));
            throw error;
          }
        }
      : undefined;
  const teamRuntime =
    team_id && slot_id
      ? {
          ...buildTeamSendRuntime({
            slot_id,
            runView: teamRunView,
            statusText: teamWorkStatusText,
            sessionStopped: teamRunView.sessionStopped,
            onStop: buildTeamStopHandler({
              team_id,
              slot_id,
              conversation_id: conversation.id,
              runView: teamRunView,
              pauseSlotWork: (params) => ipcBridge.team.pauseSlotWork.invoke(params),
              stopConversationTurn: (params) => ipcBridge.conversation.stop.invoke(params),
              onStopSucceeded: (target) => onTeamSlotPaused?.(target),
              onStopFailed: () => {
                Message.error(
                  t('team.stopAgentFailed', { defaultValue: 'Failed to stop this agent. Please try again.' })
                );
              },
              onRunStateStale,
              getLatestRunView,
              inFlightKeysRef: stopInFlightKeysRef,
            }),
          }),
          // Only offer "retry start" when this slot's runtime failed; it triggers
          // a directed per-member attach (not warmupSession/ensure_session).
          onRetryStart: isRuntimeFailed ? buildTeamRetryStartHandler({ team_id, slot_id }) : undefined,
          onInterruptSend: interruptAndSend,
          // Focus coordination: the active tab owns its column's sendbox focus,
          // and focusing that sendbox syncs the active tab back.
          isActive: slot_id === activeSlotId,
          onFocus: () => switchTab(slot_id),
        }
      : undefined;
  const content = (() => {
    if (isLegacyReadOnlyConversationType(conversation.type)) {
      return <LegacyReadOnlyConversation key={conversation.id} conversation={conversation} emptySlot={emptySlot} />;
    }

    switch (conversation.type) {
      case 'acp':
      // Antigravity renders through the ACP chat surface here for the same
      // reason it does outside a team: same extra payload, same event stream,
      // same send box. Without this it falls to `default: null` and the
      // teammate shows neither a message list nor an input box.
      case 'antigravity':
        return (
          <AcpChat
            key={conversation.id}
            conversation_id={conversation.id}
            workspace={conversation.extra?.workspace}
            backend={resolvedAssistantBackend}
            session_mode={conversation.extra?.session_mode}
            agent_name={resolvedAssistantName}
            hideSendBox={resolvedHideSendBox}
            emptySlot={emptySlot}
            teamSendMessage={teamSendMessageOverride}
            teamRuntime={teamRuntime}
            contextUsageMode='team'
            compactionCount={compactionCount}
            contextResetEpoch={contextResetEpoch}
            lastAutoIdleResetAtMs={lastAutoIdleResetAtMs}
            teamSnapshotSeq={teamSnapshotSeq}
            loadedSkills={capabilitySnapshot?.skills}
            loadedMcpServers={capabilitySnapshot?.mcp_servers}
            loadedMcpStatuses={capabilitySnapshot?.mcp_statuses}
          />
        );
      case 'aionrs':
        return (
          <AionrsTeamChat
            key={conversation.id}
            conversation={conversation as AionrsConversation}
            emptySlot={emptySlot}
            assistant_name={resolvedAssistantName}
            teamSendMessage={teamSendMessageOverride}
            teamRuntime={teamRuntime}
            contextUsageMode='team'
            compactionCount={compactionCount}
            loadedSkills={capabilitySnapshot?.skills}
            loadedMcpServers={capabilitySnapshot?.mcp_servers}
            loadedMcpStatuses={capabilitySnapshot?.mcp_statuses}
          />
        );
      default:
        return null;
    }
  })();

  return <Suspense fallback={<Spin loading className='flex flex-1 items-center justify-center' />}>{content}</Suspense>;
};

export default TeamChatView;
