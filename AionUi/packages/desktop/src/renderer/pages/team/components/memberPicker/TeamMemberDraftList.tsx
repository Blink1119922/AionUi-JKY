import { refreshModelPicker } from '@/renderer/utils/model/refreshModelPicker';
import React from 'react';
import { Button, Select, Tag } from '@arco-design/web-react';
import { CloseSmall, Crown } from '@icon-park/react';
import { useTranslation } from 'react-i18next';
import type { TeamDriverOption } from '@/common/types/team/teamTypes';
import { useDriverModelCatalog } from '@/renderer/hooks/agent/useDriverModelCatalog';
import {
  ASSISTANT_DEFAULT_DRIVER_VALUE,
  formatDriverLabel,
  resolveDefaultTeamDriverSelection,
  allowsCustomModelCreation,
  resolveDriverModelOptions,
  resolveTeamModelDriverId,
} from '@/renderer/utils/model/driverModelOptions';
import { AssistantOptionLabel, type TeamAssistantOption } from '../assistantSelectUtils';

const AUTO_MODEL_VALUE = '__AUTO__';

export type TeamMemberDraft = {
  selectionId: string;
  assistant: TeamAssistantOption;
  /** Selected runtime driver backend override for this slot. */
  backend?: string;
  /** Explicit model ID selected for this slot; empty string means auto/default. */
  model?: string;
  /** Team-supported driver options loaded for this assistant. */
  driverOptions?: TeamDriverOption[];
  /** Loading state while querying GET /api/teams/driver-options. */
  loadingDrivers?: boolean;
};

type Props = {
  members: TeamMemberDraft[];
  leaderSelectionId?: string;
  onLeaderChange: (selectionId: string) => void;
  onRemove: (selectionId: string) => void;
  onDriverChange?: (selectionId: string, backend: string) => void;
  onModelChange?: (selectionId: string, model: string) => void;
  /**
   * 可选的标题行操作区，渲染在“已选成员 N”标题右侧、替换默认的 Leader 图例。
   * 窄屏用它承载“添加成员”按钮，避免另起一行重复渲染标题。
   */
  headerAction?: React.ReactNode;
  /**
   * 追加到成员列表框上的类名。默认框用 flex-1 撑满父级高度（桌面双栏有固定高度，
   * 因此天然可滚动）。窄屏没有固定高度的父级，可传一个 max-height 让框自身受限、
   * 内容变多时在框内滚动。
   */
  listBoxClassName?: string;
};

const getPopupContainer = (node: HTMLElement) => node.parentElement ?? document.body;

const TeamMemberDraftList: React.FC<Props> = ({
  members,
  leaderSelectionId,
  onLeaderChange,
  onRemove,
  onDriverChange,
  onModelChange,
  headerAction,
  listBoxClassName,
}) => {
  const { t } = useTranslation();
  const hasAnyDriverOptions = members.some((member) => (member.driverOptions?.length ?? 0) > 0);
  const { managedAgents, providers, getAvailableModels } = useDriverModelCatalog(hasAnyDriverOptions);

  const hasMembers = members.length > 0;
  const autoModelLabel = t('team.create.modelAuto', { defaultValue: 'Auto (default)' });

  return (
    <div className='flex min-h-0 flex-1 flex-col'>
      <div className='mb-4px flex items-center justify-between gap-8px'>
        <span className='text-15px font-600 leading-22px text-t-secondary'>
          {t('team.create.selectedMembersTitleWithCount', {
            count: members.length,
            defaultValue: `Selected members ${members.length}`,
          })}
        </span>
        {headerAction ?? (
          <span className='flex items-center gap-4px text-12px leading-18px text-t-tertiary'>
            <Crown theme='filled' size='13' fill='var(--warning)' className='relative top-1px block leading-none' />
            {t('team.create.leaderLegend', { defaultValue: '= Leader' })}
          </span>
        )}
      </div>
      <p className='m-0 mb-12px text-12px leading-18px text-t-tertiary'>
        {t('team.create.membersHelper', {
          defaultValue: 'Choose team members and assign one Leader. The same assistant can be selected multiple times.',
        })}
      </p>
      <div
        data-testid='team-create-member-list-box'
        className={`min-h-120px flex-1 overflow-y-auto rounded-8px bg-fill-1 ${hasMembers ? 'flex flex-col gap-6px p-8px' : 'flex items-center justify-center px-14px py-12px'} ${listBoxClassName ?? ''}`}
      >
        {!hasMembers ? (
          <div className='flex max-w-260px flex-col items-center gap-6px text-center'>
            <span className='text-13px font-500 leading-20px text-t-secondary'>
              {t('team.create.selectAtLeastOneMember', {
                defaultValue: 'Select at least one assistant as the Team Leader.',
              })}
            </span>
            <span className='text-12px leading-18px text-t-tertiary'>
              {t('team.create.memberHint', {
                defaultValue:
                  'No suitable assistant as a member? After creation, let the Leader create temporary team members in chat.',
              })}
            </span>
          </div>
        ) : (
          members.map((member) => {
            const isLeader = leaderSelectionId === member.selectionId;
            const leaderButtonLabel = isLeader
              ? t('team.create.currentLeader', { defaultValue: 'Current Leader' })
              : t('team.create.setAsLeader', { defaultValue: 'Set as Leader' });
            const driverOptions = member.driverOptions ?? [];
            const showDriverControls = driverOptions.length > 0 && Boolean(onDriverChange && onModelChange);
            const defaultDriverSelection = resolveDefaultTeamDriverSelection(driverOptions, member.assistant.backend);
            const activeDriverValue = member.backend || defaultDriverSelection.selectedValue;
            const originalDriverLabel = formatDriverLabel(member.assistant.backend);
            const assistantDefaultDriverLabel = originalDriverLabel
              ? t('team.create.driverAssistantDefault', {
                  driver: originalDriverLabel,
                  defaultValue: `Assistant default (${originalDriverLabel})`,
                })
              : t('team.create.driverAssistantDefaultPlain', {
                  defaultValue: 'Assistant default',
                });
            const modelLookupDriverId = resolveTeamModelDriverId({
              selectedDriverValue: activeDriverValue,
              assistantBackend: member.assistant.backend,
            });
            const modelOptions = showDriverControls
              ? resolveDriverModelOptions({
                  driverId: modelLookupDriverId,
                  managedAgents,
                  providers,
                  getAvailableModels,
                  currentModelValue: member.model,
                })
              : [];

            return (
              <div
                key={member.selectionId}
                className='flex shrink-0 flex-col gap-6px rounded-8px px-8px py-6px hover:bg-fill-2'
                data-testid={`team-create-member-draft-${member.selectionId}`}
              >
                <div className='flex min-h-30px items-center gap-8px'>
                  <AssistantOptionLabel assistant={member.assistant} size='large' />
                  <div className='flex flex-1 items-center justify-end gap-10px'>
                    <Button
                      type='text'
                      className={`!h-26px !w-26px !min-w-26px !rounded-6px !p-0 ${
                        isLeader
                          ? '!bg-[rgba(var(--warning-6),0.16)] hover:!bg-[rgba(var(--warning-6),0.24)]'
                          : '!bg-transparent !text-t-tertiary hover:!bg-fill-2 hover:!text-t-secondary'
                      }`}
                      icon={
                        <Crown
                          theme={isLeader ? 'filled' : 'outline'}
                          size='15'
                          fill={isLeader ? 'var(--warning)' : 'currentColor'}
                        />
                      }
                      onClick={() => onLeaderChange(member.selectionId)}
                      aria-label={leaderButtonLabel}
                      aria-pressed={isLeader}
                      data-leader-state={isLeader ? 'active' : 'inactive'}
                    />
                    <Button
                      type='text'
                      icon={<CloseSmall theme='outline' size='16' />}
                      className='!h-24px !w-24px !min-w-24px !p-0 text-t-tertiary'
                      onClick={() => onRemove(member.selectionId)}
                      data-testid={`team-create-member-remove-${member.selectionId}`}
                    />
                  </div>
                </div>

                {showDriverControls ? (
                  <div
                    className='grid grid-cols-2 gap-6px ps-42px'
                    data-testid={`team-create-member-runtime-${member.selectionId}`}
                  >
                    <Select
                      size='mini'
                      value={activeDriverValue}
                      loading={member.loadingDrivers}
                      disabled={member.loadingDrivers}
                      getPopupContainer={getPopupContainer}
                      aria-label={t('team.create.driverLabel', { defaultValue: 'Runtime driver' })}
                      placeholder={t('team.create.driverLabel', { defaultValue: 'Runtime driver' })}
                      data-testid={`team-create-member-driver-${member.selectionId}`}
                      onChange={(value) => onDriverChange?.(member.selectionId, String(value))}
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

                    <Select
                      size='mini'
                      value={member.model?.trim() ? member.model : AUTO_MODEL_VALUE}
                      disabled={member.loadingDrivers}
                      getPopupContainer={getPopupContainer}
                      onVisibleChange={refreshModelPicker}
                      allowCreate={allowsCustomModelCreation(modelOptions)}
                      showSearch
                      aria-label={t('team.create.modelLabel', { defaultValue: 'Model' })}
                      placeholder={autoModelLabel}
                      data-testid={`team-create-member-model-${member.selectionId}`}
                      onChange={(value) => {
                        const next = String(value ?? '');
                        onModelChange?.(member.selectionId, next === AUTO_MODEL_VALUE ? '' : next);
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
                ) : null}
              </div>
            );
          })
        )}
      </div>
    </div>
  );
};

export default TeamMemberDraftList;
