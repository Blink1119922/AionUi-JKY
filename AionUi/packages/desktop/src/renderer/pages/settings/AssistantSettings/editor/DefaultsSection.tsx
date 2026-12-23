import { allowsCustomModelCreation, type DriverModelSelectOption } from '@/renderer/utils/model/driverModelOptions';
import { refreshModelPicker } from '@/renderer/utils/model/refreshModelPicker';
import type { SkillSource } from '../types';
import type { IMcpServer } from '@/common/config/storage';
import type { AssistantRoleId } from '@/common/types/skillGovernance';
import { DROPDOWN_SEARCH_THRESHOLD } from '@/renderer/components/agent/runtimeSelectorOptions';
import { getAssistantRoleLabel } from '@/renderer/pages/settings/SkillsSettings/SkillGovernanceBadges';
import {
  ASSISTANT_ROLE_ORDER,
  computeTemplateDiff,
} from '@/renderer/pages/settings/SkillsSettings/skillGovernanceHelpers';
import { Button, Select, Tooltip } from '@arco-design/web-react';
import { Brain, Lightning, LinkCloud, Shield, Toolkit, User } from '@icon-park/react';
import React from 'react';
import { useTranslation } from 'react-i18next';
import { useNavigate } from 'react-router-dom';
import { ConfigRow, ReadonlySelectionField, SectionCard } from './editorSectionPrimitives';
import styles from './DefaultsSection.module.css';

const UNASSIGNED_ROLE_VALUE = '__UNASSIGNED__';

type EditableSkillOption = {
  value: string;
  label: string;
  source?: SkillSource;
  isAuto?: boolean;
  disabled?: boolean;
};

const getEditorSelectPopupContainer = (node: HTMLElement) =>
  node.closest('[data-editor-popup-root]') ?? node.parentElement ?? document.body;

const AUTO_SELECT_VALUE = '__AUTO__';

/**
 * Case-insensitive option filter for searchable Selects. Matches against the
 * option's `data-label` (set on every Option below); the auto ("remember last
 * used") option always stays visible so search can never hide that mode.
 */
const filterSelectOption = (inputValue: string, option: React.ReactElement): boolean => {
  const props = option.props as { value?: string; 'data-label'?: string };
  if (props.value === AUTO_SELECT_VALUE) return true;
  const label = props['data-label'] ?? String(props.value ?? '');
  return label.toLowerCase().includes(inputValue.trim().toLowerCase());
};

const renderSummaryTag = ({ label }: { label: React.ReactNode }) => (
  <span className={styles.summaryTagText}>{label}</span>
);

type DefaultsSectionProps = {
  localeKey: string;
  isBuiltin: boolean;
  isReadOnlyAssistant: boolean;
  isCreating: boolean;
  showSkills: boolean;
  defaultModelMode: 'auto' | 'fixed';
  setDefaultModelMode: (value: 'auto' | 'fixed') => void;
  defaultModelValue: string;
  setDefaultModelValue: (value: string) => void;
  defaultPermissionMode: 'auto' | 'fixed';
  setDefaultPermissionMode: (value: 'auto' | 'fixed') => void;
  defaultPermissionValue: string;
  setDefaultPermissionValue: (value: string) => void;
  defaultThoughtLevelMode: 'auto' | 'fixed';
  setDefaultThoughtLevelMode: (value: 'auto' | 'fixed') => void;
  defaultThoughtLevelValue: string;
  setDefaultThoughtLevelValue: (value: string) => void;
  defaultSkillsMode: 'auto' | 'fixed';
  setDefaultSkillsMode: (value: 'auto' | 'fixed') => void;
  defaultMcpMode: 'auto' | 'fixed';
  setDefaultMcpMode: (value: 'auto' | 'fixed') => void;
  modelOptions: DriverModelSelectOption[];
  permissionOptions: Array<{ value: string; label: string; description?: string }>;
  showThoughtLevelDefault: boolean;
  thoughtLevelOptions: Array<{ value: string; label: string; description?: string }>;
  editableSkillOptions: EditableSkillOption[];
  selectedSkillValues: string[];
  enabledMcpServers: IMcpServer[];
  selectedMcpIds: string[];
  setSelectedMcpIds: (value: string[]) => void;
  handleSkillSelectionChange: (values: string[]) => void;
  selectedItemsLabel: (count: number) => string;
  autoDefaultOptionLabel: string;
  readonlySelectionSummary: (items: string[], emptyLabel: string) => string;
  skillRole?: AssistantRoleId | null;
  setSkillRole?: (role: AssistantRoleId | null) => void;
  roleTemplateEffectiveSkills?: string[];
  onAlignToRoleTemplate?: () => void;
};

const DefaultsSection: React.FC<DefaultsSectionProps> = ({
  localeKey,
  isBuiltin,
  isReadOnlyAssistant,
  showSkills,
  defaultModelMode,
  setDefaultModelMode,
  defaultModelValue,
  setDefaultModelValue,
  defaultPermissionMode,
  setDefaultPermissionMode,
  defaultPermissionValue,
  setDefaultPermissionValue,
  defaultThoughtLevelMode,
  setDefaultThoughtLevelMode,
  defaultThoughtLevelValue,
  setDefaultThoughtLevelValue,
  defaultSkillsMode,
  setDefaultSkillsMode,
  defaultMcpMode,
  setDefaultMcpMode,
  modelOptions,
  permissionOptions,
  showThoughtLevelDefault,
  thoughtLevelOptions,
  editableSkillOptions,
  selectedSkillValues,
  enabledMcpServers,
  selectedMcpIds,
  setSelectedMcpIds,
  handleSkillSelectionChange,
  selectedItemsLabel,
  autoDefaultOptionLabel,
  readonlySelectionSummary,
  skillRole,
  setSkillRole,
  roleTemplateEffectiveSkills,
  onAlignToRoleTemplate,
}) => {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const canEditDefaultModelAndPermission = !isReadOnlyAssistant || isBuiltin;
  const canEditDefaultSkillsAndMcps = !isReadOnlyAssistant || isBuiltin;
  const allSelectableSkillValues = editableSkillOptions
    .filter((option) => !option.disabled)
    .map((option) => option.value);
  const nonBuiltinSkillValues = editableSkillOptions
    .filter((option) => !option.disabled && option.source !== 'builtin' && !option.isAuto)
    .map((option) => option.value);
  const effectiveSelectedSkillValues = defaultSkillsMode === 'auto' ? allSelectableSkillValues : selectedSkillValues;
  const showSkillRoleSelector = Boolean(setSkillRole);
  const roleTemplateDiff =
    skillRole && roleTemplateEffectiveSkills
      ? computeTemplateDiff(effectiveSelectedSkillValues, roleTemplateEffectiveSkills)
      : null;
  const hasRoleTemplateDiff = Boolean(
    roleTemplateDiff && (roleTemplateDiff.added.length > 0 || roleTemplateDiff.removed.length > 0)
  );

  const allEnabledMcpIds = enabledMcpServers
    .filter((server) => server.enabled !== false && server.id !== 'aionui-team' && server.name !== 'aionui-team')
    .map((server) => server.id);
  const effectiveSelectedMcpIds = defaultMcpMode === 'auto' ? allEnabledMcpIds : selectedMcpIds;

  const handleSelectAllSkills = () => {
    setDefaultSkillsMode('fixed');
    handleSkillSelectionChange(allSelectableSkillValues);
  };

  const handleSelectAllNonBuiltinSkills = () => {
    setDefaultSkillsMode('fixed');
    handleSkillSelectionChange(nonBuiltinSkillValues);
  };

  const handleSelectAllMcps = () => {
    setDefaultMcpMode('fixed');
    setSelectedMcpIds(allEnabledMcpIds);
  };
  const hasFixedThoughtLevelValue =
    defaultThoughtLevelMode === 'fixed' &&
    defaultThoughtLevelValue &&
    thoughtLevelOptions.some((option) => option.value === defaultThoughtLevelValue);

  return (
    <SectionCard
      title={t('settings.assistantDefaultConfigSection', { defaultValue: 'Default Configuration' })}
      legend={{
        label: t('settings.assistantOnlyNewConversation', { defaultValue: 'New conversations only' }),
        tone: 'next',
      }}
      testId='assistant-card-defaults'
    >
      <div className='space-y-16px'>
        <ConfigRow
          icon={<LinkCloud theme='outline' size='14' />}
          label={t('settings.assistantDefaultModelLabel', { defaultValue: 'Model' })}
          hint={t('settings.assistantDefaultConfigHint', {
            defaultValue:
              'Remember last used only takes effect after this assistant has recorded a previous selection.',
          })}
        >
          <Select
            allowCreate={allowsCustomModelCreation(modelOptions)}
            onVisibleChange={refreshModelPicker}
            key={`assistant-default-model-${localeKey}`}
            getPopupContainer={getEditorSelectPopupContainer}
            value={defaultModelMode === 'fixed' && defaultModelValue ? defaultModelValue : AUTO_SELECT_VALUE}
            onChange={(value) => {
              const nextValue = value as string;
              if (nextValue === AUTO_SELECT_VALUE) {
                setDefaultModelMode('auto');
                setDefaultModelValue('');
                return;
              }
              setDefaultModelMode('fixed');
              setDefaultModelValue(nextValue);
            }}
            disabled={!canEditDefaultModelAndPermission}
            allowClear={false}
            showSearch={modelOptions.length > DROPDOWN_SEARCH_THRESHOLD}
            filterOption={filterSelectOption}
            placeholder={t('settings.assistantSelectDefaultModel', { defaultValue: 'Select a model' })}
            notFoundContent={t('settings.assistantNoAvailableModels', {
              defaultValue: 'No available models configured',
            })}
            data-testid='select-assistant-default-model'
          >
            <Select.Option value={AUTO_SELECT_VALUE}>{autoDefaultOptionLabel}</Select.Option>
            {modelOptions.map((option) => (
              <Select.Option
                key={`${localeKey}-${option.key}`}
                value={option.value}
                disabled={option.disabled}
                data-label={option.label}
              >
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
        </ConfigRow>

        <ConfigRow
          icon={<Shield theme='outline' size='14' />}
          label={t('settings.assistantDefaultPermissionLabel', { defaultValue: 'Permission' })}
        >
          <Select
            key={`assistant-default-permission-${localeKey}-${defaultPermissionMode}`}
            getPopupContainer={getEditorSelectPopupContainer}
            value={
              defaultPermissionMode === 'fixed' && defaultPermissionValue ? defaultPermissionValue : AUTO_SELECT_VALUE
            }
            onChange={(value) => {
              const nextValue = value as string;
              if (nextValue === AUTO_SELECT_VALUE) {
                setDefaultPermissionMode('auto');
                setDefaultPermissionValue('');
                return;
              }
              setDefaultPermissionMode('fixed');
              setDefaultPermissionValue(nextValue);
            }}
            disabled={!canEditDefaultModelAndPermission}
            allowClear={false}
            placeholder={t('settings.assistantSelectDefaultPermission', {
              defaultValue: 'Select a permission mode',
            })}
            notFoundContent={t('settings.assistantNoPermissionModes', {
              defaultValue: 'This main agent has no switchable permission modes.',
            })}
            data-testid='select-assistant-default-permission'
          >
            <Select.Option value={AUTO_SELECT_VALUE}>{autoDefaultOptionLabel}</Select.Option>
            {permissionOptions.map((option) => (
              <Select.Option key={`${localeKey}-${option.value}`} value={option.value}>
                {option.description ? (
                  <Tooltip content={option.description} position='right'>
                    <span className='block min-w-0 truncate'>
                      {t(`agentMode.${option.value}`, { defaultValue: option.label })}
                    </span>
                  </Tooltip>
                ) : (
                  <span className='block min-w-0 truncate'>
                    {t(`agentMode.${option.value}`, { defaultValue: option.label })}
                  </span>
                )}
              </Select.Option>
            ))}
          </Select>
        </ConfigRow>

        {showThoughtLevelDefault ? (
          <ConfigRow
            icon={<Brain theme='outline' size='14' />}
            label={t('settings.assistantDefaultThoughtLevelLabel', { defaultValue: 'Thought Level' })}
          >
            <Select
              key={`assistant-default-thought-level-${localeKey}-${defaultThoughtLevelMode}`}
              getPopupContainer={getEditorSelectPopupContainer}
              value={hasFixedThoughtLevelValue ? defaultThoughtLevelValue : AUTO_SELECT_VALUE}
              onChange={(value) => {
                const nextValue = value as string;
                if (nextValue === AUTO_SELECT_VALUE) {
                  setDefaultThoughtLevelMode('auto');
                  setDefaultThoughtLevelValue('');
                  return;
                }
                setDefaultThoughtLevelMode('fixed');
                setDefaultThoughtLevelValue(nextValue);
              }}
              disabled={!canEditDefaultModelAndPermission}
              allowClear={false}
              placeholder={t('settings.assistantSelectDefaultThoughtLevel', {
                defaultValue: 'Select a thought level',
              })}
              data-testid='select-assistant-default-thought-level'
            >
              <Select.Option value={AUTO_SELECT_VALUE}>{autoDefaultOptionLabel}</Select.Option>
              {thoughtLevelOptions.map((option) => (
                <Select.Option key={`${localeKey}-${option.value}`} value={option.value}>
                  {option.description ? (
                    <Tooltip content={option.description} position='right'>
                      <span className='block min-w-0 truncate'>{option.label}</span>
                    </Tooltip>
                  ) : (
                    <span className='block min-w-0 truncate'>{option.label}</span>
                  )}
                </Select.Option>
              ))}
            </Select>
          </ConfigRow>
        ) : null}

        {showSkills && showSkillRoleSelector ? (
          <ConfigRow
            icon={<User theme='outline' size='14' />}
            label={t('settings.skillGovernance.roleLabel', { defaultValue: 'Role' })}
            hint={t('settings.skillGovernance.assistantRoleHint', {
              defaultValue:
                'Assign a functional role to sync skill templates in bulk while preserving per-assistant overrides.',
            })}
          >
            <Select
              key={`assistant-skill-role-${localeKey}`}
              getPopupContainer={getEditorSelectPopupContainer}
              value={skillRole ?? UNASSIGNED_ROLE_VALUE}
              onChange={(value) => {
                const next = String(value);
                setSkillRole?.(next === UNASSIGNED_ROLE_VALUE ? null : (next as AssistantRoleId));
              }}
              disabled={!canEditDefaultSkillsAndMcps}
              allowClear={false}
              data-testid='select-assistant-role'
            >
              <Select.Option value={UNASSIGNED_ROLE_VALUE}>{getAssistantRoleLabel(null, t)}</Select.Option>
              {ASSISTANT_ROLE_ORDER.map((roleId) => (
                <Select.Option key={roleId} value={roleId}>
                  {getAssistantRoleLabel(roleId, t)}
                </Select.Option>
              ))}
            </Select>
          </ConfigRow>
        ) : null}

        {showSkills ? (
          <ConfigRow
            icon={<Lightning theme='outline' size='14' />}
            label={t('settings.assistantDefaultSkillsLabel', { defaultValue: 'Skills' })}
            hint={
              <div className='flex flex-col gap-6px'>
                <div className='flex flex-wrap items-center gap-12px'>
                  {canEditDefaultSkillsAndMcps ? (
                    <>
                      <Button
                        type='text'
                        size='mini'
                        disabled={allSelectableSkillValues.length === 0}
                        onClick={handleSelectAllSkills}
                        data-testid='btn-assistant-skills-select-all'
                        className='!h-auto !px-0 !text-primary-6'
                      >
                        {t('settings.assistantSelectAll', { defaultValue: 'Select all' })}
                      </Button>
                      <Button
                        type='text'
                        size='mini'
                        disabled={allSelectableSkillValues.length === 0}
                        onClick={handleSelectAllNonBuiltinSkills}
                        data-testid='btn-assistant-skills-select-all-exclude-builtin'
                        className='!h-auto !px-0 !text-primary-6'
                      >
                        {t('settings.assistantSelectAllExcludeBuiltin', {
                          defaultValue: 'Select all, excluding built-in skills',
                        })}
                      </Button>
                    </>
                  ) : null}
                  <Button
                    type='text'
                    size='mini'
                    onClick={() => navigate('/settings/skills')}
                    data-testid='btn-open-skills-settings'
                    className='!h-auto !px-0 !text-primary-6'
                  >
                    {t('settings.skillsHub.manageInHub', { defaultValue: 'Manage in Skills Hub' })}
                  </Button>
                </div>
                {roleTemplateDiff ? (
                  <div className='flex flex-wrap items-center gap-8px text-11px'>
                    <span
                      data-testid='assistant-role-template-status'
                      title={
                        hasRoleTemplateDiff
                          ? [
                              roleTemplateDiff.added.length > 0 ? `+ ${roleTemplateDiff.added.join(', ')}` : null,
                              roleTemplateDiff.removed.length > 0 ? `- ${roleTemplateDiff.removed.join(', ')}` : null,
                            ]
                              .filter(Boolean)
                              .join('\n')
                          : undefined
                      }
                      className={
                        hasRoleTemplateDiff ? 'font-500 text-warning-6' : 'font-500 text-[rgb(var(--success-6))]'
                      }
                    >
                      {hasRoleTemplateDiff
                        ? t('settings.skillGovernance.templateDiffSummary', {
                            added: roleTemplateDiff.added.length,
                            removed: roleTemplateDiff.removed.length,
                            defaultValue: 'Overrides +{{added}} / -{{removed}}',
                          })
                        : t('settings.skillGovernance.templateAligned', {
                            defaultValue: 'Aligned with template',
                          })}
                    </span>
                    {canEditDefaultSkillsAndMcps &&
                    onAlignToRoleTemplate &&
                    (hasRoleTemplateDiff || defaultSkillsMode === 'auto') ? (
                      <Button
                        type='text'
                        size='mini'
                        onClick={onAlignToRoleTemplate}
                        data-testid='btn-assistant-align-role-template'
                        className='!h-auto !px-0 !text-primary-6'
                      >
                        {t('settings.skillGovernance.alignToRoleTemplate', {
                          defaultValue: 'Align to role template',
                        })}
                      </Button>
                    ) : null}
                  </div>
                ) : null}
              </div>
            }
          >
            {canEditDefaultSkillsAndMcps ? (
              <Select
                className={styles.summarySelect}
                getPopupContainer={getEditorSelectPopupContainer}
                mode='multiple'
                value={effectiveSelectedSkillValues}
                onChange={(value) => {
                  const nextValues = ((value as string[]) ?? []).filter(
                    (item) => Boolean(item) && item !== AUTO_SELECT_VALUE
                  );
                  setDefaultSkillsMode('fixed');
                  handleSkillSelectionChange(nextValues);
                }}
                onClear={() => {
                  setDefaultSkillsMode('fixed');
                  handleSkillSelectionChange([]);
                }}
                allowClear
                showSearch={editableSkillOptions.length > DROPDOWN_SEARCH_THRESHOLD}
                filterOption={filterSelectOption}
                maxTagCount={{
                  count: 0,
                  render: () => selectedItemsLabel(effectiveSelectedSkillValues.length),
                }}
                placeholder={t('settings.assistantNoDefaultSkillsSelected', {
                  defaultValue: 'No default skills selected',
                })}
                data-testid='select-assistant-default-skills'
                renderFormat={() =>
                  readonlySelectionSummary(
                    effectiveSelectedSkillValues,
                    t('settings.assistantNoDefaultSkillsSelected', { defaultValue: 'No default skills selected' })
                  )
                }
                renderTag={renderSummaryTag}
              >
                <Select.Option
                  value={AUTO_SELECT_VALUE}
                  className={styles.hiddenAutoOption}
                  wrapperClassName={styles.hiddenAutoOptionWrapper}
                >
                  {autoDefaultOptionLabel}
                </Select.Option>
                {editableSkillOptions.map((option) => (
                  <Select.Option
                    key={option.value}
                    value={option.value}
                    disabled={option.disabled}
                    data-label={option.label}
                  >
                    {option.label}
                  </Select.Option>
                ))}
              </Select>
            ) : (
              <ReadonlySelectionField
                value={readonlySelectionSummary(
                  effectiveSelectedSkillValues,
                  t('settings.assistantNoDefaultSkillsSelected', { defaultValue: 'No default skills selected' })
                )}
              />
            )}
          </ConfigRow>
        ) : null}

        <ConfigRow
          icon={<Toolkit theme='outline' size='14' />}
          label={t('settings.assistantDefaultMcpLabel', { defaultValue: 'MCP' })}
          hint={
            <div className='flex flex-wrap items-center gap-12px'>
              {canEditDefaultSkillsAndMcps ? (
                <Button
                  type='text'
                  size='mini'
                  disabled={allEnabledMcpIds.length === 0}
                  onClick={handleSelectAllMcps}
                  data-testid='btn-assistant-mcp-select-all'
                  className='!h-auto !px-0 !text-primary-6'
                >
                  {t('settings.assistantSelectAll', { defaultValue: 'Select all' })}
                </Button>
              ) : null}
              <Button
                type='text'
                size='mini'
                onClick={() => navigate('/settings/tools')}
                data-testid='btn-open-mcp-settings'
                className='!h-auto !px-0 !text-primary-6'
              >
                {t('settings.assistantOpenMcpSettings', { defaultValue: 'Open MCP settings' })}
              </Button>
            </div>
          }
        >
          {canEditDefaultSkillsAndMcps ? (
            <Select
              className={styles.summarySelect}
              getPopupContainer={getEditorSelectPopupContainer}
              mode='multiple'
              value={effectiveSelectedMcpIds}
              onChange={(value) => {
                const nextValues = ((value as string[]) ?? []).filter(
                  (item) => Boolean(item) && item !== AUTO_SELECT_VALUE
                );
                setDefaultMcpMode('fixed');
                setSelectedMcpIds(nextValues);
              }}
              onClear={() => {
                setDefaultMcpMode('fixed');
                setSelectedMcpIds([]);
              }}
              allowClear
              showSearch={enabledMcpServers.length > DROPDOWN_SEARCH_THRESHOLD}
              filterOption={filterSelectOption}
              maxTagCount={{
                count: 0,
                render: () => selectedItemsLabel(effectiveSelectedMcpIds.length),
              }}
              placeholder={t('settings.assistantSelectDefaultMcp', { defaultValue: 'Select MCP servers' })}
              notFoundContent={t('settings.assistantNoAvailableMcps', {
                defaultValue: 'No enabled MCP servers are available.',
              })}
              data-testid='select-assistant-default-mcp'
              renderFormat={() =>
                readonlySelectionSummary(
                  enabledMcpServers
                    .filter((server) => effectiveSelectedMcpIds.includes(server.id))
                    .map((server) => server.name),
                  t('settings.assistantNoDefaultMcpsSelected', { defaultValue: 'No default MCP selected' })
                )
              }
              renderTag={renderSummaryTag}
            >
              <Select.Option
                value={AUTO_SELECT_VALUE}
                className={styles.hiddenAutoOption}
                wrapperClassName={styles.hiddenAutoOptionWrapper}
              >
                {autoDefaultOptionLabel}
              </Select.Option>
              {enabledMcpServers.map((server) => (
                <Select.Option key={server.id} value={server.id} data-label={server.name}>
                  {server.name}
                </Select.Option>
              ))}
            </Select>
          ) : (
            <ReadonlySelectionField
              value={readonlySelectionSummary(
                enabledMcpServers
                  .filter((server) => effectiveSelectedMcpIds.includes(server.id))
                  .map((server) => server.name),
                t('settings.assistantNoDefaultMcpsSelected', { defaultValue: 'No default MCP selected' })
              )}
            />
          )}
        </ConfigRow>
      </div>
    </SectionCard>
  );
};

export default DefaultsSection;
