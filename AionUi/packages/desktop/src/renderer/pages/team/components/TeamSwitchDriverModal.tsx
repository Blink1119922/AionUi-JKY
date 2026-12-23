/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { refreshModelPicker } from '@/renderer/utils/model/refreshModelPicker';
import { Alert, Button, Input, Modal, Select, Tag } from '@arco-design/web-react';
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ipcBridge } from '@/common';
import { isBackendHttpError } from '@/common/adapter/httpBridge';
import type { TeamAssistant, TeamDriverOption, TeamSwitchDriverResponse } from '@/common/types/team/teamTypes';
import { useDriverModelCatalog } from '@/renderer/hooks/agent/useDriverModelCatalog';
import {
  buildFallbackTeamDriverOptions,
  formatDriverLabel,
  normalizeDriverId,
  allowsCustomModelCreation,
  resolveDriverModelOptions,
} from '@/renderer/utils/model/driverModelOptions';

const AUTO_MODEL_VALUE = '__AUTO__';

type Props = {
  visible: boolean;
  teamId: string;
  assistant: TeamAssistant | null;
  onClose: () => void;
  onSwitched: (response: TeamSwitchDriverResponse, assistant: TeamAssistant) => Promise<void> | void;
};

type SwitchErrorState =
  | { kind: 'busy'; message: string }
  | { kind: 'rolled_back'; message: string; detail?: string }
  | { kind: 'error'; message: string; detail?: string }
  | null;

const getModalPopupContainer = (node: HTMLElement) =>
  node.closest('[data-switch-driver-modal-body]') ?? node.parentElement ?? document.body;

function pickInitialTargetDriver(options: TeamDriverOption[], currentBackend: string): TeamDriverOption | undefined {
  const normalizedCurrent = normalizeDriverId(currentBackend);
  return (
    options.find((item) => normalizeDriverId(item.backend) !== normalizedCurrent) ??
    options.find((item) => normalizeDriverId(item.backend) === normalizedCurrent) ??
    options[0]
  );
}

const TeamSwitchDriverModal: React.FC<Props> = ({ visible, teamId, assistant, onClose, onSwitched }) => {
  const { t } = useTranslation();
  const [driverOptions, setDriverOptions] = useState<TeamDriverOption[]>([]);
  const [loadingOptions, setLoadingOptions] = useState(false);
  const [selectedBackend, setSelectedBackend] = useState('');
  const [selectedModel, setSelectedModel] = useState('');
  const [handoffPath, setHandoffPath] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [errorState, setErrorState] = useState<SwitchErrorState>(null);
  const loadSeqRef = useRef(0);

  const { managedAgents, providers, getAvailableModels } = useDriverModelCatalog(visible && Boolean(assistant));

  const assistantSlotId = assistant?.slot_id;
  const assistantId = assistant?.assistant_id;
  const assistantBackend = assistant?.assistant_backend ?? '';

  useEffect(() => {
    if (!visible || !assistantSlotId) {
      loadSeqRef.current += 1;
      setErrorState(null);
      setSubmitting(false);
      setHandoffPath('');
      return;
    }

    const seq = ++loadSeqRef.current;
    setErrorState(null);
    setHandoffPath('');
    setLoadingOptions(true);

    const fallbackInPlace = buildFallbackTeamDriverOptions(assistantBackend).filter(
      (item) => item.inPlaceSwitchSupported
    );
    const applyOptions = (options: TeamDriverOption[]) => {
      const inPlaceOnly = options.filter((item) => item.inPlaceSwitchSupported);
      const resolved = inPlaceOnly.length > 0 ? inPlaceOnly : fallbackInPlace;
      const initialTarget = pickInitialTargetDriver(resolved, assistantBackend);
      setDriverOptions(resolved);
      setSelectedBackend(initialTarget?.backend ?? '');
      setSelectedModel(
        initialTarget?.defaultModelMode === 'fixed' && initialTarget.defaultModelValue
          ? initialTarget.defaultModelValue
          : ''
      );
    };

    if (!ipcBridge.team?.getDriverOptions?.invoke) {
      applyOptions(fallbackInPlace);
      setLoadingOptions(false);
      return;
    }

    void ipcBridge.team.getDriverOptions
      .invoke(assistantId ? { assistant_id: assistantId } : undefined)
      .then((response) => {
        if (loadSeqRef.current !== seq) return;
        applyOptions(response?.drivers ?? []);
      })
      .catch(() => {
        if (loadSeqRef.current !== seq) return;
        applyOptions(fallbackInPlace);
      })
      .finally(() => {
        if (loadSeqRef.current === seq) {
          setLoadingOptions(false);
        }
      });
  }, [assistantBackend, assistantId, assistantSlotId, visible]);

  const handleDriverChange = useCallback(
    (nextBackend: string) => {
      setSelectedBackend(nextBackend);
      setErrorState(null);
      const matched = driverOptions.find((item) => item.backend === nextBackend);
      setSelectedModel(
        matched?.defaultModelMode === 'fixed' && matched.defaultModelValue ? matched.defaultModelValue : ''
      );
    },
    [driverOptions]
  );

  const modelOptions = useMemo(
    () =>
      resolveDriverModelOptions({
        driverId: selectedBackend,
        managedAgents,
        providers,
        getAvailableModels,
        currentModelValue: selectedModel,
      }),
    [getAvailableModels, managedAgents, providers, selectedBackend, selectedModel]
  );

  const executeSwitch = useCallback(
    async (interruptRunning: boolean) => {
      if (!assistant || !selectedBackend || submitting) return;
      setSubmitting(true);
      setErrorState(null);
      const trimmedModel = selectedModel.trim();
      const trimmedHandoff = handoffPath.trim();

      try {
        const response = await ipcBridge.team.switchAgentDriver.invoke({
          team_id: teamId,
          slot_id: assistant.slot_id,
          backend: selectedBackend,
          model: trimmedModel || null,
          handoffPath: trimmedHandoff || null,
          ...(interruptRunning ? { interruptRunning: true } : {}),
        });
        await onSwitched(response, assistant);
        onClose();
      } catch (error) {
        if (isBackendHttpError(error)) {
          const detailsRecord =
            error.details && typeof error.details === 'object' ? (error.details as Record<string, unknown>) : null;
          if (
            error.status === 409 &&
            (error.code === 'TEAM_DRIVER_SWITCH_SLOT_BUSY' || detailsRecord?.requiresInterrupt === true)
          ) {
            setErrorState({
              kind: 'busy',
              message: t('team.switchDriver.busyConfirmMessage', {
                defaultValue:
                  'This slot is currently executing a turn. Interrupt the active turn and switch drivers now?',
              }),
            });
            return;
          }
          if (error.code === 'TEAM_DRIVER_SWITCH_FAILED_ROLLED_BACK') {
            setErrorState({
              kind: 'rolled_back',
              message: t('team.switchDriver.rolledBackMessage', {
                driver: formatDriverLabel(assistant.assistant_backend),
                defaultValue:
                  'Driver switch failed and the slot was automatically rolled back to {{driver}}. Your chat history and tasks are intact.',
              }),
              detail: error.backendMessage || undefined,
            });
            return;
          }
          if (error.code === 'TEAM_DRIVER_UNSUPPORTED') {
            setErrorState({
              kind: 'error',
              message: t('team.switchDriver.unsupportedMessage', {
                defaultValue: 'In-place driver switching is not supported for the selected driver.',
              }),
              detail: error.backendMessage || undefined,
            });
            return;
          }
          setErrorState({
            kind: 'error',
            message: t('team.switchDriver.failedMessage', {
              defaultValue: 'Failed to switch driver. Please check the configuration and try again.',
            }),
            detail: error.backendMessage || error.message,
          });
          return;
        }
        setErrorState({
          kind: 'error',
          message: t('team.switchDriver.failedMessage', {
            defaultValue: 'Failed to switch driver. Please check the configuration and try again.',
          }),
          detail: error instanceof Error ? error.message : String(error),
        });
      } finally {
        setSubmitting(false);
      }
    },
    [assistant, handoffPath, onClose, onSwitched, selectedBackend, selectedModel, submitting, t, teamId]
  );

  if (!assistant) {
    return null;
  }

  const autoModelLabel = t('team.create.modelAuto', { defaultValue: 'Auto (default)' });
  const normalizedCurrentBackend = normalizeDriverId(assistant.assistant_backend);

  return (
    <Modal
      visible={visible}
      title={t('team.switchDriver.modalTitle', {
        memberName: assistant.assistant_name,
        defaultValue: 'Switch driver for {{memberName}}',
      })}
      onCancel={submitting ? undefined : onClose}
      maskClosable={!submitting}
      escToExit={!submitting}
      unmountOnExit
      footer={
        <div className='flex items-center justify-end gap-8px'>
          <Button onClick={onClose} disabled={submitting} data-testid='switch-driver-cancel-btn'>
            {t('common.cancel', { defaultValue: 'Cancel' })}
          </Button>
          {errorState?.kind === 'busy' ? (
            <Button
              type='primary'
              status='warning'
              loading={submitting}
              onClick={() => void executeSwitch(true)}
              data-testid='switch-driver-confirm-interrupt-btn'
            >
              {t('team.switchDriver.interruptAndSwitch', { defaultValue: 'Interrupt turn & switch' })}
            </Button>
          ) : (
            <Button
              type='primary'
              loading={submitting}
              disabled={loadingOptions || !selectedBackend}
              onClick={() => void executeSwitch(false)}
              data-testid='switch-driver-submit-btn'
            >
              {t('team.switchDriver.confirm', { defaultValue: 'Switch driver' })}
            </Button>
          )}
        </div>
      }
    >
      <div data-testid='team-switch-driver-modal' data-switch-driver-modal-body className='space-y-14px'>
        <div data-testid='switch-driver-explanation'>
          <Alert
            type='info'
            showIcon
            content={
              <div className='space-y-4px text-12px leading-18px'>
                <div>
                  {t('team.switchDriver.preservedHint', {
                    defaultValue:
                      'Preserved: slot identity, task board ownership, and all visible chat history in this pane.',
                  })}
                </div>
                <div>
                  {t('team.switchDriver.freshSessionHint', {
                    defaultValue:
                      'Changed: the target driver starts a fresh underlying model session (previous reasoning memory is not carried over). Optionally provide a handoff file path below.',
                  })}
                </div>
              </div>
            }
          />
        </div>

        {errorState?.kind === 'busy' ? (
          <div data-testid='switch-driver-busy-alert'>
            <Alert type='warning' showIcon content={errorState.message} />
          </div>
        ) : null}

        {errorState?.kind === 'rolled_back' ? (
          <div data-testid='switch-driver-rollback-alert'>
            <Alert
              type='error'
              showIcon
              content={
                <div className='space-y-4px'>
                  <div>{errorState.message}</div>
                  {errorState.detail ? <div className='text-12px opacity-85'>{errorState.detail}</div> : null}
                </div>
              }
            />
          </div>
        ) : null}

        {errorState?.kind === 'error' ? (
          <div data-testid='switch-driver-error-alert'>
            <Alert
              type='error'
              showIcon
              content={
                <div className='space-y-4px'>
                  <div>{errorState.message}</div>
                  {errorState.detail ? <div className='text-12px opacity-85'>{errorState.detail}</div> : null}
                </div>
              }
            />
          </div>
        ) : null}

        <div className='space-y-10px'>
          <div className='space-y-4px'>
            <div className='flex items-center justify-between text-13px font-500 text-t-primary'>
              <span>{t('team.switchDriver.targetDriverLabel', { defaultValue: 'Target driver' })}</span>
              <span className='text-12px font-400 text-t-tertiary'>
                {t('team.switchDriver.currentDriverLabel', {
                  driver: formatDriverLabel(assistant.assistant_backend),
                  defaultValue: 'Current: {{driver}}',
                })}
              </span>
            </div>
            <Select
              className='w-full'
              value={selectedBackend}
              loading={loadingOptions}
              disabled={submitting}
              getPopupContainer={getModalPopupContainer}
              aria-label={t('team.switchDriver.targetDriverLabel', { defaultValue: 'Target driver' })}
              data-testid='switch-driver-select'
              onChange={(value) => handleDriverChange(String(value))}
            >
              {driverOptions.map((option) => {
                const isCurrent = normalizeDriverId(option.backend) === normalizedCurrentBackend;
                return (
                  <Select.Option key={option.driverId} value={option.backend}>
                    <span className='flex items-center justify-between gap-6px'>
                      <span className='truncate'>{option.label || formatDriverLabel(option.driverId)}</span>
                      <span className='flex items-center gap-4px'>
                        {isCurrent ? (
                          <Tag size='small' color='gray'>
                            {t('team.switchDriver.currentBadge', { defaultValue: 'Current' })}
                          </Tag>
                        ) : null}
                        {option.hasCustomRule ? (
                          <Tag size='small' color='green'>
                            {t('team.driver.customRuleBadge', { defaultValue: 'Rule' })}
                          </Tag>
                        ) : null}
                      </span>
                    </span>
                  </Select.Option>
                );
              })}
            </Select>
          </div>

          <div className='space-y-4px'>
            <div className='text-13px font-500 text-t-primary'>
              {t('team.create.modelLabel', { defaultValue: 'Model' })}
            </div>
            <Select
              className='w-full'
              value={selectedModel.trim() ? selectedModel : AUTO_MODEL_VALUE}
              disabled={submitting || loadingOptions}
              getPopupContainer={getModalPopupContainer}
              onVisibleChange={refreshModelPicker}
              allowCreate={allowsCustomModelCreation(modelOptions)}
              showSearch
              aria-label={t('team.create.modelLabel', { defaultValue: 'Model' })}
              data-testid='switch-driver-model-select'
              onChange={(value) => {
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

          <div className='space-y-4px'>
            <div className='text-13px font-500 text-t-primary'>
              {t('team.switchDriver.handoffLabel', { defaultValue: 'Handoff file path (optional)' })}
            </div>
            <Input
              value={handoffPath}
              onChange={(value) => {
                setHandoffPath(value);
                if (errorState?.kind === 'error') {
                  setErrorState(null);
                }
              }}
              disabled={submitting}
              placeholder={t('team.switchDriver.handoffPlaceholder', {
                defaultValue: 'e.g. .scratch/handoff.md',
              })}
              data-testid='switch-driver-handoff-input'
            />
            <div className='text-11px leading-16px text-t-tertiary'>
              {t('team.switchDriver.handoffHint', {
                defaultValue:
                  'Optional workspace-relative Markdown handoff file for the new driver session to read on its first turn.',
              })}
            </div>
          </div>
        </div>
      </div>
    </Modal>
  );
};

export default TeamSwitchDriverModal;
