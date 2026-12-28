import { Alert, Button, Dropdown, Menu, Message, Modal, Spin, Tooltip } from '@arco-design/web-react';
import { FullScreen, Left, MoreOne, OffScreen, Peoples, Right } from '@icon-park/react';
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import useSWR, { useSWRConfig } from 'swr';
import { useAuth } from '@renderer/hooks/context/AuthContext';
import { useLayoutContext } from '@/renderer/hooks/context/LayoutContext';
import { ipcBridge } from '@/common';
import {
  extractContextResetStateFromOutcome,
  formatContextResetStateIdentity,
  isConfirmedPreClearRejection,
  resolveHonestBindingView,
  type ContextResetState,
  type MergeContextResetOptions,
} from '@/common/types/contextReset';
import type {
  ITeamSlotWork,
  LeaderAutoIdleResetReceipt,
  TeamAssistant,
  TeamAssistantRuleSlotStatus,
  TeamAutoResetBlockedReason,
  TeamContextResetAvailability,
  TeamContextResetCapability,
  TeamContextResetResponse,
  TeamResetDeferredReason,
  TeamSwitchDriverResponse,
  TTeam,
} from '@/common/types/team/teamTypes';
import type { IProvider, TChatConversation, TProviderWithModel } from '@/common/config/storage';
import {
  classifyConfigSetError,
  revalidateAcpConfigOptions,
  useAcpConfigOptions,
} from '@/renderer/hooks/agent/useAcpConfigOptions';
import ChatLayout from '@/renderer/pages/conversation/components/ChatLayout';
import ChatSlider from '@renderer/pages/conversation/components/ChatSlider.tsx';
import { useTeamPendingPermissions } from './hooks/useTeamPendingPermissions';
import { buildTeamRetryStartHandler } from './components/teamSendRuntime';
import AcpModelSelector, { type AcpWarmupStatus } from '@/renderer/components/agent/AcpModelSelector';
import { useAcpRuntimeRestart } from '@/renderer/components/agent/AcpRuntimeRestartButton';
import {
  ContextResetStatusBanner,
  openContextResetConfirmModal,
  presentContextHandoffRetryToast,
  useContextResetStateTracker,
  useStableResetIdempotencyKey,
} from '@/renderer/components/agent/ContextResetControls';
import AionrsModelSelector from '@/renderer/pages/conversation/platforms/aionrs/AionrsModelSelector';
import { useAionrsModelSelection } from '@/renderer/pages/conversation/platforms/aionrs/useAionrsModelSelection';
import { CronJobManager } from '@/renderer/pages/cron';
import { resolveCronJobId } from '@/renderer/pages/cron/cronUtils';
import TeamTabs from './components/TeamTabs';
import TeamChatView from './components/TeamChatView';
import TeamAgentIdentity from './components/TeamAgentIdentity';
import TeamViewToggle from './components/TeamViewToggle';
import TeamSwitchDriverModal from './components/TeamSwitchDriverModal';
import TeamLeaderIdleResetModal from './components/TeamLeaderIdleResetModal';
import { formatMessageTime } from '@/renderer/pages/conversation/Messages/components/MessageText';
import TeamActivityView from './activity/TeamActivityView';
import CrossTeamActivitySection from './activity/CrossTeamActivitySection';
import TeamWarmupOverlay from './components/TeamWarmupOverlay';
import { useTeamViewMode } from './hooks/useTeamViewMode';
import { useTeamWarmup, type TeamWarmupMemberState, type TeamWarmupPhase } from './hooks/useTeamWarmup';
import { useTeamAssistantRules } from './hooks/useTeamAssistantRules';
import { TeamTabsProvider, useTeamTabs } from './hooks/TeamTabsContext';
import { TeamIdentityProvider } from './identity/TeamIdentityContext';
import { TeamPermissionProvider, useTeamPermission } from './hooks/TeamPermissionContext';
import { useTeamSession } from './hooks/useTeamSession';
import { useTeamRunView, type TeamRunViewState } from './hooks/useTeamRunView';
import { formatDriverLabel, isInPlaceSwitchSupportedDriver } from '@/renderer/utils/model/driverModelOptions';
import { getConversationOrNull } from '@/renderer/pages/conversation/utils/conversationCache';
import { useActiveLease } from '@/renderer/pages/conversation/hooks/useActiveLease';
import { resolveTeamWorkspaceView } from './utils/teamWorkspaceView';
import {
  attachHorizontalWheelScroller,
  computeArrowStepScrollLeft,
  computeMinimalRevealScrollLeft,
  getHorizontalScrollOverflow,
  isRtlScrollContainer,
  scrollContainerToLeft,
} from './utils/horizontalWheelScroll';
import { usePreviewContext } from '@/renderer/pages/conversation/Preview';
import { previewScopeKey } from '@/renderer/pages/conversation/Preview/context/previewScope';
import { setCurrentProject } from '@/renderer/pages/conversation/explorer/currentProjectStore';
import { setCurrentConversation } from '@/renderer/pages/conversation/explorer/currentConversationStore';
import { getSnapshotConversationProjectId } from '@/renderer/pages/conversation/GroupedHistory/hooks/useConversationListSync';
import { isBackendHttpError } from '@/common/adapter/httpBridge';

type Props = {
  team: TTeam;
};

const NON_ACP_BACKENDS = new Set(['aionrs', 'openclaw-gateway', 'nanobot', 'remote']);

function isAcpLikeBackend(backend: string | undefined): boolean {
  if (!backend) return false;
  return !NON_ACP_BACKENDS.has(backend);
}

type TeamPageContentProps = {
  team: TTeam;
  teamSnapshotSeq?: number;
  onRenameTeam: (new_name: string) => Promise<boolean>;
  onRefreshTeam: () => Promise<unknown>;
  onSetDeputy: (slot_id: string | null) => Promise<TTeam | undefined>;
  warmupPhase: TeamWarmupPhase;
  warmupRuntimeStatus: Map<string, TeamWarmupMemberState>;
  onRetryWarmup: () => void;
};

const configErrorMessageKey = (error: unknown) => {
  const errorKind = classifyConfigSetError(error);
  if (errorKind === 'command_ack') return 'agent.config.commandAck';
  if (errorKind === 'confirmation_timeout') return 'agent.config.timeout';
  if (errorKind === 'config_update_in_progress') return 'agent.config.busy';
  return 'agent.config.failed';
};

/** Compact aionrs model selector for the agent header */
const AionrsHeaderModelSelector: React.FC<{ conversation_id: string; initialModel?: TProviderWithModel }> = ({
  conversation_id,
  initialModel,
}) => {
  const { t } = useTranslation();
  const teamPermission = useTeamPermission();
  const onSelectModel = useCallback(
    async (_provider: IProvider, modelName: string) => {
      const selected = { ..._provider, use_model: modelName } as TProviderWithModel;
      const ok = await ipcBridge.conversation.update.invoke({ id: conversation_id, updates: { model: selected } });
      return Boolean(ok);
    },
    [conversation_id]
  );
  const modelSelection = useAionrsModelSelection({ initialModel, onSelectModel });
  const runtimeConfig = useAcpConfigOptions({
    conversation_id,
    prepareSetRuntime: teamPermission?.warmupSession,
    configOptionsPort: teamPermission?.configOptionsPort,
    enabled: Boolean(conversation_id),
  });
  const handleThoughtLevelSetOption = useCallback(
    async (optionId: string, value: string) => {
      try {
        const result = await runtimeConfig.setConfigOption(optionId, value);
        Message.success(t('agent.thoughtLevel.switchSuccess'));
        return result;
      } catch (error) {
        Message.error(t(configErrorMessageKey(error)));
        throw error;
      }
    },
    [runtimeConfig, t]
  );
  return (
    <AionrsModelSelector
      selection={modelSelection}
      disabled={runtimeConfig.isConfigOptionBlocked?.('model') ?? false}
      thoughtLevel={runtimeConfig.thoughtLevel}
      setStatus={runtimeConfig.setStatus}
      onSetThoughtLevel={handleThoughtLevelSetOption}
    />
  );
};

const contextResetAvailabilityMessageKey = (availability: TeamContextResetAvailability) => {
  switch (availability) {
    case 'initializing':
      return 'team.agentActions.disabled.initializing' as const;
    case 'busy':
      return 'team.agentActions.disabled.busy' as const;
    case 'dormant':
      return 'team.agentActions.disabled.dormant' as const;
    case 'failed':
      return 'team.agentActions.disabled.failed' as const;
    case 'removing':
      return 'team.agentActions.disabled.removing' as const;
    case 'session_stopped':
      return 'team.agentActions.disabled.sessionStopped' as const;
    case 'unsupported':
      return 'team.agentActions.disabled.unsupported' as const;
    case 'leader_not_targetable':
      return 'team.agentActions.disabled.leaderNotTargetable' as const;
    case 'ready':
      return 'team.agentActions.label' as const;
  }
};

const hasActiveOrQueuedSlotWork = (slotWork?: ITeamSlotWork): boolean => {
  if (!slotWork) return false;
  if (
    slotWork.active_turn_id ||
    slotWork.state === 'running' ||
    slotWork.state === 'starting' ||
    slotWork.active_turn_activity?.phase === 'stopping'
  ) {
    return true;
  }
  // A paused slot without an active turn may retain queued work; allow manual
  // context reset so owners can break the paused+queued deadlock and resume.
  if (slotWork.state === 'paused') {
    return false;
  }
  return (
    slotWork.state === 'queued' ||
    (slotWork.queued_foreground_count ?? 0) > 0 ||
    (slotWork.queued_background_count ?? 0) > 0
  );
};

export const resolveRuntimeActionAvailability = ({
  warmupStatus,
  warmupDisabled,
  slotWork,
  sessionStopped,
  fallbackAvailability,
  slotOperationBusy = false,
}: {
  warmupStatus?: AcpWarmupStatus;
  warmupDisabled: boolean;
  slotWork?: ITeamSlotWork;
  sessionStopped: boolean;
  fallbackAvailability: TeamContextResetAvailability;
  slotOperationBusy?: boolean;
}): TeamContextResetAvailability => {
  if (slotWork?.blocked_reason === 'removing' || fallbackAvailability === 'removing') return 'removing';
  if (
    warmupDisabled ||
    warmupStatus === 'pending' ||
    slotWork?.blocked_reason === 'runtime_starting' ||
    slotWork?.state === 'starting' ||
    fallbackAvailability === 'initializing'
  ) {
    return 'initializing';
  }
  if (slotOperationBusy || hasActiveOrQueuedSlotWork(slotWork) || fallbackAvailability === 'busy') {
    return 'busy';
  }
  if (sessionStopped || slotWork?.blocked_reason === 'session_stopped' || fallbackAvailability === 'session_stopped') {
    return 'session_stopped';
  }
  if (warmupStatus === 'failed' || slotWork?.blocked_reason === 'runtime_failed' || fallbackAvailability === 'failed') {
    return 'failed';
  }
  if (warmupStatus === 'dormant') return 'dormant';
  if (warmupStatus === 'ready') return 'ready';
  return fallbackAvailability;
};

export const resolveSlotContextResetAvailability = ({
  capability,
  warmupStatus,
  warmupDisabled,
  slotWork,
  sessionStopped,
  slotOperationBusy = false,
}: {
  capability: TeamContextResetCapability | undefined;
  warmupStatus?: AcpWarmupStatus;
  warmupDisabled: boolean;
  slotWork?: ITeamSlotWork;
  sessionStopped: boolean;
  slotOperationBusy?: boolean;
}): TeamContextResetAvailability => {
  if (!capability?.supported) {
    return capability?.availability ?? 'unsupported';
  }
  if (capability.availability === 'unsupported' || capability.availability === 'leader_not_targetable') {
    return capability.availability;
  }
  return resolveRuntimeActionAvailability({
    warmupStatus,
    warmupDisabled,
    slotWork,
    sessionStopped,
    fallbackAvailability: capability.availability,
    slotOperationBusy,
  });
};

const runtimeAvailabilityToWarmupStatus = (availability: TeamContextResetAvailability): AcpWarmupStatus => {
  switch (availability) {
    case 'ready':
    case 'busy':
      return 'ready';
    case 'initializing':
      return 'pending';
    case 'failed':
      return 'failed';
    default:
      return 'dormant';
  }
};

const teamWarmupPhaseAvailability = (phase: TeamWarmupPhase): TeamContextResetAvailability => {
  switch (phase) {
    case 'ready':
      return 'ready';
    case 'error':
      return 'failed';
    case 'warming':
      return 'initializing';
  }
};

const contextResetErrorMessageKey = (error: unknown) => {
  if (!isBackendHttpError(error)) return 'team.agentActions.contextReset.failed' as const;
  switch (error.code) {
    case 'TEAM_MEMBER_BUSY':
      return 'team.agentActions.disabled.busy' as const;
    case 'TEAM_MEMBER_RUNTIME_STARTING':
      return 'team.agentActions.disabled.initializing' as const;
    case 'TEAM_MEMBER_DORMANT':
      return 'team.agentActions.disabled.dormant' as const;
    case 'TEAM_MEMBER_RUNTIME_FAILED':
      return 'team.agentActions.disabled.failed' as const;
    case 'TEAM_MEMBER_REMOVING':
      return 'team.agentActions.disabled.removing' as const;
    case 'TEAM_SESSION_STOPPED':
      return 'team.agentActions.disabled.sessionStopped' as const;
    case 'TEAM_MEMBER_UNSUPPORTED':
      return 'team.agentActions.disabled.unsupported' as const;
    case 'TEAM_CONTEXT_RESET_LEADER_NOT_TARGETABLE':
      return 'team.agentActions.disabled.leaderNotTargetable' as const;
    default:
      return 'team.agentActions.contextReset.failed' as const;
  }
};

const deputyErrorMessageKey = (error: unknown) => {
  if (isBackendHttpError(error)) {
    if (error.code === 'TEAM_DEPUTY_TARGET_AWAITING_RESET') {
      return 'team.deputy.errorAwaitingReset' as const;
    }
    if (error.code === 'TEAM_DEPUTY_TARGET_INVALID' || error.status === 422) {
      return 'team.deputy.errorTargetInvalid' as const;
    }
  }
  return 'team.deputy.errorFailed' as const;
};

/**
 * Owner context-reset availability set (`R2` / Ticket 14):
 * In addition to `ready`, desktop owners may initiate context reset in `dormant`,
 * `session_stopped`, and recoverable `failed` states so cold/idle-reclaimed/failed
 * slots can clear stale anchors and reattach cleanly.
 */
const RESETTABLE_TEAM_AVAILABILITIES = new Set<TeamContextResetAvailability>([
  'ready',
  'dormant',
  'session_stopped',
  'failed',
]);

const isTeamContextResetSupported = (capability: TeamContextResetCapability | undefined): boolean =>
  Boolean(
    capability?.supported &&
    capability.availability !== 'unsupported' &&
    capability.availability !== 'leader_not_targetable'
  );

export const isTeamContextResetClickable = (
  capability: TeamContextResetCapability | undefined,
  availability: TeamContextResetAvailability
): boolean => {
  if (!isTeamContextResetSupported(capability)) return false;
  return RESETTABLE_TEAM_AVAILABILITIES.has(availability);
};

const presentTeamContextResetOutcomeToast = (
  outcome: TeamContextResetResponse,
  extractedState: ContextResetState | null,
  memberName: string,
  t: ReturnType<typeof useTranslation>['t']
) => {
  if (outcome.reset_status === 'not_applied') {
    Message.error(t('team.agentActions.contextReset.notApplied'));
    return;
  }
  if (outcome.runtime_status === 'failed') {
    Message.warning(t('team.agentActions.contextReset.partialSuccess', { memberName }));
    return;
  }
  if (outcome.runtime_status === 'dormant') {
    Message.success(t('team.agentActions.contextReset.dormantSuccess', { memberName }));
    return;
  }
  if (extractedState) {
    const bindingView = resolveHonestBindingView(extractedState);
    if (bindingView.kind === 'awaiting_first_turn') {
      Message.info(t('agent.contextReset.toastAwaitingFirstTurn'));
      return;
    }
    Message.success(t('agent.contextReset.toastBound', { sessionId: bindingView.sessionId }));
    return;
  }
  if (outcome.reset_status === 'completed' && outcome.runtime_status === 'ready') {
    Message.success(t('team.agentActions.contextReset.success', { memberName }));
  } else if (outcome.reset_status === 'completed') {
    Message.warning(t('team.agentActions.contextReset.partialSuccess', { memberName }));
  } else {
    Message.error(t('team.agentActions.contextReset.notApplied'));
  }
};

const useLeaderContextReset = ({
  assistant,
  team_id,
  availability,
  observedResetState,
  onRuntimeChanged,
  onResetStateUpdated,
}: {
  assistant: TeamAssistant;
  team_id: string;
  availability: TeamContextResetAvailability;
  observedResetState?: ContextResetState | null;
  onRuntimeChanged: () => Promise<void>;
  onResetStateUpdated: (state: ContextResetState | null | undefined, options?: MergeContextResetOptions) => void;
}) => {
  const { t } = useTranslation();
  const [resetting, setResetting] = useState(false);
  const { getKeyForAttempt, clearKeyAfterSuccess } = useStableResetIdempotencyKey(
    `${team_id}:${assistant.slot_id}:leader`,
    observedResetState
  );
  const capability = assistant.leader_context_reset ?? { supported: false, availability: 'unsupported' as const };
  const supported = Boolean(assistant.conversation_id && isTeamContextResetSupported(capability));
  const clickable = isTeamContextResetClickable(capability, availability);
  const contextResetDisabled = !assistant.conversation_id || !clickable;
  const contextResetDisabledReason = contextResetDisabled
    ? capability.supported
      ? t(contextResetAvailabilityMessageKey(availability))
      : t('team.agentActions.leaderUnsupportedTooltip')
    : undefined;

  const confirmContextReset = useCallback(() => {
    if (contextResetDisabled || resetting) return;
    openContextResetConfirmModal({
      title: t('team.agentActions.contextReset.leaderConfirmTitle', { memberName: assistant.assistant_name }),
      content: t('team.agentActions.contextReset.leaderConfirmContent'),
      okText: t('team.agentActions.contextReset.confirm'),
      cancelText: t('common.cancel'),
      handoffLabel: t('agent.contextReset.handoffLabel'),
      handoffPlaceholder: t('agent.contextReset.handoffPlaceholder'),
      handoffHint: t('agent.contextReset.handoffHint'),
      resolveIdempotencyKey: getKeyForAttempt,
      onSubmit: async ({ handoffPath, idempotencyKey }) => {
        setResetting(true);
        let outcome: TeamContextResetResponse;
        try {
          outcome = await ipcBridge.team.selfResetAgentContext.invoke({
            team_id,
            slot_id: assistant.slot_id,
            ...(handoffPath ? { handoff_path: handoffPath } : {}),
            idempotency_key: idempotencyKey,
          });
        } catch (error) {
          if (isConfirmedPreClearRejection(error)) {
            clearKeyAfterSuccess();
            Message.error(t(contextResetErrorMessageKey(error)));
          } else {
            Message.warning(t('agent.contextReset.outcomeUncertain'));
            void onRuntimeChanged().catch((): void => {});
          }
          setResetting(false);
          return;
        }
        try {
          clearKeyAfterSuccess();
          const nextState = extractContextResetStateFromOutcome(outcome);
          if (nextState) {
            onResetStateUpdated(nextState);
          }
          presentTeamContextResetOutcomeToast(outcome, nextState, assistant.assistant_name, t);
          try {
            await Promise.all([revalidateAcpConfigOptions(assistant.conversation_id), onRuntimeChanged()]);
          } catch {
            // Best-effort post-reset runtime/config refresh.
          }
        } finally {
          setResetting(false);
        }
      },
    });
  }, [
    assistant.assistant_name,
    assistant.conversation_id,
    assistant.slot_id,
    clearKeyAfterSuccess,
    contextResetDisabled,
    getKeyForAttempt,
    onResetStateUpdated,
    onRuntimeChanged,
    resetting,
    t,
    team_id,
  ]);

  return {
    supported,
    resetting,
    contextResetDisabled,
    contextResetDisabledReason,
    confirmContextReset,
  };
};

const renderTeamAgentActionContent = (title: React.ReactNode, description: string, reason?: string) => (
  <Tooltip content={reason} disabled={!reason} position='right'>
    <div className='flex min-w-220px flex-col py-2px'>
      <span className='flex items-center gap-6px text-13px'>{title}</span>
      <span className='text-12px text-t-secondary whitespace-normal'>{reason ?? description}</span>
    </div>
  </Tooltip>
);

const useTeammateContextReset = ({
  assistant,
  team_id,
  contextResetAvailability,
  shouldRevalidateAcpConfig,
  observedResetState,
  onRuntimeChanged,
  onResetStateUpdated,
}: {
  assistant: TeamAssistant;
  team_id: string;
  contextResetAvailability: TeamContextResetAvailability;
  shouldRevalidateAcpConfig: boolean;
  observedResetState?: ContextResetState | null;
  onRuntimeChanged: () => Promise<void>;
  onResetStateUpdated: (state: ContextResetState | null | undefined, options?: MergeContextResetOptions) => void;
}) => {
  const { t } = useTranslation();
  const [resetting, setResetting] = useState(false);
  const { getKeyForAttempt, clearKeyAfterSuccess } = useStableResetIdempotencyKey(
    `${team_id}:${assistant.slot_id}:member`,
    observedResetState
  );
  const supported = Boolean(assistant.conversation_id && isTeamContextResetSupported(assistant.context_reset));
  const contextResetDisabled =
    !assistant.conversation_id || !isTeamContextResetClickable(assistant.context_reset, contextResetAvailability);
  const contextResetDisabledReason = contextResetDisabled
    ? t(contextResetAvailabilityMessageKey(contextResetAvailability))
    : undefined;

  const confirmContextReset = useCallback(
    (options?: { initialHandoffPath?: string | null }) => {
      if (contextResetDisabled || resetting) return;
      openContextResetConfirmModal({
        title: t('team.agentActions.contextReset.confirmTitle', { memberName: assistant.assistant_name }),
        content: t('team.agentActions.contextReset.confirmContent'),
        okText: t('team.agentActions.contextReset.confirm'),
        cancelText: t('common.cancel'),
        handoffLabel: t('agent.contextReset.handoffLabel'),
        handoffPlaceholder: t('agent.contextReset.handoffPlaceholder'),
        handoffHint: t('agent.contextReset.handoffHint'),
        initialHandoffPath: options?.initialHandoffPath,
        resolveIdempotencyKey: getKeyForAttempt,
        onSubmit: async ({ handoffPath, idempotencyKey }) => {
          setResetting(true);
          let outcome: TeamContextResetResponse;
          try {
            outcome = await ipcBridge.team.resetAgentContext.invoke({
              team_id,
              slot_id: assistant.slot_id,
              ...(handoffPath ? { handoff_path: handoffPath } : {}),
              idempotency_key: idempotencyKey,
            });
          } catch (error) {
            if (isConfirmedPreClearRejection(error)) {
              clearKeyAfterSuccess();
              Message.error(t(contextResetErrorMessageKey(error)));
            } else {
              Message.warning(t('agent.contextReset.outcomeUncertain'));
              void onRuntimeChanged().catch((): void => {});
            }
            setResetting(false);
            return;
          }
          try {
            clearKeyAfterSuccess();
            const nextState = extractContextResetStateFromOutcome(outcome);
            if (nextState) {
              onResetStateUpdated(nextState);
            }
            presentTeamContextResetOutcomeToast(outcome, nextState, assistant.assistant_name, t);
            try {
              await Promise.all([
                ...(shouldRevalidateAcpConfig ? [revalidateAcpConfigOptions(assistant.conversation_id)] : []),
                onRuntimeChanged(),
              ]);
            } catch {
              // Best-effort post-reset runtime/config refresh.
            }
          } finally {
            setResetting(false);
          }
        },
      });
    },
    [
      assistant.assistant_name,
      assistant.conversation_id,
      assistant.slot_id,
      clearKeyAfterSuccess,
      contextResetDisabled,
      getKeyForAttempt,
      onResetStateUpdated,
      onRuntimeChanged,
      resetting,
      shouldRevalidateAcpConfig,
      t,
      team_id,
    ]
  );

  return {
    supported,
    resetting,
    contextResetDisabled,
    contextResetDisabledReason,
    confirmContextReset,
  };
};

const autoResetBlockedMessageKey = (reason: TeamAutoResetBlockedReason) => {
  switch (reason) {
    case 'missing_path':
      return 'team.contextGovernance.autoResetBlockedMissingPath' as const;
    case 'ambiguous_paths':
      return 'team.contextGovernance.autoResetBlockedAmbiguousPaths' as const;
    case 'unreadable_file':
      return 'team.contextGovernance.autoResetBlockedUnreadableFile' as const;
  }
};

const TeamAwaitingContextResetBanner: React.FC<{
  slotId: string;
  completedModuleSubject?: string | null;
  autoResetBlockedReason?: TeamAutoResetBlockedReason | null;
  autoResetCandidatePaths?: string[];
  resetDeferredReason?: TeamResetDeferredReason | null;
  disabled: boolean;
  disabledReason?: string;
  resetting: boolean;
  onTriggerReset: (options?: { initialHandoffPath?: string | null }) => void;
}> = ({
  slotId,
  completedModuleSubject,
  autoResetBlockedReason,
  autoResetCandidatePaths,
  resetDeferredReason,
  disabled,
  disabledReason,
  resetting,
  onTriggerReset,
}) => {
  const { t } = useTranslation();
  const subject = completedModuleSubject?.trim() || '';
  const candidatePaths = useMemo(
    () => (autoResetCandidatePaths ?? []).map((p) => p.trim()).filter((p) => p.length > 0),
    [autoResetCandidatePaths]
  );
  const isBlocked = Boolean(autoResetBlockedReason);
  const deferredHint =
    !isBlocked && resetDeferredReason
      ? t(
          resetDeferredReason === 'unread'
            ? 'team.contextGovernance.autoResetDeferredUnread'
            : 'team.contextGovernance.autoResetDeferredQueued'
        )
      : undefined;
  const message = autoResetBlockedReason
    ? t(autoResetBlockedMessageKey(autoResetBlockedReason))
    : subject
      ? t('team.contextGovernance.awaitingResetWithSubject', { subject })
      : t('team.contextGovernance.awaitingResetGeneric');
  const buttonLabel = isBlocked
    ? t('team.contextGovernance.autoResetBlockedAction')
    : t('team.contextGovernance.startNewContext');

  return (
    <div
      className='px-12px py-6px shrink-0 border-b border-solid border-[color:var(--border-base)] bg-1'
      data-testid={`team-awaiting-reset-banner-${slotId}`}
      data-blocked-reason={autoResetBlockedReason ?? undefined}
    >
      <Alert
        type={isBlocked ? 'warning' : 'info'}
        showIcon
        content={
          <div className='flex flex-wrap items-center justify-between gap-8px'>
            <div className='flex min-w-0 flex-1 flex-col gap-2px'>
              <span className='text-12px text-t-primary leading-relaxed'>{message}</span>
              {deferredHint && (
                <span
                  className='text-11px text-t-secondary leading-relaxed'
                  data-testid={`team-awaiting-reset-deferred-${slotId}`}
                >
                  {deferredHint}
                </span>
              )}
              {isBlocked && candidatePaths.length > 0 && (
                <span
                  className='text-11px text-t-secondary break-all'
                  data-testid={`team-awaiting-reset-candidates-${slotId}`}
                >
                  {candidatePaths.join(', ')}
                </span>
              )}
            </div>
            <Tooltip content={disabledReason} disabled={!disabledReason}>
              <span className='inline-flex shrink-0'>
                <Button
                  size='mini'
                  type='primary'
                  loading={resetting}
                  disabled={disabled || resetting}
                  data-testid={`team-awaiting-reset-btn-${slotId}`}
                  onClick={() =>
                    onTriggerReset(
                      isBlocked && candidatePaths[0] ? { initialHandoffPath: candidatePaths[0] } : undefined
                    )
                  }
                >
                  {buttonLabel}
                </Button>
              </span>
            </Tooltip>
          </div>
        }
      />
    </div>
  );
};

type CompactionYellowRole = 'leader' | 'deputy' | 'teammate';

const compactionYellowBannerMessageKey = (role: CompactionYellowRole) => {
  switch (role) {
    case 'leader':
      return 'team.contextGovernance.compactionYellowBannerLeader' as const;
    case 'deputy':
      return 'team.contextGovernance.compactionYellowBannerDeputy' as const;
    case 'teammate':
      return 'team.contextGovernance.compactionYellowBanner' as const;
  }
};

const TeamCompactionYellowBanner: React.FC<{
  slotId: string;
  role: CompactionYellowRole;
  compactionCount: number;
  resetSupported: boolean;
  resetDisabled: boolean;
  resetDisabledReason?: string;
  resetting: boolean;
  onTriggerReset: () => void;
  onDismiss: () => void;
}> = ({
  slotId,
  role,
  compactionCount,
  resetSupported,
  resetDisabled,
  resetDisabledReason,
  resetting,
  onTriggerReset,
  onDismiss,
}) => {
  const { t } = useTranslation();

  return (
    <div
      className='px-12px py-6px shrink-0 border-b border-solid border-[color:var(--border-base)] bg-1'
      data-testid={`team-compaction-yellow-banner-${slotId}`}
    >
      <Alert
        type='warning'
        showIcon
        closable
        onClose={onDismiss}
        content={
          <div className='flex flex-wrap items-center justify-between gap-8px'>
            <span className='min-w-0 flex-1 text-12px text-t-primary leading-relaxed'>
              {t(compactionYellowBannerMessageKey(role), { count: compactionCount })}
            </span>
            {resetSupported && (
              <Tooltip content={resetDisabledReason} disabled={!resetDisabledReason}>
                <span className='inline-flex shrink-0'>
                  <Button
                    size='mini'
                    type='primary'
                    loading={resetting}
                    disabled={resetDisabled || resetting}
                    data-testid={`team-compaction-yellow-reset-${slotId}`}
                    onClick={() => onTriggerReset()}
                  >
                    {t('team.contextGovernance.startNewContext')}
                  </Button>
                </span>
              </Tooltip>
            )}
          </div>
        }
      />
    </div>
  );
};

const TeamLeaderAutoIdleResetBanner: React.FC<{
  slotId: string;
  receipt: LeaderAutoIdleResetReceipt;
}> = ({ slotId, receipt }) => {
  const { t } = useTranslation();
  const formattedTime = formatMessageTime(receipt.reset_at_ms);

  return (
    <div
      className='px-12px py-6px shrink-0 border-b border-solid border-[color:var(--border-base)] bg-1'
      data-testid={`team-leader-auto-idle-reset-banner-${slotId}`}
      data-reset-at-ms={String(receipt.reset_at_ms)}
      data-idle-hours={String(receipt.idle_hours)}
    >
      <Alert
        type='info'
        showIcon
        content={
          <span className='text-12px text-t-primary leading-relaxed'>
            {t('team.contextGovernance.leaderAutoIdleResetBanner', {
              time: formattedTime,
              hours: receipt.idle_hours,
            })}
          </span>
        }
      />
    </div>
  );
};

const TeamAgentActions: React.FC<{
  assistant: TeamAssistant;
  effectiveBackend?: string;
  runtimeAvailability: TeamContextResetAvailability;
  showContextReset?: boolean;
  contextResetTitle?: string;
  contextResetDescription?: string;
  contextResetDisabled: boolean;
  contextResetDisabledReason?: string;
  resetting: boolean;
  onConfirmContextReset: () => void;
  showReconnect?: boolean;
  restarting: boolean;
  onRestartRuntime: () => Promise<void>;
  onRuntimeChanged: () => Promise<void>;
  ruleStatus?: TeamAssistantRuleSlotStatus;
  applyingRules?: boolean;
  onApplyRules?: () => void;
  onOpenSwitchDriver?: () => void;
  onOpenLeaderIdleReset?: () => void;
  showDeputyAction?: boolean;
  deputyDisabled?: boolean;
  deputyDisabledReason?: string;
  settingDeputy?: boolean;
  onToggleDeputy?: () => void;
}> = ({
  assistant,
  effectiveBackend,
  runtimeAvailability,
  showContextReset = true,
  contextResetTitle,
  contextResetDescription,
  contextResetDisabled,
  contextResetDisabledReason,
  resetting,
  onConfirmContextReset,
  showReconnect = true,
  restarting,
  onRestartRuntime,
  onRuntimeChanged,
  ruleStatus,
  applyingRules = false,
  onApplyRules,
  onOpenSwitchDriver,
  onOpenLeaderIdleReset,
  showDeputyAction = false,
  deputyDisabled = false,
  deputyDisabledReason,
  settingDeputy = false,
  onToggleDeputy,
}) => {
  const { t } = useTranslation();
  const reconnectDisabled = runtimeAvailability !== 'ready';
  const reconnectDisabledReason = reconnectDisabled
    ? t(contextResetAvailabilityMessageKey(runtimeAvailability))
    : undefined;
  const switchDriverSupported = isInPlaceSwitchSupportedDriver(effectiveBackend ?? assistant.assistant_backend);
  const switchDriverBlockedByState = runtimeAvailability === 'removing' || runtimeAvailability === 'session_stopped';
  const switchDriverDisabled = !switchDriverSupported || switchDriverBlockedByState || restarting || resetting;
  const switchDriverDisabledReason = !switchDriverSupported
    ? t('team.switchDriver.unsupportedTooltip', {
        defaultValue: 'In-place driver switching is only supported for Codex, Antigravity, and Claude slots.',
      })
    : switchDriverBlockedByState
      ? t(contextResetAvailabilityMessageKey(runtimeAvailability))
      : undefined;
  const applyRulesDisabled =
    applyingRules ||
    restarting ||
    resetting ||
    runtimeAvailability === 'removing' ||
    runtimeAvailability === 'session_stopped';
  const applyRulesDisabledReason =
    runtimeAvailability === 'removing' || runtimeAvailability === 'session_stopped'
      ? t(contextResetAvailabilityMessageKey(runtimeAvailability))
      : undefined;
  const hasStaleRules = Boolean(ruleStatus?.stale);
  const applyRulesDescription = hasStaleRules
    ? t('team.rulesSync.staleMenuDescription', {
        defaultValue: 'Assistant rules have updates. Apply now for the next turn without resetting context.',
      })
    : ruleStatus?.pendingDelivery
      ? t('team.rulesSync.pendingDeliveryDescription', {
          defaultValue: 'Latest rules are queued and will take effect on the next turn.',
        })
      : t('team.rulesSync.applyDescription', {
          defaultValue: 'Apply the latest assistant rules on the next turn without resetting context.',
        });

  const confirmReconnect = useCallback(() => {
    if (reconnectDisabled || restarting || resetting || settingDeputy) return;
    Modal.confirm({
      title: t('agent.runtimeRestart.tooltip'),
      content: t('agent.runtimeRestart.confirmContent'),
      okText: t('common.confirm'),
      cancelText: t('common.cancel'),
      onOk: async () => {
        try {
          await onRestartRuntime();
          await onRuntimeChanged();
        } catch {
          // The shared restart action already presents the localized failure.
        }
      },
    });
  }, [onRestartRuntime, onRuntimeChanged, reconnectDisabled, restarting, resetting, settingDeputy, t]);

  const leaderIdleResetDisabled = Boolean(restarting || resetting || runtimeAvailability === 'removing');
  const leaderIdleResetDisabledReason =
    runtimeAvailability === 'removing' ? t(contextResetAvailabilityMessageKey('removing')) : undefined;
  const deputyItemDisabled = Boolean(deputyDisabled || settingDeputy || restarting || resetting);
  const hasAnyAction = Boolean(
    (showDeputyAction && onToggleDeputy) ||
    onApplyRules ||
    onOpenSwitchDriver ||
    onOpenLeaderIdleReset ||
    showReconnect ||
    showContextReset
  );
  if (!hasAnyAction) return null;

  const resolvedContextResetTitle = contextResetTitle ?? t('team.agentActions.contextReset.title');
  const resolvedContextResetDescription = contextResetDescription ?? t('team.agentActions.contextReset.description');

  const menu = (
    <Menu
      onClickMenuItem={(key) => {
        if (key === 'deputy' && showDeputyAction && !deputyItemDisabled) onToggleDeputy?.();
        if (key === 'apply-rules' && !applyRulesDisabled) onApplyRules?.();
        if (key === 'switch-driver' && !switchDriverDisabled) onOpenSwitchDriver?.();
        if (key === 'leader-idle-reset' && !leaderIdleResetDisabled) onOpenLeaderIdleReset?.();
        if (key === 'reconnect' && showReconnect) confirmReconnect();
        if (key === 'context-reset' && showContextReset && !contextResetDisabled && !resetting) {
          onConfirmContextReset();
        }
      }}
    >
      {showDeputyAction && onToggleDeputy && (
        <Menu.Item
          key='deputy'
          disabled={deputyItemDisabled}
          data-testid={`team-agent-action-deputy-${assistant.slot_id}`}
        >
          {renderTeamAgentActionContent(
            assistant.deputy
              ? t('team.deputy.unsetAction', { defaultValue: 'Remove Deputy Leader' })
              : t('team.deputy.setAction', { defaultValue: 'Set as Deputy Leader' }),
            assistant.deputy
              ? t('team.deputy.unsetDescription', {
                  defaultValue: 'Return to regular teammate; daily reports will go back to the Team Leader.',
                })
              : t('team.deputy.setDescription', {
                  defaultValue: 'Coordinate daily tasks and report key milestones to the Team Leader.',
                }),
            deputyDisabledReason
          )}
        </Menu.Item>
      )}
      {onApplyRules && (
        <Menu.Item
          key='apply-rules'
          disabled={applyRulesDisabled}
          data-testid={`team-agent-action-apply-rules-${assistant.slot_id}`}
        >
          {renderTeamAgentActionContent(
            <>
              <span>{t('team.rulesSync.applyLatest', { defaultValue: 'Apply latest rules' })}</span>
              {hasStaleRules ? (
                <span
                  data-testid={`menu-rules-stale-dot-${assistant.slot_id}`}
                  className='inline-block h-7px w-7px rounded-full bg-warning'
                />
              ) : null}
            </>,
            applyRulesDescription,
            applyRulesDisabledReason
          )}
        </Menu.Item>
      )}
      {onOpenSwitchDriver && (
        <Menu.Item
          key='switch-driver'
          disabled={switchDriverDisabled}
          data-testid={`team-agent-action-switch-driver-${assistant.slot_id}`}
        >
          {renderTeamAgentActionContent(
            t('team.switchDriver.actionTitle', { defaultValue: 'Switch driver…' }),
            t('team.switchDriver.actionDescription', {
              defaultValue: 'Switch runtime driver in place while keeping this slot and chat history.',
            }),
            switchDriverDisabledReason
          )}
        </Menu.Item>
      )}
      {onOpenLeaderIdleReset && (
        <Menu.Item
          key='leader-idle-reset'
          disabled={leaderIdleResetDisabled}
          data-testid={`team-agent-action-leader-idle-reset-${assistant.slot_id}`}
        >
          {renderTeamAgentActionContent(
            t('team.leaderIdleReset.menuTitle'),
            t('team.leaderIdleReset.menuDescription'),
            leaderIdleResetDisabledReason
          )}
        </Menu.Item>
      )}
      {showReconnect && (
        <Menu.Item
          key='reconnect'
          disabled={reconnectDisabled || restarting || resetting || settingDeputy}
          data-testid={`team-agent-action-reconnect-${assistant.slot_id}`}
        >
          {renderTeamAgentActionContent(
            t('agent.runtimeRestart.tooltip'),
            t('team.agentActions.reconnectDescription'),
            reconnectDisabledReason
          )}
        </Menu.Item>
      )}
      {showContextReset && (
        <Menu.Item
          key='context-reset'
          disabled={contextResetDisabled || resetting}
          data-testid={`team-agent-action-context-reset-${assistant.slot_id}`}
          style={{ color: 'rgb(var(--danger-6))' }}
        >
          {renderTeamAgentActionContent(
            resolvedContextResetTitle,
            resolvedContextResetDescription,
            contextResetDisabledReason
          )}
        </Menu.Item>
      )}
    </Menu>
  );

  return (
    <Dropdown trigger='click' droplist={menu} position='br' disabled={restarting || resetting || settingDeputy}>
      <Tooltip content={t('team.agentActions.label')}>
        <span className='relative inline-flex'>
          <Button
            type='text'
            size='mini'
            className='h-28px w-28px'
            loading={restarting || resetting || applyingRules || settingDeputy}
            icon={<MoreOne theme='outline' size='14' fill='currentColor' />}
            aria-label={t('team.agentActions.label')}
            data-testid={`team-agent-actions-trigger-${assistant.slot_id}`}
          />
          {hasStaleRules ? (
            <span
              data-testid={`slot-rules-stale-dot-${assistant.slot_id}`}
              aria-label={t('team.rulesSync.staleTooltip', { defaultValue: 'Assistant rules have updates' })}
              className='pointer-events-none absolute top-3px right-3px h-7px w-7px rounded-full bg-warning'
            />
          ) : null}
        </span>
      </Tooltip>
    </Dropdown>
  );
};

/** Fetches conversation for a single assistant and renders TeamChatView */
const AssistantChatSlot: React.FC<{
  assistant: TeamAssistant;
  team_id: string;
  teamSnapshotSeq?: number;
  isLeader: boolean;
  /** 成员身份色（列头名字 / 列身淡底）。 */
  color: string;
  isFullscreen?: boolean;
  onToggleFullscreen?: () => void;
  teamRunView: TeamRunViewState;
  onTeamRunAck: ReturnType<typeof useTeamRunView>['applyAck'];
  onTeamSlotPaused: ReturnType<typeof useTeamRunView>['applyLocalPause'];
  onRunStateStale: ReturnType<typeof useTeamRunView>['reconcile'];
  getLatestRunView: ReturnType<typeof useTeamRunView>['getLatestState'];
  onRefreshTeam: () => Promise<unknown>;
  /** Teammate runtime status observed after subscribing to warmup events. */
  warmupStatus?: AcpWarmupStatus;
  /** Server-derived fallback used when the renderer subscribed after the runtime event. */
  fallbackAvailability: TeamContextResetAvailability;
  /** 整队 warming 期间为 true —— 此时不下发手动触发器。 */
  warmupDisabled?: boolean;
  /** Locally dismissed yellow compaction banner keys (`${team_id}:${slot_id}:${context_reset_epoch}`). */
  dismissedCompactionWarnings: Set<string>;
  onDismissCompactionWarning: (slotEpochKey: string) => void;
  /** Parallel horizontal scroll container ref for top header wheel scrolling. */
  scrollContainerRef?: React.RefObject<HTMLDivElement | null>;
  onHorizontalScroll?: () => void;
  ruleStatus?: TeamAssistantRuleSlotStatus;
  applyingRules?: boolean;
  onApplyRules?: (assistant: TeamAssistant) => void;
  onOpenSwitchDriver?: (assistant: TeamAssistant) => void;
  onOpenLeaderIdleReset?: (assistant: TeamAssistant, effectiveBackend?: string) => void;
  settingDeputy?: boolean;
  settingDeputyForSlot?: boolean;
  onToggleDeputy?: (assistant: TeamAssistant) => void;
}> = ({
  assistant,
  team_id,
  teamSnapshotSeq,
  isLeader,
  color,
  isFullscreen = false,
  onToggleFullscreen,
  teamRunView,
  onTeamRunAck,
  onTeamSlotPaused,
  onRunStateStale,
  getLatestRunView,
  onRefreshTeam,
  warmupStatus,
  fallbackAvailability,
  warmupDisabled,
  dismissedCompactionWarnings,
  onDismissCompactionWarning,
  scrollContainerRef,
  onHorizontalScroll,
  ruleStatus,
  applyingRules = false,
  onApplyRules,
  onOpenSwitchDriver,
  onOpenLeaderIdleReset,
  settingDeputy = false,
  settingDeputyForSlot = false,
  onToggleDeputy,
}) => {
  const { t } = useTranslation();
  const headerRef = useRef<HTMLDivElement>(null);
  const layout = useLayoutContext();
  const teamPermission = useTeamPermission();
  const isMobile = layout?.isMobile ?? false;
  const { data: conversation, mutate: mutateConversation } = useSWR(
    assistant.conversation_id ? ['team-conversation', assistant.conversation_id] : null,
    () => getConversationOrNull(assistant.conversation_id)
  );

  const effectiveBackend =
    assistant.assistant_backend || (conversation?.extra as { backend?: string } | undefined)?.backend;
  const isAionrs = effectiveBackend ? effectiveBackend === 'aionrs' : conversation?.type === 'aionrs';
  const aionrsInitialModel =
    conversation?.type === 'aionrs' ? (conversation.model as TProviderWithModel | undefined) : undefined;
  const initialModelId = (conversation?.extra as { current_model_id?: string })?.current_model_id;
  const isAcpLike =
    isAcpLikeBackend(effectiveBackend) ||
    (!effectiveBackend && (conversation?.type === 'acp' || conversation?.type === 'antigravity'));
  const canReconnectRuntime = Boolean(assistant.conversation_id && !isAionrs && isAcpLike);
  const canResetContext = Boolean(
    assistant.conversation_id && !isLeader && (assistant.context_reset.supported || canReconnectRuntime)
  );
  const showLeaderContextReset = Boolean(isLeader && canReconnectRuntime);
  const showLeaderIdleReset = Boolean(assistant.conversation_id && isLeader && onOpenLeaderIdleReset);
  const showLeaderActions = Boolean(
    assistant.conversation_id &&
    isLeader &&
    (showLeaderContextReset || showLeaderIdleReset || onApplyRules || onOpenSwitchDriver)
  );
  const showTeammateDeputy = Boolean(assistant.conversation_id && !isLeader && onToggleDeputy);
  const showTeammateActions = Boolean(
    assistant.conversation_id &&
    !isLeader &&
    (canResetContext || showTeammateDeputy || onApplyRules || onOpenSwitchDriver)
  );
  const showAgentActions = isLeader ? showLeaderActions : showTeammateActions;
  const cronJobId = resolveCronJobId(conversation?.extra);
  // No model-change handler here on purpose: the team config-option request that
  // switches the runtime also persists the selection onto the roster, so there is
  // no second call to chain. Chaining one used to mean a failure after a
  // successful switch reported the switch itself as failed.
  // Reuse the existing single-teammate attach/warmup path; withhold the trigger
  // while the whole team is warming so manual wake is gated by phase.
  const warmup = useMemo<{ status: AcpWarmupStatus; trigger?: () => Promise<void> }>(
    () => ({
      status: warmupStatus ?? (warmupDisabled ? 'dormant' : runtimeAvailabilityToWarmupStatus(fallbackAvailability)),
      trigger: warmupDisabled ? undefined : buildTeamRetryStartHandler({ team_id, slot_id: assistant.slot_id }),
    }),
    [warmupStatus, fallbackAvailability, warmupDisabled, team_id, assistant.slot_id]
  );
  const slotWork = teamRunView.slotWorkBySlot[assistant.slot_id];
  const teamTarget = useMemo(() => ({ team_id, slot_id: assistant.slot_id }), [assistant.slot_id, team_id]);
  const { restart: restartRuntime, restarting } = useAcpRuntimeRestart({
    conversation_id: canReconnectRuntime ? assistant.conversation_id : '',
    team: teamTarget,
  });
  // Share same-slot in-flight mutations across both the three-dot menu and banner reset triggers.
  const slotOperationBusy = restarting || settingDeputyForSlot;
  const runtimeActionAvailability = resolveRuntimeActionAvailability({
    warmupStatus,
    warmupDisabled: Boolean(warmupDisabled),
    slotWork,
    sessionStopped: teamRunView.sessionStopped,
    fallbackAvailability,
  });
  const contextResetAvailability =
    assistant.role === 'leader'
      ? 'leader_not_targetable'
      : resolveSlotContextResetAvailability({
          capability: assistant.context_reset,
          warmupStatus,
          warmupDisabled: Boolean(warmupDisabled),
          slotWork,
          sessionStopped: teamRunView.sessionStopped,
          slotOperationBusy,
        });
  const leaderCapability = assistant.leader_context_reset ?? { supported: false, availability: 'unsupported' as const };
  const leaderContextResetAvailability = resolveSlotContextResetAvailability({
    capability: leaderCapability,
    warmupStatus,
    warmupDisabled: Boolean(warmupDisabled),
    slotWork,
    sessionStopped: teamRunView.sessionStopped,
    slotOperationBusy,
  });
  const { state: slotContextResetState, applyIncomingState: applySlotContextResetState } = useContextResetStateTracker(
    `${team_id}:${assistant.slot_id}`,
    assistant.context_reset_state
  );
  const [dismissedResetIdentity, setDismissedResetIdentity] = useState<string | null>(null);
  const resetStatusIdentity = slotContextResetState ? formatContextResetStateIdentity(slotContextResetState) : null;
  const isResetStatusBannerVisible = Boolean(slotContextResetState && dismissedResetIdentity !== resetStatusIdentity);
  const handleRuntimeChanged = useCallback(async () => {
    await Promise.all([mutateConversation(), onRunStateStale('context-reset.result'), onRefreshTeam()]);
  }, [mutateConversation, onRefreshTeam, onRunStateStale]);
  const teammateContextReset = useTeammateContextReset({
    assistant,
    team_id,
    contextResetAvailability,
    shouldRevalidateAcpConfig: canReconnectRuntime,
    observedResetState: slotContextResetState,
    onRuntimeChanged: handleRuntimeChanged,
    onResetStateUpdated: applySlotContextResetState,
  });
  const leaderContextReset = useLeaderContextReset({
    assistant,
    team_id,
    availability: leaderContextResetAvailability,
    observedResetState: slotContextResetState,
    onRuntimeChanged: handleRuntimeChanged,
    onResetStateUpdated: applySlotContextResetState,
  });
  const activeContextReset = isLeader ? leaderContextReset : teammateContextReset;
  const compactionCount = Math.max(0, Math.trunc(assistant.compaction_count ?? 0));
  const hasCompactionYellowWarning = assistant.context_warning === 'yellow' || compactionCount >= 2;
  const compactionWarningKey = `${assistant.slot_id}:${assistant.context_reset_epoch ?? 0}`;
  const isCompactionYellowDismissed = dismissedCompactionWarnings.has(`${team_id}:${compactionWarningKey}`);
  const showAwaitingContextResetBanner =
    !isLeader && assistant.awaiting_context_reset === true && !isResetStatusBannerVisible;
  const compactionYellowRole: CompactionYellowRole = isLeader
    ? 'leader'
    : assistant.deputy === true
      ? 'deputy'
      : 'teammate';
  const showCompactionYellowBanner =
    assistant.awaiting_context_reset !== true &&
    !isResetStatusBannerVisible &&
    hasCompactionYellowWarning &&
    !isCompactionYellowDismissed;
  const retryStart = warmup.trigger;
  // A ready runtime may still have queued work held by the reset gate.
  const resumeUnboundHandoff =
    retryStart && slotWork?.blocked_reason === null && !teamRunView.sessionStopped
      ? async () => {
          try {
            await retryStart();
          } catch {
            Message.error(t('agent.contextReset.status.resumeHandoffFailed'));
          } finally {
            await handleRuntimeChanged().catch((): void => {});
          }
        }
      : undefined;
  const handleRetryHandoff = useCallback(
    async ({ handoff_path, idempotency_key }: { handoff_path?: string; idempotency_key: string }): Promise<boolean> => {
      try {
        const outcome = await ipcBridge.team.retryAgentContextHandoff.invoke({
          team_id,
          slot_id: assistant.slot_id,
          ...(handoff_path ? { handoff_path } : {}),
          idempotency_key,
        });
        if (outcome.reset_status === 'not_applied') {
          Message.error(t('agent.contextReset.status.retryFailed'));
          return false;
        }
        const nextState = extractContextResetStateFromOutcome(outcome);
        if (nextState) {
          applySlotContextResetState(nextState);
          presentContextHandoffRetryToast(nextState, t);
        }
        void handleRuntimeChanged().catch((): void => {});
        return true;
      } catch {
        Message.error(t('agent.contextReset.status.retryFailed'));
        return false;
      }
    },
    [applySlotContextResetState, assistant.slot_id, handleRuntimeChanged, t, team_id]
  );
  const handleSkipHandoff = useCallback(
    async ({ idempotency_key }: { idempotency_key: string }): Promise<boolean> => {
      try {
        const outcome = await ipcBridge.team.skipAgentContextHandoff.invoke({
          team_id,
          slot_id: assistant.slot_id,
          idempotency_key,
        });
        if (outcome.reset_status === 'not_applied') {
          Message.error(t('agent.contextReset.status.skipFailed'));
          return false;
        }
        const nextState = extractContextResetStateFromOutcome(outcome);
        if (nextState) applySlotContextResetState(nextState);
        Message.success(t('agent.contextReset.status.skipSuccess'));
        void handleRuntimeChanged().catch((): void => {});
        return true;
      } catch {
        Message.error(t('agent.contextReset.status.skipFailed'));
        return false;
      }
    },
    [applySlotContextResetState, assistant.slot_id, handleRuntimeChanged, t, team_id]
  );
  useEffect(() => {
    const headerEl = headerRef.current;
    if (!headerEl || !scrollContainerRef) return;
    return attachHorizontalWheelScroller(headerEl, {
      getScrollContainer: () => scrollContainerRef.current,
      shouldIgnore: (event) => {
        const target = event.target;
        return (
          target instanceof Element && Boolean(target.closest('.arco-trigger-popup, [role="menu"], [role="listbox"]'))
        );
      },
      onScrolled: onHorizontalScroll,
    });
  }, [onHorizontalScroll, scrollContainerRef]);

  // 抬头不叠身份色底（避免压低彩色名字的可读性）；成员身份仅由抬头里的“彩色名字”承担。
  // 列身体保留极淡身份色底作弱提示，不影响气泡阅读。
  return (
    <div
      className='flex flex-col h-full min-w-0'
      style={{ background: `color-mix(in srgb, ${color} 4%, var(--bg-base))` }}
    >
      <div
        ref={headerRef}
        data-testid={`team-slot-header-${assistant.slot_id}`}
        className='flex items-center justify-between gap-8px px-12px h-40px shrink-0 border-b border-solid border-[color:var(--border-base)] relative z-10 bg-1 min-w-0'
      >
        <TeamAgentIdentity
          assistant_name={assistant.assistant_name}
          assistant_backend={assistant.assistant_backend}
          icon={assistant.icon}
          conversation_id={assistant.conversation_id}
          isLeader={isLeader}
          isDeputy={!isLeader && assistant.deputy === true}
          className='min-w-0 flex-1 overflow-hidden'
          nameClassName='text-13px font-600'
          nameStyle={{ color }}
        />
        <div
          data-testid={`team-slot-header-actions-${assistant.slot_id}`}
          className='flex items-center gap-6px min-w-0 shrink [&_.cron-job-manager-button]:shrink-0'
        >
          {conversation && <CronJobManager conversation_id={conversation.id} cron_job_id={cronJobId} />}
          {!isMobile && assistant.conversation_id && !isAionrs && isAcpLike && (
            <div className='min-w-0 shrink max-w-140px [&_button]:max-w-full [&_button_span]:truncate'>
              <AcpModelSelector
                key={`${assistant.conversation_id}:${assistant.assistant_backend}:${assistant.context_reset_epoch ?? 0}`}
                conversation_id={assistant.conversation_id}
                backend={assistant.assistant_backend}
                initialModelId={initialModelId}
                prepareSetRuntime={teamPermission?.warmupSession}
                configOptionsPort={teamPermission?.configOptionsPort}
                warmup={warmup}
              />
            </div>
          )}
          {!isMobile && isAionrs && assistant.conversation_id && (
            <div className='min-w-0 shrink max-w-140px [&_button]:max-w-full [&_button_span]:truncate'>
              <AionrsHeaderModelSelector
                key={assistant.conversation_id}
                conversation_id={assistant.conversation_id}
                initialModel={aionrsInitialModel}
              />
            </div>
          )}
          {showAgentActions && (
            <div className='shrink-0'>
              <TeamAgentActions
                assistant={assistant}
                effectiveBackend={effectiveBackend}
                runtimeAvailability={runtimeActionAvailability}
                showContextReset={isLeader ? showLeaderContextReset : canResetContext}
                contextResetTitle={isLeader ? t('team.agentActions.leaderResetTitle') : undefined}
                contextResetDescription={isLeader ? t('team.agentActions.leaderResetTooltip') : undefined}
                contextResetDisabled={activeContextReset.contextResetDisabled}
                contextResetDisabledReason={activeContextReset.contextResetDisabledReason}
                resetting={activeContextReset.resetting}
                onConfirmContextReset={activeContextReset.confirmContextReset}
                showReconnect={canReconnectRuntime}
                restarting={restarting}
                onRestartRuntime={restartRuntime}
                onRuntimeChanged={handleRuntimeChanged}
                ruleStatus={ruleStatus}
                applyingRules={applyingRules}
                onApplyRules={onApplyRules ? () => onApplyRules(assistant) : undefined}
                onOpenSwitchDriver={onOpenSwitchDriver ? () => onOpenSwitchDriver(assistant) : undefined}
                onOpenLeaderIdleReset={
                  showLeaderIdleReset && onOpenLeaderIdleReset
                    ? () => onOpenLeaderIdleReset(assistant, effectiveBackend)
                    : undefined
                }
                showDeputyAction={showTeammateDeputy}
                deputyDisabled={settingDeputy || runtimeActionAvailability === 'removing'}
                deputyDisabledReason={
                  runtimeActionAvailability === 'removing'
                    ? t(contextResetAvailabilityMessageKey('removing'))
                    : undefined
                }
                settingDeputy={settingDeputyForSlot}
                onToggleDeputy={showTeammateDeputy && onToggleDeputy ? () => onToggleDeputy(assistant) : undefined}
              />
            </div>
          )}
          {/* 移除入口统一到顶部胶囊（team-tab-remove-*），抬头这里不再重复放 X。 */}
          <div
            data-testid={`team-slot-fullscreen-toggle-${assistant.slot_id}`}
            className='shrink-0 flex items-center justify-center leading-none cursor-pointer hover:bg-[var(--fill-3)] p-4px rd-4px text-[color:var(--color-text-3)] hover:text-[color:var(--color-text-1)] transition-colors'
            onClick={() => onToggleFullscreen?.()}
          >
            {isFullscreen ? <OffScreen size='16' fill='currentColor' /> : <FullScreen size='16' fill='currentColor' />}
          </div>
        </div>
      </div>
      <ContextResetStatusBanner
        state={slotContextResetState}
        onRetryHandoff={handleRetryHandoff}
        onSkipHandoff={handleSkipHandoff}
        onResumeUnboundHandoff={resumeUnboundHandoff}
        startupRetryLabel={t('team.work.retryStart')}
        testIdPrefix={`team-context-reset-banner-${assistant.slot_id}`}
        onDismiss={setDismissedResetIdentity}
      />
      {isLeader && assistant.last_auto_idle_reset && (
        <TeamLeaderAutoIdleResetBanner slotId={assistant.slot_id} receipt={assistant.last_auto_idle_reset} />
      )}
      {showAwaitingContextResetBanner && (
        <TeamAwaitingContextResetBanner
          slotId={assistant.slot_id}
          completedModuleSubject={assistant.completed_module_subject}
          autoResetBlockedReason={assistant.auto_reset_blocked_reason}
          autoResetCandidatePaths={assistant.auto_reset_candidate_paths}
          resetDeferredReason={slotWork?.last_turn_end?.reset_deferred}
          disabled={teammateContextReset.contextResetDisabled}
          disabledReason={teammateContextReset.contextResetDisabledReason}
          resetting={teammateContextReset.resetting}
          onTriggerReset={teammateContextReset.confirmContextReset}
        />
      )}
      {showCompactionYellowBanner && (
        <TeamCompactionYellowBanner
          key={compactionWarningKey}
          slotId={assistant.slot_id}
          role={compactionYellowRole}
          compactionCount={compactionCount}
          resetSupported={activeContextReset.supported}
          resetDisabled={activeContextReset.contextResetDisabled}
          resetDisabledReason={activeContextReset.contextResetDisabledReason}
          resetting={activeContextReset.resetting}
          onTriggerReset={activeContextReset.confirmContextReset}
          onDismiss={() => onDismissCompactionWarning(compactionWarningKey)}
        />
      )}
      <div className='relative flex flex-col flex-1 min-h-0'>
        {conversation ? (
          <TeamChatView
            conversation={conversation as TChatConversation}
            team_id={team_id}
            slot_id={assistant.slot_id}
            assistant_name={assistant.assistant_name}
            assistant_backend={assistant.assistant_backend}
            agent_icon={assistant.icon}
            isLeader={isLeader}
            awaitingContextReset={assistant.awaiting_context_reset === true}
            compactionCount={compactionCount}
            contextResetEpoch={assistant.context_reset_epoch ?? 0}
            lastAutoIdleResetAtMs={assistant.last_auto_idle_reset?.reset_at_ms ?? null}
            teamSnapshotSeq={teamSnapshotSeq}
            teamRunView={teamRunView}
            onTeamRunAck={onTeamRunAck}
            onTeamSlotPaused={onTeamSlotPaused}
            onRunStateStale={() => onRunStateStale('pause.result')}
            getLatestRunView={getLatestRunView}
          />
        ) : (
          <div className='flex flex-1 items-center justify-center'>
            <Spin loading />
          </div>
        )}
      </div>
    </div>
  );
};

/** Inner component that reads active tab from context and renders the chat layout */
const TeamPageContent: React.FC<TeamPageContentProps> = ({
  team,
  teamSnapshotSeq,
  onRenameTeam,
  onRefreshTeam,
  onSetDeputy,
  warmupPhase,
  warmupRuntimeStatus,
  onRetryWarmup,
}) => {
  const { t } = useTranslation();
  const { mutate: globalMutate } = useSWRConfig();
  useActiveLease({ type: 'team', id: team.id });
  const { assistants, activeSlotId, switchTab, colorOf, colorOfConversation } = useTeamTabs();
  const [, messageContext] = Message.useMessage({ maxCount: 1 });
  const {
    statusBySlotId: ruleStatusBySlotId,
    staleCount: staleRuleSlotsCount,
    applyingSlotIds,
    applyingAll: applyingAllRules,
    refreshRulesStatus,
    applySlotRules,
    applyAllRules,
  } = useTeamAssistantRules(team.id);
  const [switchDriverTarget, setSwitchDriverTarget] = useState<TeamAssistant | null>(null);
  const [leaderIdleResetModalTarget, setLeaderIdleResetModalTarget] = useState<{
    leader: TeamAssistant;
    effectiveBackend?: string;
  } | null>(null);
  useEffect(() => {
    setSwitchDriverTarget(null);
    setLeaderIdleResetModalTarget(null);
  }, [team.id]);
  const [settingDeputySlotId, setSettingDeputySlotId] = useState<string | null>(null);
  const settingDeputyRef = useRef(false);
  const [teamActionFeedback, setTeamActionFeedback] = useState<{
    type: 'success' | 'info' | 'warning' | 'error';
    message: string;
    testId: string;
  } | null>(null);

  const scrollContainerRef = useRef<HTMLDivElement>(null);
  const assistantRefs = useRef<Record<string, HTMLDivElement | null>>({});
  const activeSlotIdRef = useRef(activeSlotId);
  activeSlotIdRef.current = activeSlotId;
  const suppressNextAutoScrollRef = useRef<string | null>(null);
  const pendingRevealSlotRef = useRef<string | null>(null);
  const [showLeftArrow, setShowLeftArrow] = useState(false);
  const [showRightArrow, setShowRightArrow] = useState(false);
  const [dismissedCompactionWarnings, setDismissedCompactionWarnings] = useState<Set<string>>(() => new Set());
  const handleDismissCompactionWarning = useCallback(
    (slotEpochKey: string) => {
      const scopedKey = `${team.id}:${slotEpochKey}`;
      setDismissedCompactionWarnings((prev) => {
        if (prev.has(scopedKey)) return prev;
        const next = new Set(prev);
        next.add(scopedKey);
        return next;
      });
    },
    [team.id]
  );
  // 视图模式（并行/单聊），按团队记忆。单聊 = 全屏当前选中成员。
  const [viewMode, setViewMode] = useTeamViewMode(team.id);
  const isSingleView = viewMode === 'single';

  const activeAssistant = assistants.find((assistant) => assistant.slot_id === activeSlotId);
  const leadAssistant = assistants.find((assistant) => assistant.role === 'leader');
  const teamRun = useTeamRunView(team.id);

  // 进团队 warmup：以团队会话整体就绪为闸门（ensureSession resolve = 全员成功）。遮罩覆盖对话区。
  // runtimeStatus 是各成员逐个的真实唤醒信号，用于遮罩头像的「唤醒中→点亮」及失败态定位。
  // 仅在「唤醒进行中」禁用改成员；失败态（error/timeout）要放开，让用户能移除失败成员来自救。
  const isWarmingUp = warmupPhase === 'warming';

  const leaderConversationId = leadAssistant?.conversation_id ?? '';
  const isLeaderAssistant = activeAssistant?.role === 'leader';
  const allConversationIds = useMemo(
    () => assistants.map((assistant) => assistant.conversation_id).filter(Boolean),
    [assistants]
  );
  const runtimeStartingConversationIds = useMemo(
    () =>
      new Set(
        assistants
          .filter((assistant) => teamRun.state.slotWorkBySlot[assistant.slot_id]?.blocked_reason === 'runtime_starting')
          .map((assistant) => assistant.conversation_id)
          .filter(Boolean)
      ),
    [assistants, teamRun.state.slotWorkBySlot]
  );

  // Fetch leader assistant's conversation for the workspace sider. Its
  // project_id (populated by the shared mapper) is the team's project.
  const { data: dispatchConversation, mutate: mutateDispatchConversation } = useSWR(
    leadAssistant?.conversation_id ? ['team-conversation', leadAssistant.conversation_id] : null,
    () => getConversationOrNull(leadAssistant!.conversation_id)
  );
  const leaderConversationIdForProject = leadAssistant?.conversation_id;
  // Prefer the synchronous list-snapshot project id for the leader conversation
  // so switching teams publishes the project immediately. `dispatchConversation`
  // is an async SWR fetch that previously lagged the switch, leaving the prior
  // team's Explorer tree painted until it resolved. Snapshot miss (cold start /
  // row not yet loaded) falls back to the fetched conversation's project_id.
  const snapshotTeamProjectId = leaderConversationIdForProject
    ? getSnapshotConversationProjectId(leaderConversationIdForProject)
    : undefined;
  const teamProjectId =
    snapshotTeamProjectId !== undefined ? snapshotTeamProjectId : (dispatchConversation?.project_id ?? null);

  // Publish the team's project so the Layout-level Explorer host renders it —
  // mirrors conversation/index.tsx (project-scoped, persistent across agent-tab
  // switches; the Explorer host does not remount within the same team/project).
  useEffect(() => {
    setCurrentProject(teamProjectId);
  }, [teamProjectId]);

  // Publish the active member column's conversation id so the Explorer's "add to
  // chat" targets the focused column's send box (activeSlotId defaults to the
  // leader; every column is a real agent conversation). Only meaningful once the
  // team is project-bound (host visible).
  useEffect(() => {
    setCurrentConversation(teamProjectId ? (activeAssistant?.conversation_id ?? null) : null);
  }, [teamProjectId, activeAssistant?.conversation_id]);

  // Backfill catch-up: the leader conversation lazily backfills its project_id on
  // resume and the backend emits one `conversation.listChanged` when it lands;
  // refetch the leader conversation so the populated project_id flows through.
  // (Same responsive path as conversation/index.tsx — no polling.)
  useEffect(() => {
    if (!leaderConversationIdForProject) return;
    return ipcBridge.conversation.listChanged.on((event) => {
      if (event.conversation_id !== leaderConversationIdForProject) return;
      if (event.action !== 'updated' && event.action !== 'created') return;
      void mutateDispatchConversation();
    });
  }, [leaderConversationIdForProject, mutateDispatchConversation]);

  // Use team workspace if specified, otherwise fall back to leader assistant's conversation workspace (temp workspace)
  const teamWorkspaceView = resolveTeamWorkspaceView(
    team.workspace,
    (dispatchConversation?.extra as { workspace?: string } | undefined)?.workspace
  );
  const effectiveWorkspace = teamWorkspaceView.workspacePath;
  // For project teams the file panel is the Layout-level Explorer host (gated on
  // project_id), so ChatLayout's own workspace sider is disabled — mirrors
  // ChatConversation's `workspaceEnabled && !project_id`.
  const workspaceEnabled = teamWorkspaceView.workspaceEnabled && !teamProjectId;
  // Team is "user-picked" only when team.workspace was explicitly set at team
  // creation. Falling back to a leader assistant's auto-temp workspace counts as
  // temporary, mirroring single-chat behavior.
  const isTeamWorkspaceTemporary = teamWorkspaceView.isTemporaryWorkspace;

  // Mirror conversation/index.tsx: close preview only when the isolation scope
  // changes, keep it open when switching between teams that share the same scope.
  // Scope is project (falling back to workspace until the leader conversation's
  // project_id is populated).
  const { closePreviewIfScopeChanged } = usePreviewContext();
  useEffect(() => {
    closePreviewIfScopeChanged(previewScopeKey(teamProjectId, effectiveWorkspace ?? null));
  }, [teamProjectId, effectiveWorkspace, closePreviewIfScopeChanged]);

  const siderTitle = useMemo(
    () => (
      <div className='flex items-center justify-between'>
        <span className='text-16px font-bold text-t-primary'>{t('conversation.workspace.title')}</span>
      </div>
    ),
    [t]
  );

  const sider = useMemo(() => {
    if (!workspaceEnabled || !dispatchConversation) return <div />;
    return <ChatSlider conversation={dispatchConversation} />;
  }, [workspaceEnabled, dispatchConversation]);

  const updateScrollArrows = useCallback(() => {
    const container = scrollContainerRef.current;
    if (!container) return;
    const { canScrollLeft, canScrollRight } = getHorizontalScrollOverflow(container, 10);
    setShowLeftArrow(canScrollLeft);
    setShowRightArrow(canScrollRight);
  }, []);

  useEffect(() => {
    if (viewMode !== 'parallel') return;
    const container = scrollContainerRef.current;
    if (!container) return;
    container.addEventListener('scroll', updateScrollArrows, { passive: true });
    window.addEventListener('resize', updateScrollArrows);
    const observer = new ResizeObserver(updateScrollArrows);
    observer.observe(container);
    updateScrollArrows();
    return () => {
      container.removeEventListener('scroll', updateScrollArrows);
      window.removeEventListener('resize', updateScrollArrows);
      observer.disconnect();
    };
  }, [updateScrollArrows, viewMode]);

  const revealSlotMinimally = useCallback(
    (slot_id: string, behavior: ScrollBehavior = 'smooth'): boolean => {
      const container = scrollContainerRef.current;
      const el = assistantRefs.current[slot_id];
      if (!container || !el) return false;
      const containerRect = container.getBoundingClientRect();
      const itemRect = el.getBoundingClientRect();
      if (itemRect.width <= 0) return false;
      const nextScrollLeft = computeMinimalRevealScrollLeft({
        containerScrollLeft: container.scrollLeft,
        containerClientWidth: container.clientWidth,
        containerScrollWidth: container.scrollWidth,
        containerRectLeft: containerRect.left,
        itemRectLeft: itemRect.left,
        itemRectWidth: itemRect.width,
        isRtl: isRtlScrollContainer(container),
      });
      if (scrollContainerToLeft(container, nextScrollLeft, behavior)) {
        updateScrollArrows();
      }
      return true;
    },
    [updateScrollArrows]
  );

  const flashSlotElement = useCallback((el: HTMLElement) => {
    setTimeout(() => {
      el.style.transition = 'opacity 150ms ease-out';
      el.style.opacity = '0';
      setTimeout(() => {
        el.style.transition = 'opacity 150ms ease-in';
        el.style.opacity = '1';
        setTimeout(() => {
          el.style.transition = '';
        }, 200);
      }, 150);
    }, 200);
  }, []);

  const activateSlotFromPane = useCallback(
    (slot_id: string) => {
      if (activeSlotIdRef.current !== slot_id) {
        suppressNextAutoScrollRef.current = slot_id;
        switchTab(slot_id);
      }
    },
    [switchTab]
  );

  const handleTabClick = useCallback(
    (slot_id: string) => {
      suppressNextAutoScrollRef.current = null;
      pendingRevealSlotRef.current = null;
      switchTab(slot_id);
      // 单聊视图只显示选中成员，无需滚动定位/闪动；并行视图按最小可见位移滚入可视区并闪一下。
      if (isSingleView) return;
      requestAnimationFrame(() => {
        const el = assistantRefs.current[slot_id];
        if (el) {
          revealSlotMinimally(slot_id, 'smooth');
          flashSlotElement(el);
        }
      });
    },
    [flashSlotElement, isSingleView, revealSlotMinimally, switchTab]
  );

  const stepScrollByArrow = useCallback(
    (direction: 'prev' | 'next') => {
      const container = scrollContainerRef.current;
      if (!container) return;
      const containerRect = container.getBoundingClientRect();
      const itemRects = assistants
        .map((assistant) => assistantRefs.current[assistant.slot_id]?.getBoundingClientRect())
        .filter((rect): rect is DOMRect => Boolean(rect && rect.width > 0))
        .map((rect) => ({ left: rect.left, width: rect.width }));
      const nextScrollLeft = computeArrowStepScrollLeft(direction, {
        containerScrollLeft: container.scrollLeft,
        containerClientWidth: container.clientWidth,
        containerScrollWidth: container.scrollWidth,
        containerRectLeft: containerRect.left,
        itemRects,
        isRtl: isRtlScrollContainer(container),
      });
      if (scrollContainerToLeft(container, nextScrollLeft, 'smooth')) {
        updateScrollArrows();
      }
    },
    [assistants, updateScrollArrows]
  );

  const scrollPhysicalLeft = useCallback(() => {
    stepScrollByArrow(isRtlScrollContainer(scrollContainerRef.current) ? 'next' : 'prev');
  }, [stepScrollByArrow]);

  const scrollPhysicalRight = useCallback(() => {
    stepScrollByArrow(isRtlScrollContainer(scrollContainerRef.current) ? 'prev' : 'next');
  }, [stepScrollByArrow]);

  // Every time the page mounts, minimally reveal + flash the active tab
  useEffect(() => {
    if (activeSlotId && assistants.length > 0) {
      const timer = setTimeout(() => {
        const el = assistantRefs.current[activeSlotId];
        if (el) {
          revealSlotMinimally(activeSlotId, 'smooth');
          flashSlotElement(el);
        }
      }, 100);
      return () => clearTimeout(timer);
    }
  }, []); // empty deps = only on mount

  // 并行视图下：当 activeSlotId 因程序化切换而变化（如「告诉 Leader」切到 Leader 或新增成员定位），
  // 以最小可见位移把对应列滚入可视区；窗格内点击/聚焦输入框触发时经 suppressNextAutoScrollRef 保持 0 位移。
  useEffect(() => {
    const suppressedSlot = suppressNextAutoScrollRef.current;
    suppressNextAutoScrollRef.current = null;
    if (isSingleView || !activeSlotId) {
      pendingRevealSlotRef.current = null;
      return;
    }
    if (suppressedSlot === activeSlotId) {
      pendingRevealSlotRef.current = null;
      return;
    }
    if (!revealSlotMinimally(activeSlotId, 'smooth')) {
      pendingRevealSlotRef.current = activeSlotId;
    } else {
      pendingRevealSlotRef.current = null;
    }
  }, [activeSlotId, isSingleView, revealSlotMinimally]);

  useEffect(() => {
    if (isSingleView || !pendingRevealSlotRef.current) return;
    if (revealSlotMinimally(pendingRevealSlotRef.current, 'smooth')) {
      pendingRevealSlotRef.current = null;
    }
  }, [assistants, isSingleView, revealSlotMinimally]);

  // Track pending permission confirmation counts per assistant (requirements 5, 6, 7, 8)
  const { pendingCounts } = useTeamPendingPermissions(team.id, allConversationIds);

  // Build slot_id → pendingCount map for tab badge display
  const slotPendingCounts = useMemo(() => {
    const map = new Map<string, number>();
    for (const assistant of assistants) {
      if (assistant.conversation_id) {
        map.set(assistant.slot_id, pendingCounts[assistant.conversation_id] ?? 0);
      }
    }
    return map;
  }, [assistants, pendingCounts]);

  // warmup 失败的成员 slot 集合：胶囊头像标红。仅在失败态计算（进行中/就绪都无需标红）。
  const warmupFailedSlotIds = useMemo(() => {
    if (warmupPhase !== 'error') return undefined;
    const ids = new Set<string>();
    warmupRuntimeStatus.forEach((state, slot_id) => {
      if (state.status === 'failed') ids.add(slot_id);
    });
    return ids.size > 0 ? ids : undefined;
  }, [warmupPhase, warmupRuntimeStatus]);

  const tabsSlot = useMemo(
    () => (
      <TeamTabs
        onTabClick={handleTabClick}
        pendingCounts={slotPendingCounts}
        warmingUp={isWarmingUp}
        failedSlotIds={warmupFailedSlotIds}
        slotWorkBySlot={teamRun.state.slotWorkBySlot}
      />
    ),
    [handleTabClick, slotPendingCounts, isWarmingUp, warmupFailedSlotIds, teamRun.state.slotWorkBySlot]
  );

  const handleApplySlotRules = useCallback(
    async (targetAssistant: TeamAssistant) => {
      if (!ipcBridge.team?.applyAgentAssistantRules?.invoke) return;
      try {
        const result = await applySlotRules(targetAssistant.slot_id);
        await onRefreshTeam();
        switch (result.outcome) {
          case 'applied':
            setTeamActionFeedback({
              type: 'success',
              testId: 'team-rules-sync-feedback',
              message: t('team.rulesSync.slotApplied', {
                memberName: targetAssistant.assistant_name,
                defaultValue: 'Applied latest assistant rules to {{memberName}} (takes effect on the next turn).',
              }),
            });
            break;
          case 'unchanged':
            setTeamActionFeedback({
              type: 'info',
              testId: 'team-rules-sync-feedback',
              message: t('team.rulesSync.slotUnchanged', {
                memberName: targetAssistant.assistant_name,
                defaultValue: '{{memberName}} is already using the latest assistant rules.',
              }),
            });
            break;
          case 'skipped_no_assistant':
            setTeamActionFeedback({
              type: 'warning',
              testId: 'team-rules-sync-feedback',
              message: t('team.rulesSync.slotSkippedNoAssistant', {
                memberName: targetAssistant.assistant_name,
                defaultValue: 'Skipped {{memberName}}: no assistant is linked to this slot.',
              }),
            });
            break;
          case 'skipped_assistant_deleted':
            setTeamActionFeedback({
              type: 'warning',
              testId: 'team-rules-sync-feedback',
              message: t('team.rulesSync.slotSkippedAssistantDeleted', {
                memberName: targetAssistant.assistant_name,
                defaultValue: 'Skipped {{memberName}}: the linked assistant has been deleted.',
              }),
            });
            break;
        }
      } catch (error) {
        const detail = isBackendHttpError(error) ? error.backendMessage : error instanceof Error ? error.message : '';
        setTeamActionFeedback({
          type: 'error',
          testId: 'team-rules-sync-feedback',
          message: detail
            ? `${t('team.rulesSync.applyFailed', { defaultValue: 'Failed to apply latest assistant rules.' })} (${detail})`
            : t('team.rulesSync.applyFailed', { defaultValue: 'Failed to apply latest assistant rules.' }),
        });
      }
    },
    [applySlotRules, onRefreshTeam, t]
  );

  const handleApplyAllTeamRules = useCallback(async () => {
    if (!ipcBridge.team?.applyTeamAssistantRules?.invoke) return;
    try {
      const result = await applyAllRules();
      await onRefreshTeam();
      setTeamActionFeedback({
        type: result.summary.applied > 0 ? 'success' : 'info',
        testId: 'team-rules-sync-feedback',
        message: t('team.rulesSync.teamSummary', {
          applied: result.summary.applied,
          unchanged: result.summary.unchanged,
          skipped: result.summary.skipped,
          defaultValue:
            'Team rules synced: {{applied}} applied (effective next turn), {{unchanged}} unchanged, {{skipped}} skipped.',
        }),
      });
    } catch (error) {
      const detail = isBackendHttpError(error) ? error.backendMessage : error instanceof Error ? error.message : '';
      setTeamActionFeedback({
        type: 'error',
        testId: 'team-rules-sync-feedback',
        message: detail
          ? `${t('team.rulesSync.applyFailed', { defaultValue: 'Failed to apply latest assistant rules.' })} (${detail})`
          : t('team.rulesSync.applyFailed', { defaultValue: 'Failed to apply latest assistant rules.' }),
      });
    }
  }, [applyAllRules, onRefreshTeam, t]);

  const handleDriverSwitched = useCallback(
    async (response: TeamSwitchDriverResponse, targetAssistant: TeamAssistant) => {
      await Promise.all([
        targetAssistant.conversation_id
          ? globalMutate(['team-conversation', targetAssistant.conversation_id])
          : Promise.resolve(),
        targetAssistant.conversation_id
          ? revalidateAcpConfigOptions(targetAssistant.conversation_id).catch((): void => {})
          : Promise.resolve(),
        teamRun.reconcile('driver-switch.result'),
        onRefreshTeam(),
        refreshRulesStatus(),
      ]);

      const fromLabel = formatDriverLabel(response.from.backend);
      const toLabel = formatDriverLabel(response.to.backend);
      if (response.outcome === 'unchanged') {
        setTeamActionFeedback({
          type: 'info',
          testId: 'team-driver-switch-feedback',
          message: t('team.switchDriver.unchangedNotice', {
            memberName: targetAssistant.assistant_name,
            driver: toLabel,
            defaultValue: '{{memberName}} is already running on {{driver}}.',
          }),
        });
        return;
      }

      if (response.reviewConflicts.length > 0) {
        setTeamActionFeedback({
          type: 'warning',
          testId: 'team-driver-switch-feedback',
          message: t('team.switchDriver.switchedWithConflictsNotice', {
            memberName: targetAssistant.assistant_name,
            fromDriver: fromLabel,
            toDriver: toLabel,
            conflicts: response.reviewConflicts.join('; '),
            defaultValue:
              'Switched {{memberName}} from {{fromDriver}} to {{toDriver}}. Cross-vendor review conflicts: {{conflicts}}',
          }),
        });
        return;
      }

      setTeamActionFeedback({
        type: 'success',
        testId: 'team-driver-switch-feedback',
        message: t('team.switchDriver.switchedNotice', {
          memberName: targetAssistant.assistant_name,
          fromDriver: fromLabel,
          toDriver: toLabel,
          defaultValue: 'Switched {{memberName}} from {{fromDriver}} to {{toDriver}} in place.',
        }),
      });
    },
    [globalMutate, onRefreshTeam, refreshRulesStatus, t, teamRun]
  );

  const canSyncTeamRules = Boolean(ipcBridge.team?.applyTeamAssistantRules?.invoke);
  const canApplySlotRules = Boolean(ipcBridge.team?.applyAgentAssistantRules?.invoke);
  const canSwitchSlotDriver = Boolean(ipcBridge.team?.switchAgentDriver?.invoke);
  const canConfigureLeaderIdleReset = Boolean(
    ipcBridge.team?.getLeaderIdleResetPolicy?.invoke && ipcBridge.team?.setLeaderIdleResetPolicy?.invoke
  );
  const canSetDeputy = Boolean(ipcBridge.team?.setDeputy?.invoke);

  const currentDeputy = useMemo(
    () => assistants.find((assistant) => assistant.role !== 'leader' && assistant.deputy === true) ?? null,
    [assistants]
  );

  const submitSetDeputy = useCallback(
    async (targetAssistant: TeamAssistant, nextSlotId: string | null, previousDeputy: TeamAssistant | null) => {
      if (settingDeputyRef.current) return;
      settingDeputyRef.current = true;
      setSettingDeputySlotId(targetAssistant.slot_id);
      try {
        await onSetDeputy(nextSlotId);
        if (nextSlotId === null) {
          Message.success(
            t('team.deputy.unsetSuccess', {
              memberName: targetAssistant.assistant_name,
              defaultValue: 'Removed Deputy Leader role from {{memberName}}.',
            })
          );
        } else if (previousDeputy && previousDeputy.slot_id !== targetAssistant.slot_id) {
          Message.success(
            t('team.deputy.replaceSuccess', {
              previousName: previousDeputy.assistant_name,
              memberName: targetAssistant.assistant_name,
              defaultValue: 'Switched Deputy Leader to {{memberName}} ({{previousName}} returned to regular teammate).',
            })
          );
        } else {
          Message.success(
            t('team.deputy.setSuccess', {
              memberName: targetAssistant.assistant_name,
              defaultValue: 'Set {{memberName}} as Deputy Leader.',
            })
          );
        }
      } catch (error) {
        Message.error(
          t(deputyErrorMessageKey(error), {
            memberName: targetAssistant.assistant_name,
          })
        );
      } finally {
        settingDeputyRef.current = false;
        setSettingDeputySlotId(null);
      }
    },
    [onSetDeputy, t]
  );

  const handleToggleDeputy = useCallback(
    (targetAssistant: TeamAssistant) => {
      if (settingDeputyRef.current) return;
      if (targetAssistant.role === 'leader') return;

      if (targetAssistant.deputy) {
        void submitSetDeputy(targetAssistant, null, targetAssistant);
        return;
      }

      if (currentDeputy && currentDeputy.slot_id !== targetAssistant.slot_id) {
        const previousDeputy = currentDeputy;
        Modal.confirm({
          title: t('team.deputy.replaceConfirmTitle', { defaultValue: 'Change Deputy Leader' }),
          content: t('team.deputy.replaceConfirmContent', {
            currentName: previousDeputy.assistant_name,
            nextName: targetAssistant.assistant_name,
            defaultValue:
              '{{currentName}} is currently the Deputy Leader. Switch Deputy Leader to {{nextName}}? {{currentName}} will return to a regular teammate.',
          }),
          okText: t('team.deputy.replaceConfirmOk', { defaultValue: 'Switch Deputy' }),
          cancelText: t('common.cancel'),
          onOk: () => submitSetDeputy(targetAssistant, targetAssistant.slot_id, previousDeputy),
        });
        return;
      }

      void submitSetDeputy(targetAssistant, targetAssistant.slot_id, null);
    },
    [currentDeputy, submitSetDeputy, t]
  );

  const headerExtraNode = useMemo(() => {
    const syncButton = canSyncTeamRules ? (
      <Tooltip
        content={t('team.rulesSync.syncAllTooltip', {
          defaultValue: 'Apply the latest assistant rules to all team slots without interrupting context.',
        })}
      >
        <Button
          size='mini'
          type='secondary'
          loading={applyingAllRules}
          disabled={isWarmingUp || applyingAllRules}
          data-testid='team-sync-all-rules-btn'
          onClick={() => void handleApplyAllTeamRules()}
          className='!flex !items-center !gap-6px !rounded-8px'
        >
          <span>{t('team.rulesSync.syncAll', { defaultValue: 'Sync team rules' })}</span>
          {staleRuleSlotsCount > 0 ? (
            <span
              data-testid='team-sync-all-rules-stale-badge'
              className='inline-flex h-16px min-w-16px items-center justify-center rounded-999px bg-warning px-4px text-10px font-600 text-white'
            >
              {staleRuleSlotsCount}
            </span>
          ) : null}
        </Button>
      </Tooltip>
    ) : null;

    const viewToggle = assistants.length > 1 ? <TeamViewToggle value={viewMode} onChange={setViewMode} /> : null;
    if (!syncButton && !viewToggle) return undefined;

    return (
      <div className='flex items-center gap-8px'>
        {syncButton}
        {viewToggle}
      </div>
    );
  }, [
    applyingAllRules,
    assistants.length,
    canSyncTeamRules,
    handleApplyAllTeamRules,
    isWarmingUp,
    setViewMode,
    staleRuleSlotsCount,
    t,
    viewMode,
  ]);

  return (
    <TeamPermissionProvider
      team_id={team.id}
      isLeaderAgent={isLeaderAssistant}
      leaderConversationId={leaderConversationId}
      allConversationIds={allConversationIds}
      runtimeStartingConversationIds={runtimeStartingConversationIds}
    >
      <TeamIdentityProvider colorOfConversation={colorOfConversation}>
        {messageContext}
        <ChatLayout
          title={team.name}
          siderTitle={siderTitle}
          sider={sider}
          workspaceEnabled={workspaceEnabled}
          previewHosted={Boolean(teamProjectId)}
          tabsSlot={tabsSlot}
          conversation_id={activeAssistant?.conversation_id}
          agent_name={undefined}
          workspacePath={effectiveWorkspace}
          isTemporaryWorkspace={isTeamWorkspaceTemporary}
          workspacePreferenceKey={team.id}
          onRenameTitle={onRenameTeam}
          headerExtra={headerExtraNode}
          headerLeading={
            <span className='inline-flex w-16px h-16px items-center justify-center shrink-0 leading-none text-t-primary'>
              <Peoples theme='outline' size='16' fill='currentColor' style={{ lineHeight: 0 }} />
            </span>
          }
        >
          <div className='relative flex flex-col h-full'>
            {teamActionFeedback ? (
              <div
                data-testid={teamActionFeedback.testId}
                className='px-12px py-6px shrink-0 border-b border-solid border-[color:var(--border-base)] bg-1'
              >
                <Alert
                  type={teamActionFeedback.type}
                  showIcon
                  closable
                  onClose={() => setTeamActionFeedback(null)}
                  content={<span className='text-12px text-t-primary'>{teamActionFeedback.message}</span>}
                />
              </div>
            ) : null}
            <CrossTeamActivitySection teamId={team.id} defaultExpanded={viewMode === 'board'} />
            <div className='relative flex flex-1 min-h-0'>
              <TeamWarmupOverlay
                phase={warmupPhase}
                assistants={assistants}
                runtimeStatus={warmupRuntimeStatus}
                colorOf={colorOf}
                onRetry={onRetryWarmup}
              />
              {viewMode === 'board' ? (
                // 看板视图：只读展现全队 mailbox 与 task-board。
                <div className='flex-1 h-full min-w-0'>
                  <TeamActivityView team={team} />
                </div>
              ) : isSingleView ? (
                // 单聊视图：全屏显示当前选中成员（activeSlotId），找不到时回退到 Leader。
                (() => {
                  const assistant =
                    assistants.find((candidate) => candidate.slot_id === activeSlotId) ??
                    leadAssistant ??
                    assistants[0];
                  if (!assistant) return null;
                  const isLeaderSlot = assistant.slot_id === leadAssistant?.slot_id;
                  return (
                    <div className='flex-1 h-full min-w-0'>
                      <AssistantChatSlot
                        key={assistant.slot_id}
                        assistant={assistant}
                        team_id={team.id}
                        teamSnapshotSeq={teamSnapshotSeq}
                        isLeader={isLeaderSlot}
                        color={colorOf(assistant.slot_id)}
                        isFullscreen
                        onToggleFullscreen={() => setViewMode('parallel')}
                        teamRunView={teamRun.state}
                        onTeamRunAck={teamRun.applyAck}
                        onTeamSlotPaused={teamRun.applyLocalPause}
                        onRunStateStale={teamRun.reconcile}
                        getLatestRunView={teamRun.getLatestState}
                        onRefreshTeam={onRefreshTeam}
                        warmupStatus={warmupRuntimeStatus.get(assistant.slot_id)?.status}
                        fallbackAvailability={
                          isLeaderSlot ? teamWarmupPhaseAvailability(warmupPhase) : assistant.context_reset.availability
                        }
                        warmupDisabled={isWarmingUp}
                        dismissedCompactionWarnings={dismissedCompactionWarnings}
                        onDismissCompactionWarning={handleDismissCompactionWarning}
                        ruleStatus={ruleStatusBySlotId.get(assistant.slot_id)}
                        applyingRules={applyingSlotIds.has(assistant.slot_id)}
                        onApplyRules={canApplySlotRules ? (target) => void handleApplySlotRules(target) : undefined}
                        onOpenSwitchDriver={canSwitchSlotDriver ? setSwitchDriverTarget : undefined}
                        onOpenLeaderIdleReset={
                          canConfigureLeaderIdleReset && isLeaderSlot
                            ? (target, backend) =>
                                setLeaderIdleResetModalTarget({ leader: target, effectiveBackend: backend })
                            : undefined
                        }
                        settingDeputy={Boolean(settingDeputySlotId)}
                        settingDeputyForSlot={settingDeputySlotId === assistant.slot_id}
                        onToggleDeputy={canSetDeputy && !isLeaderSlot ? handleToggleDeputy : undefined}
                      />
                    </div>
                  );
                })()
              ) : (
                <>
                  {showLeftArrow && (
                    <div
                      data-testid='team-scroll-arrow-left'
                      // 避开 40px 工位顶栏（h-40px），防止窄并排视图下遮挡顶栏左端入口
                      className='absolute left-0 top-40px bottom-0 w-48px z-20 flex items-center justify-center cursor-pointer opacity-80 hover:opacity-100 transition-opacity'
                      style={{ background: 'linear-gradient(90deg, var(--color-bg-1) 40%, transparent)' }}
                      onClick={scrollPhysicalLeft}
                    >
                      <div
                        className='w-32px h-32px rd-full flex items-center justify-center'
                        style={{ background: 'rgba(0,0,0,0.5)', lineHeight: 0 }}
                      >
                        <Left size='24' fill='#fff' />
                      </div>
                    </div>
                  )}
                  <div
                    ref={scrollContainerRef}
                    data-testid='team-slots-scroll-container'
                    className='flex h-full w-full overflow-x-auto overflow-y-hidden [scrollbar-width:none]'
                  >
                    {assistants.map((assistant, index) => {
                      const isSingle = assistants.length <= 2;
                      const isLeaderSlot = assistant.slot_id === leadAssistant?.slot_id;
                      const isLastColumn = index === assistants.length - 1;
                      return (
                        <div
                          key={assistant.slot_id}
                          ref={(el) => {
                            assistantRefs.current[assistant.slot_id] = el;
                          }}
                          data-slot-id={assistant.slot_id}
                          data-role={isLeaderSlot ? 'leader' : 'member'}
                          onPointerDownCapture={() => activateSlotFromPane(assistant.slot_id)}
                          onClickCapture={() => activateSlotFromPane(assistant.slot_id)}
                          onFocusCapture={() => activateSlotFromPane(assistant.slot_id)}
                          // 列间灰色隔离线：除最后一列外，右侧加一条分隔线，避免多列浅底粘连看不清边界。
                          className={`relative h-full ${isLastColumn ? '' : 'border-e border-solid border-[color:var(--border-base)]'}`}
                          style={{
                            // Always flex-grow to fill available space; each slot starts at 400px
                            // basis so the layout is stable, but spare room is distributed evenly
                            // instead of leaving empty gaps to the right. When the team is wider
                            // than the viewport we preserve the 400px floor (prevents shrinking
                            // into unreadable cards) so horizontal scroll kicks in naturally.
                            flex: '1 1 400px',
                            minWidth: isSingle ? '240px' : '400px',
                          }}
                        >
                          <AssistantChatSlot
                            assistant={assistant}
                            team_id={team.id}
                            teamSnapshotSeq={teamSnapshotSeq}
                            isLeader={isLeaderSlot}
                            color={colorOf(assistant.slot_id)}
                            onToggleFullscreen={() => {
                              switchTab(assistant.slot_id);
                              setViewMode('single');
                            }}
                            teamRunView={teamRun.state}
                            onTeamRunAck={teamRun.applyAck}
                            onTeamSlotPaused={teamRun.applyLocalPause}
                            onRunStateStale={teamRun.reconcile}
                            getLatestRunView={teamRun.getLatestState}
                            onRefreshTeam={onRefreshTeam}
                            warmupStatus={warmupRuntimeStatus.get(assistant.slot_id)?.status}
                            fallbackAvailability={
                              isLeaderSlot
                                ? teamWarmupPhaseAvailability(warmupPhase)
                                : assistant.context_reset.availability
                            }
                            warmupDisabled={isWarmingUp}
                            dismissedCompactionWarnings={dismissedCompactionWarnings}
                            onDismissCompactionWarning={handleDismissCompactionWarning}
                            scrollContainerRef={scrollContainerRef}
                            onHorizontalScroll={updateScrollArrows}
                            ruleStatus={ruleStatusBySlotId.get(assistant.slot_id)}
                            applyingRules={applyingSlotIds.has(assistant.slot_id)}
                            onApplyRules={canApplySlotRules ? (target) => void handleApplySlotRules(target) : undefined}
                            onOpenSwitchDriver={canSwitchSlotDriver ? setSwitchDriverTarget : undefined}
                            onOpenLeaderIdleReset={
                              canConfigureLeaderIdleReset && isLeaderSlot
                                ? (target, backend) =>
                                    setLeaderIdleResetModalTarget({ leader: target, effectiveBackend: backend })
                                : undefined
                            }
                            settingDeputy={Boolean(settingDeputySlotId)}
                            settingDeputyForSlot={settingDeputySlotId === assistant.slot_id}
                            onToggleDeputy={canSetDeputy && !isLeaderSlot ? handleToggleDeputy : undefined}
                          />
                        </div>
                      );
                    })}
                  </div>
                  {showRightArrow && (
                    <div
                      data-testid='team-scroll-arrow-right'
                      // 避开 40px 工位顶栏（h-40px），防止窄并排视图下遮挡顶栏右端操作与全屏按钮
                      className='absolute right-0 top-40px bottom-0 w-48px z-20 flex items-center justify-center cursor-pointer opacity-80 hover:opacity-100 transition-opacity'
                      style={{ background: 'linear-gradient(270deg, var(--color-bg-1) 40%, transparent)' }}
                      onClick={scrollPhysicalRight}
                    >
                      <div
                        className='w-32px h-32px rd-full flex items-center justify-center'
                        style={{ background: 'rgba(0,0,0,0.5)', lineHeight: 0 }}
                      >
                        <Right size='24' fill='#fff' />
                      </div>
                    </div>
                  )}
                </>
              )}
            </div>
          </div>
        </ChatLayout>
        <TeamSwitchDriverModal
          visible={Boolean(switchDriverTarget)}
          teamId={team.id}
          assistant={switchDriverTarget}
          onClose={() => setSwitchDriverTarget(null)}
          onSwitched={handleDriverSwitched}
        />
        <TeamLeaderIdleResetModal
          visible={Boolean(leaderIdleResetModalTarget)}
          teamId={team.id}
          leader={leaderIdleResetModalTarget?.leader ?? null}
          effectiveBackend={leaderIdleResetModalTarget?.effectiveBackend}
          onClose={() => setLeaderIdleResetModalTarget(null)}
        />
      </TeamIdentityProvider>
    </TeamPermissionProvider>
  );
};

const TeamPage: React.FC<Props> = ({ team }) => {
  const { t } = useTranslation();
  const { phase: warmupPhase, runtimeStatus: warmupRuntimeStatus, retry: retryWarmup } = useTeamWarmup(team.id);
  const {
    effectiveTeam,
    teamSnapshotSeq,
    statusMap,
    membershipMutationBusy,
    addAssistant,
    renameAssistant,
    removeAssistant,
    setDeputy,
    mutateTeam,
  } = useTeamSession(team, warmupPhase);
  const { user } = useAuth();
  const { mutate: globalMutate } = useSWRConfig();
  const defaultSlotId = effectiveTeam.assistants[0]?.slot_id ?? '';

  const handleRemoveAssistantWithConfirm = useCallback(
    (slot_id: string) => {
      if (membershipMutationBusy) return;

      const doRemoveAssistant = async () => {
        try {
          await removeAssistant(slot_id);
          Message.success(t('common.deleteSuccess'));
        } catch (error) {
          Message.error(String(error));
        }
      };
      // 移除成员一律二次确认；成员正在工作中时用更强的措辞提示会打断其工作。
      const status = statusMap.get(slot_id)?.status;
      const isActive = status === 'active';
      Modal.confirm({
        title: t('team.removeAgent.confirmTitle', { defaultValue: 'Remove team member' }),
        content: isActive
          ? t('team.removeAgent.confirmContentActive', {
              defaultValue: 'This member is working. Remove it anyway? Its current work will be interrupted.',
            })
          : t('team.removeAgent.confirmContent', { defaultValue: 'Remove this member from the team?' }),
        okButtonProps: { status: 'danger' },
        onOk: doRemoveAssistant,
      });
    },
    [membershipMutationBusy, statusMap, removeAssistant, t]
  );

  const handleRenameTeam = useCallback(
    async (new_name: string): Promise<boolean> => {
      try {
        await ipcBridge.team.renameTeam.invoke({ id: team.id, name: new_name });
        await mutateTeam();
        await globalMutate(`teams/${user?.id ?? 'system_default_user'}`);
        return true;
      } catch (error) {
        console.error('Failed to rename team:', error);
        return false;
      }
    },
    [team.id, mutateTeam, globalMutate, user]
  );

  return (
    <TeamTabsProvider
      assistants={effectiveTeam.assistants}
      statusMap={statusMap}
      defaultActiveSlotId={defaultSlotId}
      team_id={effectiveTeam.id}
      addAssistant={addAssistant}
      renameAssistant={renameAssistant}
      removeAssistant={handleRemoveAssistantWithConfirm}
      membershipMutationBusy={membershipMutationBusy}
    >
      <TeamPageContent
        team={effectiveTeam}
        teamSnapshotSeq={teamSnapshotSeq}
        onRenameTeam={handleRenameTeam}
        onRefreshTeam={mutateTeam}
        onSetDeputy={setDeputy}
        warmupPhase={warmupPhase}
        warmupRuntimeStatus={warmupRuntimeStatus}
        onRetryWarmup={retryWarmup}
      />
    </TeamTabsProvider>
  );
};

export default TeamPage;
