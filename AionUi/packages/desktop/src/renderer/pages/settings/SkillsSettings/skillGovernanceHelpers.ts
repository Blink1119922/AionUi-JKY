/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type { Assistant } from '@/common/types/agent/assistantTypes';
import type {
  AssistantRoleId,
  SkillAuditSnapshot,
  SkillGovernanceAssistantItem,
  SkillGovernanceSkillItem,
  SkillGovernanceSkippedSuggestion,
  SkillRoleTemplate,
  SkillTier,
  SkillUsage30d,
} from '@/common/types/skillGovernance';
import { formatDateTime } from '@/renderer/services/i18n/format';
import { getAssistantsUsingSkill } from './SkillUsedByStack';

export const ASSISTANT_ROLE_ORDER: readonly AssistantRoleId[] = ['controller', 'executor', 'scout', 'specialist'];

export const SKILL_TIER_ORDER: readonly SkillTier[] = ['core', 'role', 'dormant'];

const PROTECTED_CORE_SKILLS = new Set(['shared-memory', 'handoff']);

export function isProtectedCoreSkill(skillName: string): boolean {
  return PROTECTED_CORE_SKILLS.has(skillName.toLowerCase());
}

export type SkillUsageBadgeKind = 'active' | 'low' | 'observing' | 'insufficient_data' | 'exempt';

export interface SkillUsageBadgeInfo {
  kind: SkillUsageBadgeKind;
  totalSessions: number;
  ageDays: number;
  observationDays: number;
}

export function isAuditCoverageComplete(auditSnapshot: SkillAuditSnapshot | null | undefined): boolean {
  if (!auditSnapshot?.coverage) return false;
  return Boolean(auditSnapshot.coverage.memoryComplete && auditSnapshot.coverage.runtimeLedger);
}

export function formatSkippedSuggestionItem(item: string | SkillGovernanceSkippedSuggestion): string {
  if (typeof item === 'string') return item;
  const label = item.skillName || item.id || '';
  return item.reason ? `${label}: ${item.reason}` : label;
}

export function resolveSkillUsageBadge(
  usage: SkillUsage30d,
  auditSnapshot: SkillAuditSnapshot | null | undefined
): SkillUsageBadgeInfo {
  const totalSessions = (usage.runtimeSessions ?? 0) + (usage.memorySessions ?? 0);
  const ageDays = Math.max(0, usage.ageDays ?? 0);
  const observationDays = Math.max(1, usage.observationDays ?? 21);
  const normalizedStatus = (usage.status ?? '').toLowerCase();

  if (normalizedStatus === 'active' || totalSessions > 0) {
    return { kind: 'active', totalSessions, ageDays, observationDays };
  }
  if (normalizedStatus === 'exempt') {
    return { kind: 'exempt', totalSessions, ageDays, observationDays };
  }
  if (normalizedStatus === 'observing') {
    return { kind: 'observing', totalSessions, ageDays, observationDays };
  }
  if (normalizedStatus === 'insufficient_data' || normalizedStatus === 'insufficient') {
    return { kind: 'insufficient_data', totalSessions, ageDays, observationDays };
  }
  if (ageDays < observationDays) {
    return { kind: 'observing', totalSessions, ageDays, observationDays };
  }
  if (auditSnapshot?.coverage && !isAuditCoverageComplete(auditSnapshot)) {
    return { kind: 'insufficient_data', totalSessions, ageDays, observationDays };
  }
  return { kind: 'low', totalSessions, ageDays, observationDays };
}

export function resolveRoleTemplateEffectiveSkills(
  template: SkillRoleTemplate | null | undefined,
  skills: readonly Pick<SkillGovernanceSkillItem, 'name' | 'isAutoInject'>[]
): string[] {
  if (!template) return [];
  const disabledAuto = new Set(template.disabledAutoInjectSkills ?? []);
  const autoInjected = skills
    .filter((skill) => skill.isAutoInject && !disabledAuto.has(skill.name))
    .map((skill) => skill.name);
  return Array.from(new Set([...(template.skills ?? []), ...autoInjected]));
}

export function estimateRoleTemplatePromptChars(
  template: SkillRoleTemplate | null | undefined,
  skills: readonly SkillGovernanceSkillItem[],
  indexFixedChars: number
): number {
  const effectiveNames = resolveRoleTemplateEffectiveSkills(template, skills);
  if (effectiveNames.length === 0) {
    return 0;
  }
  const skillByName = new Map(skills.map((skill) => [skill.name, skill]));
  let total = Math.max(0, indexFixedChars);
  for (const name of effectiveNames) {
    total += skillByName.get(name)?.promptCost.indexLineChars ?? 0;
  }
  return total;
}

export function computeTemplateDiff(
  effectiveSkills: readonly string[],
  templateEffectiveSkills: readonly string[]
): { added: string[]; removed: string[] } {
  const effectiveSet = new Set(effectiveSkills);
  const templateSet = new Set(templateEffectiveSkills);
  const added = Array.from(effectiveSet)
    .filter((name) => !templateSet.has(name))
    .toSorted();
  const removed = Array.from(templateSet)
    .filter((name) => !effectiveSet.has(name))
    .toSorted();
  return { added, removed };
}

function buildFallbackAssistantFromGovernance(gov: SkillGovernanceAssistantItem): Assistant {
  return {
    id: gov.assistantId,
    source: (gov.source === 'builtin' || gov.source === 'generated' ? gov.source : 'user') as Assistant['source'],
    name: gov.name,
    name_i18n: {},
    description_i18n: {},
    enabled: gov.enabled,
    sort_order: 0,
    agent_id: '',
    enabled_skills: gov.effectiveSkills,
    custom_skill_names: [],
    disabled_builtin_skills: [],
    context_i18n: {},
    prompts: [],
    prompts_i18n: {},
    models: [],
    agent_status: 'unchecked',
    team_selectable: true,
    deletable: gov.source === 'user',
  };
}

/**
 * Resolves the authoritative list of assistants using a skill.
 * Prefers backend governance `usedByAssistantIds` (which accurately expands `auto`-mode
 * assistants and auto-injected built-in skills) and falls back to client-side scanning
 * only when governance overview data is not yet available.
 */
export function resolveUsedByAssistants(
  skillName: string,
  assistants: Assistant[],
  governanceSkill?: SkillGovernanceSkillItem | null,
  governanceAssistants?: readonly SkillGovernanceAssistantItem[]
): Assistant[] {
  if (!governanceSkill) {
    return getAssistantsUsingSkill(skillName, assistants);
  }
  const assistantById = new Map(assistants.map((assistant) => [assistant.id, assistant]));
  const govAssistantById = new Map((governanceAssistants ?? []).map((assistant) => [assistant.assistantId, assistant]));
  const resolved: Assistant[] = [];
  for (const id of governanceSkill.usedByAssistantIds ?? []) {
    const existing = assistantById.get(id);
    if (existing) {
      resolved.push(existing);
      continue;
    }
    const govFallback = govAssistantById.get(id);
    if (govFallback) {
      resolved.push(buildFallbackAssistantFromGovernance(govFallback));
    }
  }
  return resolved;
}

export function formatSignedDelta(delta: number): string {
  if (delta > 0) return `+${delta}`;
  return String(delta);
}

/**
 * Safely formats either an epoch-ms number, Date, or ISO-8601 timestamp string
 * via `formatDateTime` without throwing `RangeError: Invalid time value`.
 */
export function formatGovernanceDateTime(
  value: string | number | Date | null | undefined,
  language?: string | null
): string {
  if (value === null || value === undefined || value === '') {
    return '';
  }
  const date = value instanceof Date ? value : new Date(value);
  if (!Number.isFinite(date.getTime())) {
    return String(value);
  }
  return formatDateTime(date, language);
}
