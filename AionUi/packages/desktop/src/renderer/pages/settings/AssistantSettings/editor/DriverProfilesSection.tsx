import { refreshModelPicker } from '@/renderer/utils/model/refreshModelPicker';
import { SUPPORTED_ASSISTANT_DRIVERS, type SupportedAssistantDriverId } from '@/common/types/agent/assistantTypes';
import type { IProvider } from '@/common/config/storage';
import type { ManagedAgent } from '@/renderer/utils/model/agentTypes';
import {
  formatDriverLabel,
  normalizeDriverId,
  allowsCustomModelCreation,
  resolveDriverModelOptions,
} from '@/renderer/utils/model/driverModelOptions';
import { Button, Input, Radio, Select, Tag, Tooltip } from '@arco-design/web-react';
import { LinkCloud } from '@icon-park/react';
import React, { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { AssistantDriverProfileDraft, AvailableBackend } from '../types';
import { ConfigRow, SectionCard } from './editorSectionPrimitives';

type DriverProfilesSectionProps = {
  defaultDriver: string;
  profiles: Record<SupportedAssistantDriverId, AssistantDriverProfileDraft>;
  setRuleContent: (driverId: SupportedAssistantDriverId, value: string) => void;
  setModelMode: (driverId: SupportedAssistantDriverId, mode: 'auto' | 'fixed') => void;
  setModelValue: (driverId: SupportedAssistantDriverId, value: string) => void;
  resetDriver: (driverId: SupportedAssistantDriverId) => void;
  disabled?: boolean;
  managedAgentRuntimeCatalog: ManagedAgent[];
  providers: IProvider[];
  getAvailableModels: (provider: IProvider) => string[];
  availableBackends: AvailableBackend[];
};

const getEditorSelectPopupContainer = (node: HTMLElement) =>
  node.closest('[data-editor-popup-root]') ?? node.parentElement ?? document.body;

const DriverProfilesSection: React.FC<DriverProfilesSectionProps> = ({
  defaultDriver,
  profiles,
  setRuleContent,
  setModelMode,
  setModelValue,
  resetDriver,
  disabled = false,
  managedAgentRuntimeCatalog,
  providers,
  getAvailableModels,
  availableBackends,
}) => {
  const { t } = useTranslation();
  const normalizedDefaultDriver = normalizeDriverId(defaultDriver);
  const initialDriver: SupportedAssistantDriverId = (SUPPORTED_ASSISTANT_DRIVERS as readonly string[]).includes(
    normalizedDefaultDriver
  )
    ? (normalizedDefaultDriver as SupportedAssistantDriverId)
    : 'codex';
  const [activeDriver, setActiveDriver] = useState<SupportedAssistantDriverId>(initialDriver);

  const activeDraft = profiles[activeDriver];
  const hasCustomRule = activeDraft.ruleContent.trim().length > 0;
  const hasFixedModel = activeDraft.defaultModelMode === 'fixed';
  const hasAnyOverride = hasCustomRule || hasFixedModel;

  const fallbackBackend = useMemo(
    () => availableBackends.find((backend) => normalizeDriverId(backend.runtimeKey) === activeDriver),
    [activeDriver, availableBackends]
  );

  const modelOptions = useMemo(
    () =>
      resolveDriverModelOptions({
        driverId: activeDriver,
        managedAgents: managedAgentRuntimeCatalog,
        providers,
        getAvailableModels,
        fallbackModelOptions: fallbackBackend?.modelOptions,
        currentModelValue: activeDraft.defaultModelValue,
      }),
    [
      activeDriver,
      activeDraft.defaultModelValue,
      fallbackBackend,
      getAvailableModels,
      managedAgentRuntimeCatalog,
      providers,
    ]
  );

  return (
    <SectionCard
      title={t('settings.assistantDriverProfilesSection', { defaultValue: 'Per-Driver Configuration' })}
      extra={
        hasAnyOverride ? (
          <Button
            type='text'
            size='mini'
            disabled={disabled}
            onClick={() => resetDriver(activeDriver)}
            data-testid={`driver-profile-reset-${activeDriver}`}
          >
            {t('settings.assistantDriverProfileReset', { defaultValue: 'Reset to default' })}
          </Button>
        ) : null
      }
      testId='assistant-card-driver-profiles'
    >
      <div className='space-y-14px'>
        <div className='text-12px leading-18px text-t-tertiary'>
          {t('settings.assistantDriverProfilesDescription', {
            defaultValue:
              'Configure driver-specific rules and default models for this assistant. Leave rules empty to inherit the assistant default rules.',
          })}
        </div>

        <div
          role='tablist'
          aria-label={t('settings.assistantDriverProfilesSection', { defaultValue: 'Per-Driver Configuration' })}
          className='flex flex-wrap items-center gap-6px rounded-10px bg-fill-1 p-4px'
        >
          {SUPPORTED_ASSISTANT_DRIVERS.map((driverId) => {
            const draft = profiles[driverId];
            const isSelected = activeDriver === driverId;
            const isDefault = normalizedDefaultDriver === driverId;
            const driverHasOverride = draft.ruleContent.trim().length > 0 || draft.defaultModelMode === 'fixed';
            return (
              <button
                key={driverId}
                type='button'
                role='tab'
                aria-selected={isSelected}
                data-testid={`driver-profile-tab-${driverId}`}
                onClick={() => setActiveDriver(driverId)}
                className={`flex items-center gap-6px rounded-8px border-none px-12px py-6px text-13px font-500 cursor-pointer transition-colors ${
                  isSelected
                    ? 'bg-base text-primary-6 shadow-[0_1px_2px_rgba(0,0,0,0.08)]'
                    : 'bg-transparent text-t-secondary hover:bg-fill-2 hover:text-t-primary'
                }`}
              >
                <span>{formatDriverLabel(driverId)}</span>
                {isDefault ? (
                  <Tag size='small' color='arcoblue'>
                    {t('settings.assistantDriverDefaultBadge', { defaultValue: 'Default' })}
                  </Tag>
                ) : null}
                {driverHasOverride ? (
                  <span
                    data-testid={`driver-profile-override-dot-${driverId}`}
                    className='inline-block h-6px w-6px rounded-full bg-primary-6'
                  />
                ) : null}
              </button>
            );
          })}
        </div>

        <div
          data-testid={`driver-profile-panel-${activeDriver}`}
          className='space-y-14px rounded-12px border border-border-2 bg-fill-1 p-14px'
        >
          <div className='space-y-8px'>
            <div className='flex flex-wrap items-center justify-between gap-8px'>
              <div className='flex items-center gap-8px'>
                <span className='text-13px font-500 text-t-primary'>
                  {t('settings.assistantDriverRuleLabel', { defaultValue: 'Driver-specific rules' })}
                </span>
                {hasCustomRule ? (
                  <Tag size='small' color='green' data-testid='driver-profile-rule-custom-badge'>
                    {t('settings.assistantDriverRuleCustomActive', { defaultValue: 'Custom rules active' })}
                  </Tag>
                ) : (
                  <Tag size='small' color='gray' data-testid='driver-profile-rule-inherit-badge'>
                    {t('settings.assistantDriverRuleInheritsDefault', { defaultValue: 'Inherits default rules' })}
                  </Tag>
                )}
              </div>
              {hasCustomRule ? (
                <Button
                  type='text'
                  size='mini'
                  disabled={disabled}
                  onClick={() => setRuleContent(activeDriver, '')}
                  data-testid={`driver-profile-clear-rule-${activeDriver}`}
                >
                  {t('settings.assistantDriverRuleInheritAction', { defaultValue: 'Use default rules' })}
                </Button>
              ) : null}
            </div>

            <Input.TextArea
              value={activeDraft.ruleContent}
              disabled={disabled}
              onChange={(value) => setRuleContent(activeDriver, value)}
              placeholder={t('settings.assistantDriverRulePlaceholder', {
                defaultValue:
                  'Leave empty to inherit the assistant default rules. Content entered here applies only when running on this driver.',
              })}
              autoSize={{ minRows: 4, maxRows: 10 }}
              data-testid={`driver-profile-rule-input-${activeDriver}`}
              className='!rounded-8px !bg-base'
            />
          </div>

          <ConfigRow
            icon={<LinkCloud theme='outline' size='14' />}
            label={t('settings.assistantDriverDefaultModelLabel', { defaultValue: 'Default model' })}
            hint={t('settings.assistantDriverDefaultModelHint', {
              defaultValue: 'Auto uses the system default model for this driver when creating team slots.',
            })}
          >
            <div className='space-y-8px'>
              <Radio.Group
                type='button'
                size='small'
                disabled={disabled}
                value={activeDraft.defaultModelMode}
                onChange={(value) => setModelMode(activeDriver, value as 'auto' | 'fixed')}
                data-testid={`driver-profile-model-mode-${activeDriver}`}
              >
                <Radio value='auto'>{t('settings.assistantDriverModelAuto', { defaultValue: 'Auto' })}</Radio>
                <Radio value='fixed'>{t('settings.assistantDriverModelFixed', { defaultValue: 'Fixed' })}</Radio>
              </Radio.Group>

              {hasFixedModel ? (
                modelOptions.length > 0 ? (
                  <Select
                    className='w-full'
                    disabled={disabled}
                    getPopupContainer={getEditorSelectPopupContainer}
                    onVisibleChange={refreshModelPicker}
                    value={activeDraft.defaultModelValue || undefined}
                    onChange={(value) => setModelValue(activeDriver, String(value ?? ''))}
                    allowCreate={allowsCustomModelCreation(modelOptions)}
                    showSearch
                    placeholder={t('settings.assistantSelectDefaultModel', { defaultValue: 'Select a model' })}
                    data-testid={`driver-profile-model-select-${activeDriver}`}
                  >
                    {modelOptions.map((option) => (
                      <Select.Option key={option.key} value={option.value} disabled={option.disabled}>
                        {option.description ? (
                          <Tooltip content={option.description} position='right'>
                            <span className='block min-w-0 truncate'>
                              {option.label}
                              {option.disabled && ` (${t('settings.assistantModelUnavailable')})`}
                            </span>
                          </Tooltip>
                        ) : (
                          <span className='block min-w-0 truncate'>
                            {option.label}
                            {option.disabled && ` (${t('settings.assistantModelUnavailable')})`}
                          </span>
                        )}
                      </Select.Option>
                    ))}
                  </Select>
                ) : (
                  <Input
                    value={activeDraft.defaultModelValue}
                    disabled={disabled}
                    onChange={(value) => setModelValue(activeDriver, value)}
                    placeholder={t('settings.customModelPlaceholder', {
                      defaultValue: 'Enter model ID (e.g., claude-opus-4-20250514)',
                    })}
                    data-testid={`driver-profile-model-input-${activeDriver}`}
                  />
                )
              ) : null}
            </div>
          </ConfigRow>
        </div>
      </div>
    </SectionCard>
  );
};

export default DriverProfilesSection;
