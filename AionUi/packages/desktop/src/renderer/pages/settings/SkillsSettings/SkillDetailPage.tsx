/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

/**
 * SkillDetailPage — detail view for a single skill, styled after the
 * assistant editor page (sticky top bar + centered section cards).
 *
 * Uses the Skill Governance overview as the authoritative source for
 * skill↔assistant relations (including `auto`-mode and auto-injected skills),
 * supports attaching/detaching both custom and built-in assistants through the
 * unified `update_assistants` governance action, and surfaces tier, first-turn
 * prompt character cost, and 30-day usage health.
 */

import { ipcBridge } from '@/common';
import type { Assistant } from '@/common/types/agent/assistantTypes';
import type { SkillTier } from '@/common/types/skillGovernance';
import { resolveLocaleKey } from '@/common/utils';
import { useTalkToButler } from '@/renderer/hooks/assistant/useTalkToButler';
import { isHandledGovernanceConflictWarning, useSkillGovernance } from '@/renderer/hooks/skills/useSkillGovernance';
import AssistantAvatar from '@/renderer/pages/settings/AssistantSettings/AssistantAvatar';
import { Button, Dropdown, Menu, Message, Spin, Typography } from '@arco-design/web-react';
import { ArrowLeft, Close, Plus, Right } from '@icon-park/react';
import React, { useCallback, useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useLocation, useNavigate, useParams } from 'react-router-dom';
import useSWR from 'swr';
import SettingsPageWrapper from '../components/SettingsPageWrapper';
import SkillColdStandbyModal from './SkillColdStandbyModal';
import SkillFileBrowser from './SkillFileBrowser';
import {
  SkillOriginMetaBadges,
  SkillPromptCostBadge,
  SkillTierSelect,
  SkillUsageBadge,
  SkillUsageSourceBreakdown,
  getSkillTierLabel,
} from './SkillGovernanceBadges';
import { isProtectedCoreSkill, resolveUsedByAssistants } from './skillGovernanceHelpers';

interface SkillInfo {
  name: string;
  description: string;
  location: string;
  is_auto_inject: boolean;
  is_custom: boolean;
  source?: 'builtin' | 'custom' | 'cron' | 'extension';
}

const getAvatarColorClass = (name: string) => {
  if (!name) return 'bg-[#165DFF] text-white';
  const colors = [
    'bg-[#165DFF] text-white', // Blue
    'bg-[#00B42A] text-white', // Green
    'bg-[#722ED1] text-white', // Purple
    'bg-[#F5319D] text-white', // Pink
    'bg-[#F77234] text-white', // Orange
    'bg-[#14C9C9] text-white', // Cyan
  ];
  let hash = 0;
  for (let i = 0; i < name.length; i++) {
    hash = name.charCodeAt(i) + ((hash << 5) - hash);
  }
  return colors[Math.abs(hash) % colors.length];
};

const SectionCard: React.FC<{
  title: React.ReactNode;
  extra?: React.ReactNode;
  children: React.ReactNode;
  'data-testid'?: string;
}> = ({ title, extra, children, 'data-testid': dataTestId }) => (
  <section data-testid={dataTestId} className='rounded-16px border border-border-2 bg-base px-20px py-18px'>
    <div className='mb-14px flex items-center justify-between gap-12px'>
      <h2 className='m-0 text-14px font-600 text-t-primary'>{title}</h2>
      {extra}
    </div>
    {children}
  </section>
);

const SkillDetailPage: React.FC = () => {
  const { t, i18n } = useTranslation();
  const localeKey = resolveLocaleKey(i18n.language);
  const location = useLocation();
  const navigate = useNavigate();
  const talkToButler = useTalkToButler();
  const { skillName = '' } = useParams<{ skillName: string }>();
  const decodedName = decodeURIComponent(skillName);
  const [saving, setSaving] = useState(false);
  const [updatingTier, setUpdatingTier] = useState(false);
  const [coldStandbyOpen, setColdStandbyOpen] = useState(false);

  const { data: skills, isLoading: skillsLoading } = useSWR<SkillInfo[]>('skills.list', () =>
    ipcBridge.fs.listAvailableSkills.invoke()
  );
  const { data: assistants, isLoading: assistantsLoading } = useSWR<Assistant[]>('assistants.list', () =>
    ipcBridge.assistants.list.invoke()
  );
  const {
    overview: governanceOverview,
    skillMap: governanceSkillMap,
    assetMap: governanceAssetMap,
    applyAction: applyGovernanceAction,
    coldStandby: runColdStandby,
  } = useSkillGovernance();

  const skill = useMemo(() => (skills ?? []).find((s) => s.name === decodedName), [skills, decodedName]);
  const govSkill = governanceSkillMap.get(decodedName);
  const govAsset = governanceAssetMap.get(decodedName);

  const usingAssistants = useMemo(
    () => resolveUsedByAssistants(decodedName, assistants ?? [], govSkill, governanceOverview?.assistants),
    [assistants, decodedName, govSkill, governanceOverview?.assistants]
  );

  // All assistants (including built-in) are editable via the unified governance write path.
  const editableAssistants = useMemo(() => assistants ?? [], [assistants]);

  const assistantLabel = useCallback(
    (assistant: Assistant): string => assistant.name_i18n?.[localeKey] || assistant.name,
    [localeKey]
  );

  const originTab =
    typeof location.state === 'object' &&
    location.state !== null &&
    'skillsTab' in location.state &&
    location.state.skillsTab === 'official'
      ? 'official'
      : 'custom';

  const goBack = useCallback(() => {
    void navigate('/settings/skills', { state: { skillsTab: originTab } });
  }, [navigate, originTab]);

  const editViaChat = useCallback(() => {
    void talkToButler({
      prompt: t('settings.skillsHub.editViaChat.defaultPrompt', {
        skillName: decodedName,
        defaultValue:
          "I'd like to improve this Skill: {{skillName}}\n\nPlease review its content and help me make improvements. My suggestions are:",
      }),
    });
  }, [decodedName, t, talkToButler]);

  const openAssistant = useCallback(
    (assistantId: string) => {
      void navigate('/assistants', { state: { openAssistantEditor: true, openAssistantId: assistantId } });
    },
    [navigate]
  );

  const sourceLabel = (s: SkillInfo): string => {
    if (s.source === 'custom') return t('settings.skillsHub.tabCustom', { defaultValue: 'Custom' });
    if (s.source === 'extension') return t('settings.extensionSkills', { defaultValue: 'Extension Skills' });
    if (s.is_auto_inject) return t('settings.autoInjectedSkills', { defaultValue: 'Auto-injected Skills' });
    return t('settings.skillsHub.tabOfficial', { defaultValue: 'Official' });
  };

  /** Attach or detach this skill on a single assistant via unified governance `update_assistants`. */
  const setAttachment = useCallback(
    async (assistant: Assistant, attach: boolean) => {
      setSaving(true);
      try {
        await applyGovernanceAction({
          type: 'update_assistants',
          operations: [
            attach
              ? { assistantId: assistant.id, mode: 'delta', addSkills: [decodedName] }
              : { assistantId: assistant.id, mode: 'delta', removeSkills: [decodedName] },
          ],
        });
        Message.success(t('settings.skillsHub.detailAttachSuccess', { defaultValue: 'Assistants updated' }));
      } catch (error) {
        console.error('Failed to update assistant skills:', error);
        if (!isHandledGovernanceConflictWarning(error)) {
          Message.error(t('settings.skillsHub.detailAttachError', { defaultValue: 'Failed to update assistants' }));
        }
      } finally {
        setSaving(false);
      }
    },
    [applyGovernanceAction, decodedName, t]
  );

  const handleTierChange = useCallback(
    async (nextTier: SkillTier) => {
      setUpdatingTier(true);
      try {
        await applyGovernanceAction({
          type: 'set_config',
          skillTiers: { [decodedName]: nextTier },
        });
        Message.success(
          t('settings.skillGovernance.tierUpdated', {
            name: decodedName,
            tier: getSkillTierLabel(nextTier, t),
            defaultValue: 'Updated "{{name}}" tier to {{tier}}',
          })
        );
      } catch (error) {
        console.error('Failed to update skill tier:', error);
        if (!isHandledGovernanceConflictWarning(error)) {
          Message.error(
            t('settings.skillGovernance.actionFailed', { defaultValue: 'Failed to update skill governance' })
          );
        }
      } finally {
        setUpdatingTier(false);
      }
    },
    [applyGovernanceAction, decodedName, t]
  );

  // Assistants that can still be added: all assistants not yet using the skill (including built-in).
  const addableAssistants = useMemo(() => {
    const usingIds = new Set(usingAssistants.map((a) => a.id));
    return editableAssistants.filter((a) => !usingIds.has(a.id));
  }, [editableAssistants, usingAssistants]);

  const loading = skillsLoading || assistantsLoading;
  const showArchiveAction = Boolean(
    govSkill && !govSkill.isBuiltin && (govSkill.canArchiveToExtra || govSkill.tier === 'dormant')
  );

  return (
    <SettingsPageWrapper>
      <div data-testid='skill-detail-page' className='flex flex-col gap-16px'>
        <div className='flex items-center gap-10px'>
          <Button
            type='text'
            icon={<ArrowLeft size={16} />}
            onClick={goBack}
            data-testid='btn-back-skill-detail'
            className='!flex !items-center !gap-4px !rounded-8px !px-6px !text-t-primary'
          >
            {t('settings.skillsHub.detailBackToList', { defaultValue: 'All skills' })}
          </Button>
        </div>

        {loading ? (
          <div className='flex items-center justify-center py-64px'>
            <Spin />
          </div>
        ) : !skill ? (
          <div
            data-testid='skill-detail-not-found'
            className='rounded-12px border border-dashed border-border-1 bg-fill-1 px-16px py-40px text-center text-13px text-t-tertiary'
          >
            {t('settings.skillsHub.detailNotFound', { defaultValue: 'Skill not found. It may have been deleted.' })}
          </div>
        ) : (
          <div className='mx-auto flex w-full max-w-760px flex-col gap-16px'>
            {/* Basic info + governance tier, prompt cost, and 30d usage health */}
            <SectionCard
              title={t('settings.skillsHub.detailInfoTitle', { defaultValue: 'Skill info' })}
              data-testid='skill-detail-info'
              extra={
                govSkill ? (
                  <div className='flex flex-wrap items-center gap-8px'>
                    <SkillTierSelect
                      value={govSkill.tier}
                      disabled={updatingTier || isProtectedCoreSkill(skill.name)}
                      testId='detail-select-skill-tier'
                      onChange={(nextTier) => void handleTierChange(nextTier)}
                    />
                    {showArchiveAction ? (
                      <Button
                        size='mini'
                        type='outline'
                        data-testid='detail-btn-archive-skill'
                        onClick={() => setColdStandbyOpen(true)}
                      >
                        {t('settings.skillGovernance.archiveToExtra', { defaultValue: 'Archive to extra' })}
                      </Button>
                    ) : null}
                  </div>
                ) : null
              }
            >
              <div className='flex gap-16px'>
                <div
                  className={`h-48px w-48px shrink-0 rounded-12px flex items-center justify-center text-18px font-bold shadow-sm text-transform-uppercase ${getAvatarColorClass(skill.name)}`}
                >
                  {skill.name.charAt(0).toUpperCase()}
                </div>
                <div className='min-w-0 flex-1 flex flex-col gap-6px'>
                  <div className='flex flex-wrap items-center gap-8px'>
                    <span className='text-16px font-600 text-t-primary'>{skill.name}</span>
                    <span className='rounded-4px border border-border-2 bg-fill-1 px-6px py-1px text-11px text-t-secondary'>
                      {sourceLabel(skill)}
                    </span>
                  </div>
                  <p className='m-0 text-13px leading-relaxed text-t-secondary'>
                    {skill.description ||
                      t('settings.skillsHub.detailNoDescription', { defaultValue: 'No description.' })}
                  </p>
                  {govSkill ? (
                    <>
                      <div
                        className='mt-4px flex flex-wrap items-center gap-8px'
                        data-testid='skill-detail-governance-meta'
                      >
                        <SkillPromptCostBadge skillName={skill.name} promptCost={govSkill.promptCost} />
                        <SkillUsageBadge
                          skillName={skill.name}
                          usage30d={govSkill.usage30d}
                          auditSnapshot={governanceOverview?.auditSnapshot}
                        />
                        <SkillOriginMetaBadges skillName={skill.name} assetItem={govAsset} />
                      </div>
                      <SkillUsageSourceBreakdown usage30d={govSkill.usage30d} />
                    </>
                  ) : null}
                </div>
              </div>
            </SectionCard>

            {/* Authoritative used-by list (includes auto-mode & auto-injected; built-in assistants editable) */}
            <SectionCard
              title={
                <span className='inline-flex items-center gap-8px'>
                  <span>
                    {t('settings.skillsHub.detailUsedByTitle', { defaultValue: 'Used by' }) +
                      ` (${usingAssistants.length})`}
                  </span>
                  {govSkill && govSkill.usedByDisabledAssistantCount > 0 ? (
                    <span className='text-11px font-400 text-t-tertiary'>
                      {t('settings.skillGovernance.disabledUsedByHint', {
                        count: govSkill.usedByDisabledAssistantCount,
                        defaultValue: '+{{count}} disabled',
                      })}
                    </span>
                  ) : null}
                </span>
              }
              data-testid='skill-detail-used-by'
              extra={
                <Dropdown
                  trigger='click'
                  position='br'
                  disabled={saving || addableAssistants.length === 0}
                  droplist={
                    <Menu style={{ maxHeight: 320, overflow: 'auto' }}>
                      {addableAssistants.map((assistant) => (
                        <Menu.Item
                          key={assistant.id}
                          data-testid={`menu-add-assistant-${assistant.id}`}
                          onClick={() => void setAttachment(assistant, true)}
                        >
                          <span className='flex items-center gap-8px'>
                            <AssistantAvatar assistant={assistant} size={20} />
                            <span className='truncate'>{assistantLabel(assistant)}</span>
                            {assistant.source === 'builtin' ? (
                              <span className='rounded-4px border border-border-2 bg-fill-1 px-5px py-1px text-10px text-t-tertiary'>
                                {t('settings.skillsHub.detailBuiltinAssistant', { defaultValue: 'Built-in' })}
                              </span>
                            ) : null}
                          </span>
                        </Menu.Item>
                      ))}
                    </Menu>
                  }
                >
                  <Button
                    size='mini'
                    type='text'
                    loading={saving}
                    icon={<Plus size={14} />}
                    data-testid='btn-add-assistant'
                    className='!h-24px !px-8px !text-12px !text-t-secondary hover:!text-t-primary'
                  >
                    {t('settings.skillsHub.detailAddAssistant', { defaultValue: 'Attach to assistant' })}
                  </Button>
                </Dropdown>
              }
            >
              {usingAssistants.length === 0 ? (
                <div
                  data-testid='skill-detail-used-by-empty'
                  className='rounded-8px bg-fill-1 px-12px py-16px text-center text-12px text-t-tertiary'
                >
                  {t('settings.skillsHub.detailUsedByEmpty', {
                    defaultValue: 'No assistants are using this skill yet.',
                  })}
                </div>
              ) : (
                <div className='flex flex-col gap-4px'>
                  {usingAssistants.map((assistant) => {
                    const isBuiltin = assistant.source === 'builtin';
                    return (
                      <div
                        key={assistant.id}
                        className='group flex cursor-pointer items-center gap-10px rounded-8px px-12px py-10px transition-colors hover:bg-fill-1'
                        data-testid={`skill-used-by-row-${assistant.id}`}
                        onClick={() => openAssistant(assistant.id)}
                      >
                        <AssistantAvatar assistant={assistant} size={26} />
                        <Typography.Text className='flex-1 truncate text-13px font-500 text-t-primary'>
                          {assistantLabel(assistant)}
                        </Typography.Text>
                        {isBuiltin ? (
                          <span className='rounded-4px border border-border-2 bg-fill-1 px-6px py-1px text-11px text-t-tertiary'>
                            {t('settings.skillsHub.detailBuiltinAssistant', { defaultValue: 'Built-in' })}
                          </span>
                        ) : null}
                        <Button
                          size='mini'
                          type='text'
                          icon={<Close size={13} />}
                          data-testid={`btn-detach-${assistant.id}`}
                          className='!h-22px !px-6px !text-12px !text-t-tertiary hover:!text-danger-6 opacity-0 group-hover:opacity-100 transition-opacity'
                          onClick={(e) => {
                            e.stopPropagation();
                            void setAttachment(assistant, false);
                          }}
                        >
                          {t('settings.skillsHub.detailDetach', { defaultValue: 'Remove' })}
                        </Button>
                        <span className='flex items-center gap-2px text-12px text-t-tertiary group-hover:text-t-secondary'>
                          {t('settings.agentManagement.viewAssistant', { defaultValue: 'View' })}
                          <Right size={13} fill='currentColor' />
                        </span>
                      </div>
                    );
                  })}
                </div>
              )}
            </SectionCard>

            <SectionCard
              title={t('settings.skillsHub.detailFilesTitle', { defaultValue: 'Skill files' })}
              data-testid='skill-detail-files'
              extra={
                <Button
                  size='mini'
                  type='text'
                  data-testid='btn-edit-skill-via-chat'
                  onClick={editViaChat}
                  className='!h-24px !px-8px !text-12px !text-t-secondary hover:!text-t-primary'
                >
                  {t('settings.skillsHub.editViaChat.buttonLabel', { defaultValue: 'Edit via chat' })}
                </Button>
              }
            >
              <SkillFileBrowser skill={skill} />
            </SectionCard>
          </div>
        )}

        <SkillColdStandbyModal
          visible={coldStandbyOpen}
          action='archive'
          skillName={decodedName || null}
          onColdStandby={runColdStandby}
          onClose={() => setColdStandbyOpen(false)}
        />
      </div>
    </SettingsPageWrapper>
  );
};

export default SkillDetailPage;
