/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type {
  AssistantRoleId,
  SkillGovernanceAction,
  SkillGovernanceOverview,
  SkillGovernancePreviewResponse,
  SkillGovernanceSyncMode,
  SkillRoleTemplate,
  SkillRoleTemplatesMap,
} from '@/common/types/skillGovernance';
import { AionSearchInput } from '@/renderer/components/base';
import { isHandledGovernanceConflictWarning } from '@/renderer/hooks/skills/useSkillGovernance';
import { Button, Checkbox, Message, Select, Tag } from '@arco-design/web-react';
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { getAssistantRoleLabel, getSkillTierLabel } from './SkillGovernanceBadges';
import SkillGovernancePreviewModal from './SkillGovernancePreviewModal';
import { ASSISTANT_ROLE_ORDER, estimateRoleTemplatePromptChars } from './skillGovernanceHelpers';

const UNASSIGNED_ROLE_VALUE = '__UNASSIGNED__';
const normalizeTestId = (name: string): string => name.replace(/[:/\s<>"'|?*]/g, '-');

function cloneSingleTemplate(template: SkillRoleTemplate): SkillRoleTemplate {
  return {
    skills: [...template.skills],
    disabledAutoInjectSkills: [...template.disabledAutoInjectSkills],
  };
}

function cloneTemplates(templates: SkillRoleTemplatesMap): SkillRoleTemplatesMap {
  return {
    controller: cloneSingleTemplate(templates.controller),
    executor: cloneSingleTemplate(templates.executor),
    scout: cloneSingleTemplate(templates.scout),
    specialist: cloneSingleTemplate(templates.specialist),
  };
}

function areTemplatesEqual(a: SkillRoleTemplate, b: SkillRoleTemplate): boolean {
  const skillsA = [...a.skills].toSorted();
  const skillsB = [...b.skills].toSorted();
  const disA = [...a.disabledAutoInjectSkills].toSorted();
  const disB = [...b.disabledAutoInjectSkills].toSorted();
  return (
    skillsA.length === skillsB.length &&
    skillsA.every((item, idx) => item === skillsB[idx]) &&
    disA.length === disB.length &&
    disA.every((item, idx) => item === disB[idx])
  );
}

export interface SkillRoleMatrixTabProps {
  overview: SkillGovernanceOverview;
  onPreviewAction: (
    action: SkillGovernanceAction,
    expectedRevision?: number
  ) => Promise<SkillGovernancePreviewResponse>;
  onApplyAction: (action: SkillGovernanceAction, expectedRevision?: number) => Promise<unknown>;
}

type PendingPreviewState =
  | {
      kind: 'sync_role';
      role: AssistantRoleId;
      template: SkillRoleTemplate;
      syncMode: SkillGovernanceSyncMode;
    }
  | {
      kind: 'align_assistant';
      assistantId: string;
      assistantName: string;
    };

type LockedPreviewSnapshot = {
  requestSeq: number;
  action: SkillGovernanceAction;
  result: SkillGovernancePreviewResponse;
  kind: PendingPreviewState['kind'];
  role?: AssistantRoleId;
  assistantName?: string;
};

function buildGovernanceActionFromPending(state: PendingPreviewState): SkillGovernanceAction {
  if (state.kind === 'sync_role') {
    return {
      type: 'sync_role',
      role: state.role,
      skills: [...state.template.skills],
      disabledAutoInjectSkills: [...state.template.disabledAutoInjectSkills],
      syncMode: state.syncMode,
    };
  }
  return {
    type: 'update_assistants',
    operations: [{ assistantId: state.assistantId, mode: 'align_role' }],
  };
}

const SkillRoleMatrixTab: React.FC<SkillRoleMatrixTabProps> = ({ overview, onPreviewAction, onApplyAction }) => {
  const { t } = useTranslation();
  const tRef = useRef(t);
  tRef.current = t;
  const [draftTemplates, setDraftTemplates] = useState<SkillRoleTemplatesMap>(() =>
    cloneTemplates(overview.roleTemplates)
  );
  const draftTemplatesRef = useRef<SkillRoleTemplatesMap>(draftTemplates);
  draftTemplatesRef.current = draftTemplates;
  const baselineTemplatesRef = useRef<SkillRoleTemplatesMap>(cloneTemplates(overview.roleTemplates));

  const [skillQuery, setSkillQuery] = useState('');
  const [showDormantSkills, setShowDormantSkills] = useState(true);
  const [savingRoleFor, setSavingRoleFor] = useState<string | null>(null);

  const previewRequestSeqRef = useRef(0);
  const [pendingPreview, setPendingPreview] = useState<PendingPreviewState | null>(null);
  const [previewSnapshot, setPreviewSnapshot] = useState<LockedPreviewSnapshot | null>(null);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [applying, setApplying] = useState(false);

  // Preserve per-column uncommitted drafts whose server baseline did not change;
  // only reset columns whose server template updated, warning on same-column conflicts.
  useEffect(() => {
    const prevBaselines = baselineTemplatesRef.current;
    const prevDrafts = draftTemplatesRef.current;
    const nextServer = overview.roleTemplates;
    const nextDrafts: SkillRoleTemplatesMap = { ...prevDrafts };
    const conflictedRoles: AssistantRoleId[] = [];
    let draftsChanged = false;

    for (const role of ASSISTANT_ROLE_ORDER) {
      const prevBase = prevBaselines[role];
      const serverTmpl = nextServer[role];
      const draftTmpl = prevDrafts[role];
      if (areTemplatesEqual(prevBase, serverTmpl)) {
        continue;
      }

      const wasDirty = !areTemplatesEqual(draftTmpl, prevBase);
      const matchesNewServer = areTemplatesEqual(draftTmpl, serverTmpl);
      nextDrafts[role] = cloneSingleTemplate(serverTmpl);
      draftsChanged = true;

      if (wasDirty && !matchesNewServer) {
        conflictedRoles.push(role);
      }
    }

    baselineTemplatesRef.current = cloneTemplates(nextServer);

    if (draftsChanged) {
      draftTemplatesRef.current = nextDrafts;
      setDraftTemplates(nextDrafts);
    }

    if (conflictedRoles.length > 0) {
      const roleNames = conflictedRoles.map((role) => getAssistantRoleLabel(role, tRef.current)).join(', ');
      Message.warning(
        tRef.current('settings.skillGovernance.roleColumnConflict', {
          roles: roleNames,
          defaultValue:
            'Role template changed elsewhere for: {{roles}}. Refreshed those column(s) — please re-select your changes.',
        })
      );
    }
  }, [overview.roleTemplates]);

  const assistantsByGroup = useMemo(() => {
    const groups: Record<AssistantRoleId | 'unassigned', typeof overview.assistants> = {
      controller: [],
      executor: [],
      scout: [],
      specialist: [],
      unassigned: [],
    };
    for (const assistant of overview.assistants) {
      if (assistant.role && assistant.role in groups) {
        groups[assistant.role].push(assistant);
      } else {
        groups.unassigned.push(assistant);
      }
    }
    return groups;
  }, [overview.assistants]);

  const visibleSkills = useMemo(() => {
    const query = skillQuery.trim().toLowerCase();
    return overview.skills.filter((skill) => {
      if (!showDormantSkills && skill.tier === 'dormant') return false;
      if (!query) return true;
      return skill.name.toLowerCase().includes(query) || skill.description.toLowerCase().includes(query);
    });
  }, [overview.skills, showDormantSkills, skillQuery]);

  const isRoleDirty = useCallback(
    (role: AssistantRoleId): boolean => !areTemplatesEqual(draftTemplates[role], overview.roleTemplates[role]),
    [draftTemplates, overview.roleTemplates]
  );

  const toggleMatrixCell = useCallback((role: AssistantRoleId, skillName: string, isAutoInject: boolean) => {
    setDraftTemplates((prev) => {
      const current = prev[role];
      if (isAutoInject) {
        const isCurrentlyDisabled = current.disabledAutoInjectSkills.includes(skillName);
        const nextDisabled = isCurrentlyDisabled
          ? current.disabledAutoInjectSkills.filter((item) => item !== skillName)
          : [...current.disabledAutoInjectSkills, skillName];
        return {
          ...prev,
          [role]: { ...current, disabledAutoInjectSkills: nextDisabled },
        };
      }
      const isCurrentlyEnabled = current.skills.includes(skillName);
      const nextSkills = isCurrentlyEnabled
        ? current.skills.filter((item) => item !== skillName)
        : [...current.skills, skillName];
      return {
        ...prev,
        [role]: { ...current, skills: nextSkills },
      };
    });
  }, []);

  const resetRoleDraft = useCallback(
    (role: AssistantRoleId) => {
      setDraftTemplates((prev) => ({
        ...prev,
        [role]: {
          skills: [...overview.roleTemplates[role].skills],
          disabledAutoInjectSkills: [...overview.roleTemplates[role].disabledAutoInjectSkills],
        },
      }));
    },
    [overview.roleTemplates]
  );

  const handleAssignAssistantRole = useCallback(
    async (assistantId: string, nextValue: string) => {
      const nextRole: AssistantRoleId | null =
        nextValue === UNASSIGNED_ROLE_VALUE ? null : (nextValue as AssistantRoleId);
      setSavingRoleFor(assistantId);
      try {
        await onApplyAction({
          type: 'set_config',
          assistantRoles: { [assistantId]: nextRole },
        });
        Message.success(t('settings.skillGovernance.roleUpdated', { defaultValue: 'Assistant role updated' }));
      } catch (err) {
        console.error('Failed to assign assistant role:', err);
        if (!isHandledGovernanceConflictWarning(err)) {
          Message.error(
            t('settings.skillGovernance.actionFailed', { defaultValue: 'Failed to update skill governance' })
          );
        }
      } finally {
        setSavingRoleFor(null);
      }
    },
    [onApplyAction, t]
  );

  const closePreviewModal = useCallback(() => {
    if (applying) return;
    previewRequestSeqRef.current += 1;
    setPendingPreview(null);
    setPreviewSnapshot(null);
    setPreviewLoading(false);
    setPreviewError(null);
  }, [applying]);

  const runPreview = useCallback(
    async (state: PendingPreviewState) => {
      const requestSeq = ++previewRequestSeqRef.current;
      const clonedState: PendingPreviewState =
        state.kind === 'sync_role' ? { ...state, template: cloneSingleTemplate(state.template) } : state;
      const action = buildGovernanceActionFromPending(clonedState);

      setPendingPreview(clonedState);
      setPreviewSnapshot(null);
      setPreviewLoading(true);
      setPreviewError(null);
      try {
        const res = await onPreviewAction(action);
        if (previewRequestSeqRef.current !== requestSeq) {
          return;
        }
        setPreviewSnapshot({
          requestSeq,
          action,
          result: res,
          kind: clonedState.kind,
          role: clonedState.kind === 'sync_role' ? clonedState.role : undefined,
          assistantName: clonedState.kind === 'align_assistant' ? clonedState.assistantName : undefined,
        });
        setPreviewLoading(false);
      } catch (err) {
        if (previewRequestSeqRef.current !== requestSeq) {
          return;
        }
        console.error('Failed to preview governance action:', err);
        setPreviewError(
          err instanceof Error
            ? err.message
            : t('settings.skillGovernance.previewFailed', { defaultValue: 'Failed to build change preview' })
        );
        setPreviewLoading(false);
      }
    },
    [onPreviewAction, t]
  );

  const handleConfirmPreview = useCallback(async () => {
    const snapshot = previewSnapshot;
    if (!snapshot || previewLoading || previewError || snapshot.requestSeq !== previewRequestSeqRef.current) {
      return;
    }
    setApplying(true);
    try {
      await onApplyAction(snapshot.action, snapshot.result.revision);
      Message.success(
        snapshot.kind === 'sync_role' && snapshot.role
          ? t('settings.skillGovernance.roleSyncSuccess', {
              role: getAssistantRoleLabel(snapshot.role, t),
              defaultValue: 'Synced role template: {{role}}',
            })
          : t('settings.skillGovernance.alignAssistantSuccess', {
              name: snapshot.assistantName ?? '',
              defaultValue: 'Aligned {{name}} to its role template',
            })
      );
      previewRequestSeqRef.current += 1;
      setPendingPreview(null);
      setPreviewSnapshot(null);
      setPreviewLoading(false);
      setPreviewError(null);
    } catch (err) {
      console.error('Failed to apply governance action:', err);
      if (!isHandledGovernanceConflictWarning(err)) {
        Message.error(
          t('settings.skillGovernance.actionFailed', { defaultValue: 'Failed to update skill governance' })
        );
      }
    } finally {
      setApplying(false);
    }
  }, [onApplyAction, previewError, previewLoading, previewSnapshot, t]);

  const modalTitle = useMemo(() => {
    if (!pendingPreview) return '';
    if (pendingPreview.kind === 'sync_role') {
      return t('settings.skillGovernance.previewRoleSyncTitle', {
        role: getAssistantRoleLabel(pendingPreview.role, t),
        defaultValue: 'Preview role sync — {{role}}',
      });
    }
    return t('settings.skillGovernance.previewAlignAssistantTitle', {
      name: pendingPreview.assistantName,
      defaultValue: 'Align assistant to template — {{name}}',
    });
  }, [pendingPreview, t]);

  return (
    <div className='flex flex-col gap-20px' data-testid='skill-role-matrix-tab'>
      {/* Upper section: Assistants grouped by 4 roles + unassigned */}
      <section
        data-testid='skill-role-assistants-section'
        className='rounded-12px border border-border-2 bg-2 p-14px md:rounded-16px md:p-18px'
      >
        <div className='mb-12px flex flex-wrap items-center justify-between gap-8px'>
          <div>
            <h2 className='m-0 text-14px font-600 text-t-primary'>
              {t('settings.skillGovernance.assistantsByRoleTitle', { defaultValue: 'Assistants by role' })}
            </h2>
            <p className='m-0 mt-2px text-12px text-t-tertiary'>
              {t('settings.skillGovernance.assistantsByRoleHint', {
                defaultValue:
                  'Group assistants into 4 functional roles. Per-assistant overrides are preserved by default during role sync.',
              })}
            </p>
          </div>
        </div>

        <div className='grid grid-cols-1 gap-12px lg:grid-cols-2'>
          {([...ASSISTANT_ROLE_ORDER, 'unassigned'] as const).map((groupKey) => {
            const list = assistantsByGroup[groupKey];
            const roleLabel =
              groupKey === 'unassigned' ? getAssistantRoleLabel(null, t) : getAssistantRoleLabel(groupKey, t);
            return (
              <div
                key={groupKey}
                data-testid={`role-group-${groupKey}`}
                className='rounded-10px border border-border-2 bg-base p-12px'
              >
                <div className='mb-8px flex items-center justify-between gap-8px'>
                  <span className='text-13px font-600 text-t-primary'>{roleLabel}</span>
                  <span className='rounded-999px bg-fill-2 px-8px py-1px text-11px text-t-secondary tabular-nums'>
                    {list.length}
                  </span>
                </div>
                {list.length === 0 ? (
                  <div className='rounded-6px bg-fill-1 px-10px py-10px text-12px text-t-tertiary'>
                    {t('settings.skillGovernance.noAssistantsInRole', {
                      defaultValue: 'No assistants assigned to this role.',
                    })}
                  </div>
                ) : (
                  <div className='flex flex-col gap-6px'>
                    {list.map((assistant) => {
                      const hasDiff =
                        assistant.templateDiff.added.length > 0 || assistant.templateDiff.removed.length > 0;
                      const diffTooltip = hasDiff
                        ? [
                            assistant.templateDiff.added.length > 0
                              ? `+ ${assistant.templateDiff.added.join(', ')}`
                              : null,
                            assistant.templateDiff.removed.length > 0
                              ? `- ${assistant.templateDiff.removed.join(', ')}`
                              : null,
                          ]
                            .filter(Boolean)
                            .join('\n')
                        : undefined;
                      return (
                        <div
                          key={assistant.assistantId}
                          data-testid={`matrix-assistant-row-${assistant.assistantId}`}
                          className='flex flex-wrap items-center justify-between gap-8px rounded-8px border border-border-2 bg-fill-1 px-10px py-8px'
                        >
                          <div className='min-w-0 flex-1'>
                            <div className='flex flex-wrap items-center gap-6px'>
                              <span className='truncate text-13px font-500 text-t-primary'>{assistant.name}</span>
                              {assistant.source === 'builtin' ? (
                                <Tag size='small' color='gray'>
                                  {t('settings.skillsHub.detailBuiltinAssistant', { defaultValue: 'Built-in' })}
                                </Tag>
                              ) : null}
                              {assistant.skillsMode === 'auto' ? (
                                <Tag size='small' color='arcoblue'>
                                  auto
                                </Tag>
                              ) : null}
                              {!assistant.enabled ? (
                                <Tag size='small' color='gray'>
                                  {t('settings.skillGovernance.assistantDisabled', { defaultValue: 'Disabled' })}
                                </Tag>
                              ) : null}
                            </div>
                            <div className='mt-4px flex flex-wrap items-center gap-8px text-11px'>
                              {assistant.role ? (
                                <span
                                  data-testid={`assistant-template-diff-${assistant.assistantId}`}
                                  title={diffTooltip}
                                  className={hasDiff ? 'font-500 text-warning-6' : 'text-[rgb(var(--success-6))]'}
                                >
                                  {hasDiff
                                    ? t('settings.skillGovernance.templateDiffSummary', {
                                        added: assistant.templateDiff.added.length,
                                        removed: assistant.templateDiff.removed.length,
                                        defaultValue: 'Overrides +{{added}} / -{{removed}}',
                                      })
                                    : t('settings.skillGovernance.templateAligned', {
                                        defaultValue: 'Aligned with template',
                                      })}
                                </span>
                              ) : (
                                <span
                                  data-testid={`assistant-template-diff-${assistant.assistantId}`}
                                  className='text-t-tertiary'
                                >
                                  {t('settings.skillGovernance.roleUnassigned', { defaultValue: 'Unassigned' })}
                                </span>
                              )}

                              {assistant.role && (hasDiff || assistant.skillsMode === 'auto') ? (
                                <Button
                                  size='mini'
                                  type='text'
                                  className='!h-auto !px-4px !text-11px !text-primary-6'
                                  data-testid={`btn-align-assistant-${assistant.assistantId}`}
                                  onClick={() =>
                                    void runPreview({
                                      kind: 'align_assistant',
                                      assistantId: assistant.assistantId,
                                      assistantName: assistant.name,
                                    })
                                  }
                                >
                                  {t('settings.skillGovernance.alignToTemplate', { defaultValue: 'Align to template' })}
                                </Button>
                              ) : null}
                            </div>
                          </div>

                          <Select
                            size='mini'
                            style={{ width: 132 }}
                            loading={savingRoleFor === assistant.assistantId}
                            value={assistant.role ?? UNASSIGNED_ROLE_VALUE}
                            data-testid={`select-matrix-assistant-role-${assistant.assistantId}`}
                            onChange={(nextValue) =>
                              void handleAssignAssistantRole(assistant.assistantId, String(nextValue))
                            }
                          >
                            <Select.Option value={UNASSIGNED_ROLE_VALUE}>
                              {getAssistantRoleLabel(null, t)}
                            </Select.Option>
                            {ASSISTANT_ROLE_ORDER.map((roleId) => (
                              <Select.Option key={roleId} value={roleId}>
                                {getAssistantRoleLabel(roleId, t)}
                              </Select.Option>
                            ))}
                          </Select>
                        </div>
                      );
                    })}
                  </div>
                )}
              </div>
            );
          })}
        </div>
      </section>

      {/* Lower section: Skill x 4 Roles Checkbox Matrix */}
      <section
        data-testid='skill-role-matrix-table'
        className='rounded-12px border border-border-2 bg-2 p-14px md:rounded-16px md:p-18px'
      >
        <div className='mb-12px flex flex-wrap items-center justify-between gap-10px'>
          <div>
            <h2 className='m-0 text-14px font-600 text-t-primary'>
              {t('settings.skillGovernance.matrixTitle', { defaultValue: 'Skill × Role template matrix' })}
            </h2>
            <p className='m-0 mt-2px text-12px text-t-tertiary'>
              {t('settings.skillGovernance.matrixHint', {
                defaultValue:
                  'Check skills for each role template and preview impact before syncing across assigned assistants.',
              })}
            </p>
          </div>
          <div className='flex flex-wrap items-center gap-10px'>
            <Checkbox
              checked={showDormantSkills}
              onChange={setShowDormantSkills}
              data-testid='checkbox-matrix-show-dormant'
            >
              <span className='text-12px text-t-secondary'>
                {t('settings.skillGovernance.matrixShowDormant', { defaultValue: 'Show low-freq standby skills' })}
              </span>
            </Checkbox>
            <AionSearchInput
              className='w-[200px]'
              data-testid='input-matrix-skill-search'
              value={skillQuery}
              onChange={setSkillQuery}
              placeholder={t('settings.skillsHub.searchPlaceholder', { defaultValue: 'Search skills...' })}
            />
          </div>
        </div>

        <div className='overflow-x-auto rounded-10px border border-border-2 bg-base'>
          <table className='w-full border-collapse text-left text-12px'>
            <thead>
              <tr className='border-b border-border-2 bg-fill-1'>
                <th className='min-w-220px px-12px py-10px font-600 text-t-primary'>
                  {t('settings.skillGovernance.matrixSkillColumn', { defaultValue: 'Skill' })}
                </th>
                {ASSISTANT_ROLE_ORDER.map((roleId) => {
                  const estimatedChars = estimateRoleTemplatePromptChars(
                    draftTemplates[roleId],
                    overview.skills,
                    overview.indexFixedChars
                  );
                  const dirty = isRoleDirty(roleId);
                  return (
                    <th key={roleId} className='min-w-150px px-10px py-10px align-top'>
                      <div className='flex flex-col gap-4px'>
                        <div className='flex items-center gap-6px'>
                          <span className='font-600 text-t-primary'>{getAssistantRoleLabel(roleId, t)}</span>
                          <span className='text-11px font-400 text-t-tertiary'>
                            ({assistantsByGroup[roleId].length})
                          </span>
                        </div>
                        <span
                          data-testid={`role-col-chars-${roleId}`}
                          className='text-11px font-500 text-t-secondary tabular-nums'
                        >
                          {t('settings.skillGovernance.roleEstimatedChars', {
                            count: estimatedChars,
                            defaultValue: '~{{count}} chars',
                          })}
                        </span>
                        <div className='mt-2px flex flex-wrap items-center gap-4px'>
                          <Button
                            size='mini'
                            type={dirty ? 'primary' : 'outline'}
                            data-testid={`btn-preview-sync-role-${roleId}`}
                            onClick={() =>
                              void runPreview({
                                kind: 'sync_role',
                                role: roleId,
                                template: draftTemplates[roleId],
                                syncMode: 'preserve_overrides',
                              })
                            }
                          >
                            {t('settings.skillGovernance.previewAndSync', { defaultValue: 'Preview & sync' })}
                          </Button>
                          {dirty ? (
                            <Button
                              size='mini'
                              type='text'
                              data-testid={`btn-reset-role-draft-${roleId}`}
                              onClick={() => resetRoleDraft(roleId)}
                            >
                              {t('settings.skillGovernance.resetDraft', { defaultValue: 'Reset' })}
                            </Button>
                          ) : null}
                        </div>
                      </div>
                    </th>
                  );
                })}
              </tr>
            </thead>
            <tbody>
              {visibleSkills.length === 0 ? (
                <tr>
                  <td colSpan={5} className='px-12px py-24px text-center text-t-tertiary'>
                    {t('settings.skillsHub.noSearchResults', { defaultValue: 'No matching skills.' })}
                  </td>
                </tr>
              ) : (
                visibleSkills.map((skill) => {
                  const normalized = normalizeTestId(skill.name);
                  return (
                    <tr key={skill.name} className='border-b border-border-2 last:border-b-0 hover:bg-fill-1/60'>
                      <td className='px-12px py-8px'>
                        <div className='flex flex-wrap items-center gap-6px'>
                          <span className='font-500 text-t-primary'>{skill.name}</span>
                          <span className='rounded-4px border border-border-2 bg-fill-1 px-5px py-1px text-10px text-t-secondary'>
                            {getSkillTierLabel(skill.tier, t)}
                          </span>
                          <span className='text-11px text-t-tertiary tabular-nums'>
                            {skill.promptCost.indexLineChars}
                          </span>
                          {skill.isAutoInject ? (
                            <Tag size='small' color='green'>
                              {t('settings.skillGovernance.autoInjectShort', { defaultValue: 'Auto' })}
                            </Tag>
                          ) : null}
                        </div>
                      </td>
                      {ASSISTANT_ROLE_ORDER.map((roleId) => {
                        const checked = skill.isAutoInject
                          ? !draftTemplates[roleId].disabledAutoInjectSkills.includes(skill.name)
                          : draftTemplates[roleId].skills.includes(skill.name);
                        return (
                          <td key={roleId} className='px-10px py-8px'>
                            <Checkbox
                              checked={checked}
                              data-testid={`matrix-cell-${roleId}-${normalized}`}
                              onChange={() => toggleMatrixCell(roleId, skill.name, skill.isAutoInject)}
                            />
                          </td>
                        );
                      })}
                    </tr>
                  );
                })
              )}
            </tbody>
          </table>
        </div>
      </section>

      <SkillGovernancePreviewModal
        visible={pendingPreview !== null}
        title={modalTitle}
        preview={previewSnapshot?.result ?? null}
        loading={previewLoading}
        submitting={applying}
        canConfirm={
          Boolean(previewSnapshot) &&
          !previewLoading &&
          !previewError &&
          previewSnapshot?.requestSeq === previewRequestSeqRef.current
        }
        error={previewError}
        syncMode={pendingPreview?.kind === 'sync_role' ? pendingPreview.syncMode : undefined}
        onSyncModeChange={
          pendingPreview?.kind === 'sync_role'
            ? (nextMode) => {
                if (applying) return;
                void runPreview({
                  ...pendingPreview,
                  syncMode: nextMode,
                });
              }
            : undefined
        }
        onConfirm={() => void handleConfirmPreview()}
        onCancel={closePreviewModal}
      />
    </div>
  );
};

export default SkillRoleMatrixTab;
