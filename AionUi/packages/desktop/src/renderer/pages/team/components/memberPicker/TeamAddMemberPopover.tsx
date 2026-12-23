import { refreshModelPicker } from '@/renderer/utils/model/refreshModelPicker';
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Alert, Button, Message, Select, Tag } from '@arco-design/web-react';
import { useTranslation } from 'react-i18next';
import { ipcBridge } from '@/common';
import type { TeamAssistant, TeamDriverOption } from '@/common/types/team/teamTypes';
import type { TeamAssistantInput } from '@/common/adapter/teamMapper';
import { getConversationCreateErrorMessage } from '@renderer/pages/conversation/utils/conversationCreateError';
import { getSendBoxDraftHook } from '@renderer/hooks/chat/useSendBoxDraft';
import { useDriverModelCatalog } from '@/renderer/hooks/agent/useDriverModelCatalog';
import {
  ASSISTANT_DEFAULT_DRIVER_VALUE,
  buildFallbackTeamDriverOptions,
  formatDriverLabel,
  resolveDefaultTeamDriverSelection,
  allowsCustomModelCreation,
  resolveDriverModelOptions,
  resolveTeamBackendOverride,
  resolveTeamModelDriverId,
} from '@/renderer/utils/model/driverModelOptions';
import { useTeamAssistantOptions } from '../../hooks/useTeamAssistantOptions';
import { useTeamTabs } from '../../hooks/TeamTabsContext';
import type { TeamAssistantOption } from '../assistantSelectUtils';
import TeamAssistantPickerDropdown from './TeamAssistantPickerDropdown';

const AUTO_MODEL_VALUE = '__AUTO__';

const useAcpDraft = getSendBoxDraftHook('acp', { _type: 'acp', atPath: [], content: '', uploadFile: [] });
const useAionrsDraft = getSendBoxDraftHook('aionrs', { _type: 'aionrs', atPath: [], content: '', uploadFile: [] });

type Props = {
  children: React.ReactElement;
  disabled?: boolean;
};

const getPopoverSelectContainer = (node: HTMLElement) => node.parentElement ?? document.body;

const TeamAddMemberPopover: React.FC<Props> = ({ children, disabled = false }) => {
  const { t, i18n } = useTranslation();
  const { assistants } = useTeamAssistantOptions(i18n?.language ?? 'en-US');
  const { addAssistant, switchTab, assistants: teamMembers = [] } = useTeamTabs();
  const [visible, setVisible] = useState(false);
  const [pendingAssistantId, setPendingAssistantId] = useState<string | undefined>();
  const [selectedAssistant, setSelectedAssistant] = useState<TeamAssistantOption | null>(null);
  const [driverOptions, setDriverOptions] = useState<TeamDriverOption[]>([]);
  const [loadingDrivers, setLoadingDrivers] = useState(false);
  const [selectedBackend, setSelectedBackend] = useState<string>('');
  const [selectedModel, setSelectedModel] = useState<string>('');
  const [submitError, setSubmitError] = useState<string | null>(null);
  const driverLoadSeqRef = useRef(0);
  const driverDirtyRef = useRef(false);
  const modelDirtyRef = useRef(false);

  const { managedAgents, providers, getAvailableModels } = useDriverModelCatalog(Boolean(selectedAssistant));

  // Leader 会话草稿：用于「告诉 Leader」预填提示词。Hook 必须无条件调用，
  // 未知 Leader 会话时传空串（不写入）。按 Leader 后端选 acp/aionrs 草稿。
  const leader = teamMembers.find((m) => m.role === 'leader');
  const leaderConversationId = leader?.conversation_id ?? '';
  const acpDraft = useAcpDraft(leaderConversationId);
  const aionrsDraft = useAionrsDraft(leaderConversationId);

  const resetSelection = useCallback(() => {
    driverLoadSeqRef.current += 1;
    driverDirtyRef.current = false;
    modelDirtyRef.current = false;
    setSelectedAssistant(null);
    setDriverOptions([]);
    setLoadingDrivers(false);
    setSelectedBackend('');
    setSelectedModel('');
    setSubmitError(null);
  }, []);

  useEffect(() => {
    if (disabled) {
      setVisible(false);
      resetSelection();
    }
  }, [disabled, resetSelection]);

  const handleVisibleChange = useCallback(
    (nextVisible: boolean) => {
      setVisible(nextVisible);
      if (!nextVisible) {
        resetSelection();
      }
    },
    [resetSelection]
  );

  const handleTellLeader = useCallback(() => {
    if (!leader?.slot_id || !leaderConversationId) return;
    switchTab(leader.slot_id);
    const text = t('team.addMember.tellLeaderPrefill', {
      defaultValue: 'Help me add a member good at ___ to the team',
    });
    if (leader.assistant_backend === 'aionrs') {
      aionrsDraft.mutate((prev) => ({ ...prev, content: text }));
    } else {
      acpDraft.mutate((prev) => ({ ...prev, content: text }));
    }
    handleVisibleChange(false);
  }, [
    leader?.slot_id,
    leader?.assistant_backend,
    leaderConversationId,
    switchTab,
    t,
    acpDraft,
    aionrsDraft,
    handleVisibleChange,
  ]);

  const submitAssistantAdd = useCallback(
    async (assistant: TeamAssistantOption, backend?: string, explicitModel?: string) => {
      if (disabled || !addAssistant || pendingAssistantId) return;
      setPendingAssistantId(assistant.id);
      setSubmitError(null);
      try {
        const trimmedModel = explicitModel?.trim() || undefined;
        const backendOverride = resolveTeamBackendOverride({
          selectedDriverValue: backend,
          driverOptions,
          assistantBackend: assistant.backend,
        });
        const input: TeamAssistantInput = {
          role: 'teammate',
          assistant_name: assistant.name,
          assistant_id: assistant.id,
          ...(trimmedModel ? { model: trimmedModel } : {}),
          ...(backendOverride ? { backend: backendOverride } : {}),
        };
        const created: TeamAssistant = await addAssistant(input);
        handleVisibleChange(false);
        switchTab(created.slot_id);
      } catch (error) {
        const messageText = getConversationCreateErrorMessage(error, t);
        setSubmitError(messageText);
        if (!selectedAssistant) {
          Message.error(messageText);
        }
      } finally {
        setPendingAssistantId(undefined);
      }
    },
    [addAssistant, disabled, driverOptions, handleVisibleChange, pendingAssistantId, selectedAssistant, switchTab, t]
  );

  const handleSelect = async (assistant: TeamAssistantOption) => {
    if (disabled || !addAssistant || pendingAssistantId) return;
    // When driver-options API is unavailable (e.g. legacy partial mocks), fall back to direct add.
    if (!ipcBridge.team?.getDriverOptions?.invoke) {
      await submitAssistantAdd(assistant);
      return;
    }

    const seq = ++driverLoadSeqRef.current;
    driverDirtyRef.current = false;
    modelDirtyRef.current = false;
    setSelectedAssistant(assistant);
    setSubmitError(null);
    setLoadingDrivers(true);
    const immediateFallback = buildFallbackTeamDriverOptions(assistant.backend);
    const immediateDefault = resolveDefaultTeamDriverSelection(immediateFallback, assistant.backend);
    setDriverOptions(immediateFallback);
    setSelectedBackend(immediateDefault.selectedValue);
    setSelectedModel('');

    try {
      const response = await ipcBridge.team.getDriverOptions.invoke({ assistant_id: assistant.id });
      if (driverLoadSeqRef.current !== seq) return;
      const supported = (response?.drivers ?? []).filter((item) => item.teamSupported);
      const resolved = supported.length > 0 ? supported : immediateFallback;
      const defaultSelection = resolveDefaultTeamDriverSelection(resolved, assistant.backend);
      setDriverOptions(resolved);
      if (!driverDirtyRef.current) {
        setSelectedBackend(defaultSelection.selectedValue);
        if (!modelDirtyRef.current) {
          setSelectedModel(
            defaultSelection.matchedOption?.defaultModelMode === 'fixed' &&
              defaultSelection.matchedOption.defaultModelValue
              ? defaultSelection.matchedOption.defaultModelValue
              : ''
          );
        }
      }
    } catch {
      if (driverLoadSeqRef.current !== seq) return;
      setDriverOptions(immediateFallback);
      if (!driverDirtyRef.current) {
        setSelectedBackend(immediateDefault.selectedValue);
      }
    } finally {
      if (driverLoadSeqRef.current === seq) {
        setLoadingDrivers(false);
      }
    }
  };

  const handleDriverChange = useCallback(
    (nextBackend: string) => {
      driverDirtyRef.current = true;
      modelDirtyRef.current = false;
      setSelectedBackend(nextBackend);
      setSubmitError(null);
      const matched = driverOptions.find((item) => item.backend === nextBackend);
      setSelectedModel(
        matched?.defaultModelMode === 'fixed' && matched.defaultModelValue ? matched.defaultModelValue : ''
      );
    },
    [driverOptions]
  );

  const defaultDriverSelection = useMemo(
    () => resolveDefaultTeamDriverSelection(driverOptions, selectedAssistant?.backend),
    [driverOptions, selectedAssistant?.backend]
  );

  const modelOptions = useMemo(() => {
    if (!selectedAssistant) return [];
    const lookupDriverId = resolveTeamModelDriverId({
      selectedDriverValue: selectedBackend,
      assistantBackend: selectedAssistant.backend,
    });
    return resolveDriverModelOptions({
      driverId: lookupDriverId,
      managedAgents,
      providers,
      getAvailableModels,
      currentModelValue: selectedModel,
    });
  }, [getAvailableModels, managedAgents, providers, selectedAssistant, selectedBackend, selectedModel]);

  const autoModelLabel = t('team.create.modelAuto', { defaultValue: 'Auto (default)' });
  const originalDriverLabel = formatDriverLabel(selectedAssistant?.backend);
  const assistantDefaultDriverLabel = originalDriverLabel
    ? t('team.create.driverAssistantDefault', {
        driver: originalDriverLabel,
        defaultValue: `Assistant default (${originalDriverLabel})`,
      })
    : t('team.create.driverAssistantDefaultPlain', {
        defaultValue: 'Assistant default',
      });
  const selectorsDisabled = loadingDrivers || Boolean(pendingAssistantId);

  const extraContent = selectedAssistant ? (
    <div data-testid='team-add-member-driver-config' className='flex flex-col gap-8px'>
      <div className='flex items-center justify-between gap-6px'>
        <span className='truncate text-12px font-600 text-t-primary'>{selectedAssistant.name}</span>
        <Button
          type='text'
          size='mini'
          onClick={resetSelection}
          data-testid='team-add-member-cancel-btn'
          className='!h-auto !px-4px !text-11px !text-t-tertiary'
        >
          {t('common.cancel', { defaultValue: 'Cancel' })}
        </Button>
      </div>

      <div className='flex flex-col gap-6px'>
        <div className='flex flex-col gap-2px'>
          <span className='text-11px text-t-tertiary'>
            {t('team.create.driverLabel', { defaultValue: 'Runtime driver' })}
          </span>
          <Select
            size='mini'
            value={selectedBackend}
            loading={loadingDrivers}
            disabled={selectorsDisabled}
            getPopupContainer={getPopoverSelectContainer}
            aria-label={t('team.create.driverLabel', { defaultValue: 'Runtime driver' })}
            data-testid='team-add-member-driver-select'
            onChange={(value) => handleDriverChange(String(value))}
          >
            {!defaultDriverSelection.isOverrideSupportedDefault ? (
              <Select.Option value={ASSISTANT_DEFAULT_DRIVER_VALUE}>
                <span className='truncate'>{assistantDefaultDriverLabel}</span>
              </Select.Option>
            ) : null}
            {driverOptions.map((option) => (
              <Select.Option key={option.driverId} value={option.backend}>
                <span className='flex items-center justify-between gap-4px'>
                  <span className='truncate'>{option.label || formatDriverLabel(option.driverId)}</span>
                  {option.hasCustomRule ? (
                    <Tag size='small' color='green'>
                      {t('team.driver.customRuleBadge', { defaultValue: 'Rule' })}
                    </Tag>
                  ) : null}
                </span>
              </Select.Option>
            ))}
          </Select>
        </div>

        <div className='flex flex-col gap-2px'>
          <span className='text-11px text-t-tertiary'>{t('team.create.modelLabel', { defaultValue: 'Model' })}</span>
          <Select
            size='mini'
            value={selectedModel.trim() ? selectedModel : AUTO_MODEL_VALUE}
            disabled={selectorsDisabled}
            getPopupContainer={getPopoverSelectContainer}
            onVisibleChange={refreshModelPicker}
            allowCreate={allowsCustomModelCreation(modelOptions)}
            showSearch
            aria-label={t('team.create.modelLabel', { defaultValue: 'Model' })}
            data-testid='team-add-member-model-select'
            onChange={(value) => {
              modelDirtyRef.current = true;
              const next = String(value ?? '');
              setSelectedModel(next === AUTO_MODEL_VALUE ? '' : next);
            }}
          >
            <Select.Option value={AUTO_MODEL_VALUE}>{autoModelLabel}</Select.Option>
            {modelOptions.map((option) => (
              <Select.Option key={option.key} value={option.value} disabled={option.disabled}>
                {option.label}
                {option.disabled && ` (${t('settings.assistantModelUnavailable')})`}
              </Select.Option>
            ))}
          </Select>
        </div>
      </div>

      {submitError ? (
        <Alert type='error' content={submitError} data-testid='team-add-member-error' className='!py-6px !text-12px' />
      ) : null}

      <Button
        type='primary'
        size='small'
        long
        loading={Boolean(pendingAssistantId)}
        disabled={loadingDrivers}
        data-testid='team-add-member-confirm-btn'
        onClick={() => void submitAssistantAdd(selectedAssistant, selectedBackend, selectedModel)}
      >
        {t('team.addMember.confirmAdd', { defaultValue: 'Add to team' })}
      </Button>
    </div>
  ) : undefined;

  return (
    <TeamAssistantPickerDropdown
      assistants={assistants}
      onSelect={handleSelect}
      visible={visible}
      onVisibleChange={handleVisibleChange}
      disabled={disabled || !addAssistant}
      pendingAssistantId={pendingAssistantId}
      testIdPrefix='team-add-member'
      panelTestId='team-add-member-panel'
      title={t('team.addMember.title', { defaultValue: 'Add member' })}
      subtitle={t('team.addMember.subtitle', { defaultValue: 'The same assistant can be added repeatedly' })}
      extraContent={extraContent}
      guidanceFooter={
        leader?.slot_id ? (
          <div className='text-12px leading-18px text-t-tertiary'>
            {t('team.addMember.tellLeaderHint', {
              defaultValue: 'Not a good fit? You can also ask the Leader to arrange it.',
            })}{' '}
            <span
              data-testid='team-add-member-tell-leader'
              className='text-[color:var(--brand)] font-500 cursor-pointer hover:underline'
              onClick={handleTellLeader}
            >
              {t('team.addMember.tellLeaderCta', { defaultValue: 'Tell the Leader →' })}
            </span>
          </div>
        ) : undefined
      }
    >
      {children}
    </TeamAssistantPickerDropdown>
  );
};

export default TeamAddMemberPopover;
