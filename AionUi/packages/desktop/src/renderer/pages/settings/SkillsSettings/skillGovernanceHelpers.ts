/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type { Assistant } from '@/common/types/agent/assistantTypes';
import type {
  AssistantRoleId,
  SkillAuditFinding,
  SkillAuditFindingSeverity,
  SkillAuditSnapshot,
  SkillGovernanceAssistantItem,
  SkillGovernanceSkillItem,
  SkillGovernanceSkippedSuggestion,
  SkillGovernanceSuggestion,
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
  observedActiveDays: number;
  observedActiveDays7d: number | null;
  lastUsedAt: number | null;
  ageDays: number;
  observationDays: number;
}

export interface ResolvedAuditEligibility {
  eligible: boolean;
  blockers: string[];
  ledgerReadyAtMs: number | null;
  fromExplicitEligibility: boolean;
}

export function isAuditCoverageComplete(auditSnapshot: SkillAuditSnapshot | null | undefined): boolean {
  if (!auditSnapshot?.coverage) return false;
  return Boolean(auditSnapshot.coverage.memoryComplete && auditSnapshot.coverage.runtimeLedger);
}

/**
 * Resolves demotion eligibility from either v2 `auditSnapshot.eligibility` or
 * legacy `auditSnapshot.coverage` without fabricating missing values.
 */
export function resolveAuditEligibility(
  auditSnapshot: SkillAuditSnapshot | null | undefined
): ResolvedAuditEligibility | null {
  if (!auditSnapshot) return null;
  if (auditSnapshot.eligibility) {
    const rawReadyAt = auditSnapshot.eligibility.ledgerReadyAtMs;
    return {
      eligible: Boolean(auditSnapshot.eligibility.eligible),
      blockers: Array.isArray(auditSnapshot.eligibility.blockers) ? [...auditSnapshot.eligibility.blockers] : [],
      ledgerReadyAtMs:
        typeof rawReadyAt === 'number' && Number.isFinite(rawReadyAt) && rawReadyAt > 0 ? rawReadyAt : null,
      fromExplicitEligibility: true,
    };
  }
  return {
    eligible: isAuditCoverageComplete(auditSnapshot),
    blockers: Array.isArray(auditSnapshot.coverage?.gaps) ? [...auditSnapshot.coverage.gaps] : [],
    ledgerReadyAtMs: null,
    fromExplicitEligibility: false,
  };
}

export function resolveEffectiveLastUsedAt(usage: SkillUsage30d | null | undefined): number | null {
  if (!usage) return null;
  const candidates = [usage.lastUsedAt, usage.memoryLastUsedAt].filter(
    (v): v is number => typeof v === 'number' && Number.isFinite(v) && v > 0
  );
  if (candidates.length === 0) return null;
  return Math.max(...candidates);
}

/**
 * Checks whether any observability channel saw activity in the 30-day window.
 * Deliberately never adds `runtimeSessions + memorySessions` because the two
 * sources overlap on the same sessions.
 *
 * When Core provides the v2 day-shifted `memoryActiveDays30d`, memory-side
 * activity is judged by the shifted day counts rather than the unshifted
 * snapshot `memorySessions` count (which can linger after the last active day
 * rolls out of the 30-day window). Falls back to `memorySessions` only when
 * `memoryActiveDays30d` is absent (legacy snapshots/backends).
 */
export function hasObservedSkillActivity(usage: SkillUsage30d | null | undefined): boolean {
  if (!usage) return false;
  const hasRuntimeOrWindowActivity =
    (usage.observedActiveDays ?? 0) > 0 ||
    (usage.observedActiveDays7d ?? 0) > 0 ||
    (usage.runtimeSessions ?? 0) > 0 ||
    (usage.runtimeProtocolLoads ?? 0) > 0 ||
    (usage.runtimeNativeCalls ?? 0) > 0;
  if (hasRuntimeOrWindowActivity) {
    return true;
  }
  if (typeof usage.memoryActiveDays30d === 'number' && Number.isFinite(usage.memoryActiveDays30d)) {
    return usage.memoryActiveDays30d > 0 || (usage.memoryActiveDays7d ?? 0) > 0;
  }
  return (usage.memorySessions ?? 0) > 0 || (usage.memoryActiveDays7d ?? 0) > 0;
}

export function isSkillUnobserved30d(usage: SkillUsage30d | null | undefined): boolean {
  if (!usage) return false;
  return !hasObservedSkillActivity(usage);
}

export function isActionableDemotionSuggestion(suggestion: SkillGovernanceSuggestion): boolean {
  return suggestion.action === 'demote_to_dormant';
}

export function normalizeFindingSeverity(severity: string | null | undefined): SkillAuditFindingSeverity {
  return severity === 'attention' ? 'attention' : 'info';
}

export function sortAuditFindings(findings: readonly SkillAuditFinding[] | null | undefined): SkillAuditFinding[] {
  if (!findings || findings.length === 0) return [];
  const attention: SkillAuditFinding[] = [];
  const info: SkillAuditFinding[] = [];
  for (const finding of findings) {
    if (normalizeFindingSeverity(finding.severity) === 'attention') {
      attention.push(finding);
    } else {
      info.push(finding);
    }
  }
  return [...attention, ...info];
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
  const observedActiveDays = Math.max(0, usage.observedActiveDays ?? 0);
  const observedActiveDays7d =
    typeof usage.observedActiveDays7d === 'number' && Number.isFinite(usage.observedActiveDays7d)
      ? Math.max(0, usage.observedActiveDays7d)
      : null;
  const lastUsedAt = resolveEffectiveLastUsedAt(usage);
  const ageDays = Math.max(0, usage.ageDays ?? 0);
  const observationDays = Math.max(1, usage.observationDays ?? 21);
  const normalizedStatus = (usage.status ?? '').toLowerCase();
  const hasActivity = hasObservedSkillActivity(usage);

  // Observable activity always takes precedence over demotion eligibility blockers
  // so recently active skills are never masked as "insufficient data".
  if (normalizedStatus === 'active' || hasActivity) {
    return { kind: 'active', observedActiveDays, observedActiveDays7d, lastUsedAt, ageDays, observationDays };
  }
  if (normalizedStatus === 'exempt') {
    return { kind: 'exempt', observedActiveDays, observedActiveDays7d, lastUsedAt, ageDays, observationDays };
  }
  if (normalizedStatus === 'observing') {
    return { kind: 'observing', observedActiveDays, observedActiveDays7d, lastUsedAt, ageDays, observationDays };
  }
  if (normalizedStatus === 'insufficient_data' || normalizedStatus === 'insufficient') {
    return {
      kind: 'insufficient_data',
      observedActiveDays,
      observedActiveDays7d,
      lastUsedAt,
      ageDays,
      observationDays,
    };
  }
  if (ageDays < observationDays) {
    return { kind: 'observing', observedActiveDays, observedActiveDays7d, lastUsedAt, ageDays, observationDays };
  }
  const eligibility = resolveAuditEligibility(auditSnapshot);
  if (eligibility && !eligibility.eligible) {
    return {
      kind: 'insufficient_data',
      observedActiveDays,
      observedActiveDays7d,
      lastUsedAt,
      ageDays,
      observationDays,
    };
  }
  return { kind: 'low', observedActiveDays, observedActiveDays7d, lastUsedAt, ageDays, observationDays };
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

/**
 * Safely formats a date-only label (e.g. `ledgerReadyAtMs` or `lastCommitAtMs`)
 * without throwing on invalid input.
 */
export function formatGovernanceDate(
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
  try {
    return new Intl.DateTimeFormat(language || undefined, {
      year: 'numeric',
      month: '2-digit',
      day: '2-digit',
    }).format(date);
  } catch {
    return date.toISOString().slice(0, 10);
  }
}
