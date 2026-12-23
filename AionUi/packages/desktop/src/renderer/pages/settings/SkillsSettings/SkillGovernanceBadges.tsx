/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type {
  AssistantRoleId,
  SkillAuditSnapshot,
  SkillPromptCost,
  SkillTier,
  SkillUsage30d,
} from '@/common/types/skillGovernance';
import { Select } from '@arco-design/web-react';
import type { TFunction } from 'i18next';
import React from 'react';
import { useTranslation } from 'react-i18next';
import { SKILL_TIER_ORDER, formatGovernanceDateTime, resolveSkillUsageBadge } from './skillGovernanceHelpers';

const normalizeTestId = (name: string): string => name.replace(/[:/\s<>"'|?*]/g, '-');

export function getSkillTierLabel(tier: SkillTier, t: TFunction): string {
  switch (tier) {
    case 'core':
      return t('settings.skillGovernance.tierCore', { defaultValue: 'Core pinned' });
    case 'role':
      return t('settings.skillGovernance.tierRole', { defaultValue: 'Role regular' });
    case 'dormant':
      return t('settings.skillGovernance.tierDormant', { defaultValue: 'Low-freq standby' });
  }
}

export function getAssistantRoleLabel(role: AssistantRoleId | null | undefined, t: TFunction): string {
  switch (role) {
    case 'controller':
      return t('settings.skillGovernance.roleController', { defaultValue: 'Controller & Planning' });
    case 'executor':
      return t('settings.skillGovernance.roleExecutor', { defaultValue: 'Coding & Execution' });
    case 'scout':
      return t('settings.skillGovernance.roleScout', { defaultValue: 'Recon & Review' });
    case 'specialist':
      return t('settings.skillGovernance.roleSpecialist', { defaultValue: 'Specialist' });
    default:
      return t('settings.skillGovernance.roleUnassigned', { defaultValue: 'Unassigned' });
  }
}

export function getArchiveBlockerLabel(code: string, t: TFunction): string {
  switch (code) {
    case 'STILL_ATTACHED':
      return t('settings.skillGovernance.blockerStillAttached', {
        defaultValue: 'Still enabled on one or more assistants',
      });
    case 'PROTECTED_SKILL':
      return t('settings.skillGovernance.blockerProtectedSkill', {
        defaultValue: 'Protected core infrastructure skill cannot be moved',
      });
    case 'BUILTIN_SKILL':
      return t('settings.skillGovernance.blockerBuiltinSkill', {
        defaultValue: 'Built-in skills cannot be moved to extra standby',
      });
    case 'CORE':
    case 'CORE_TIER':
      return t('settings.skillGovernance.blockerCoreTier', {
        defaultValue: 'Core pinned skills cannot be archived; demote tier first',
      });
    case 'NOT_DORMANT':
      return t('settings.skillGovernance.blockerNotDormant', {
        defaultValue: 'Skill tier must be set to low-freq standby first',
      });
    case 'IN_TEMPLATE':
      return t('settings.skillGovernance.blockerInTemplate', {
        defaultValue: 'Still included in a role template',
      });
    case 'NOT_CUSTOM':
      return t('settings.skillGovernance.blockerNotCustom', {
        defaultValue: 'Only custom user skills can be archived',
      });
    case 'NOT_ARCHIVED':
      return t('settings.skillGovernance.blockerNotArchived', {
        defaultValue: 'Skill is not currently archived in extra standby',
      });
    case 'LOCAL_ONLY':
    case 'NON_LOCAL_MODE':
      return t('settings.skillGovernance.blockerNonLocalMode', {
        defaultValue: 'Cold standby move is only allowed in local desktop mode',
      });
    case 'ISOLATED_DISABLED':
      return t('settings.skillGovernance.blockerIsolatedDisabled', {
        defaultValue: 'Cold standby hub paths are not configured in isolated mode',
      });
    case 'DESTINATION_EXISTS':
    case 'TARGET_EXISTS':
      return t('settings.skillGovernance.blockerTargetExists', {
        defaultValue: 'A conflicting directory already exists at the destination',
      });
    case 'WHOLE_ROOT_JUNCTION':
      return t('settings.skillGovernance.blockerWholeRootJunction', {
        defaultValue: 'Target CLI skills root is a whole-directory junction',
      });
    case 'UNSAFE_ROOT':
      return t('settings.skillGovernance.blockerUnsafeRoot', {
        defaultValue: 'Target skills directory failed safety root validation',
      });
    case 'UNSAFE_SOURCE':
      return t('settings.skillGovernance.blockerUnsafeSource', {
        defaultValue: 'Source skill directory or SKILL.md failed safety validation',
      });
    case 'NOT_SHARED':
      return t('settings.skillGovernance.blockerNotShared', {
        defaultValue: 'Skill is not located in the shared hub primary directory',
      });
    case 'INVALID_NAME':
      return t('settings.skillGovernance.blockerInvalidName', {
        defaultValue: 'Skill name contains unsupported characters',
      });
    case 'ROAMING_PROTECTED':
      return t('settings.skillGovernance.blockerRoamingProtected', {
        defaultValue: 'Formal Roaming AionUi directory is protected',
      });
    case 'CLIENT_CONFLICT':
    case 'ENTITY_CONFLICT':
      return t('settings.skillGovernance.blockerEntityConflict', {
        defaultValue: 'A non-junction real folder exists in a CLI skills directory',
      });
    default:
      return code;
  }
}

export function getSuggestionActionLabel(action: string, t: TFunction): string {
  switch (action) {
    case 'demote_to_dormant':
      return t('settings.skillGovernance.suggestionActionDemote', {
        defaultValue: 'Demote to low-freq standby',
      });
    case 'promote_to_role':
      return t('settings.skillGovernance.suggestionActionPromote', {
        defaultValue: 'Promote to role regular',
      });
    default:
      return action;
  }
}

export function getSuggestionReasonLabel(reason: string, t: TFunction): string {
  switch (reason) {
    case 'unused_30d':
      return t('settings.skillGovernance.suggestionReasonUnused30d', {
        defaultValue: 'No observed usage in the last 30 days',
      });
    case 'frequently_used_30d':
      return t('settings.skillGovernance.suggestionReasonFrequent30d', {
        defaultValue: 'Frequently used in the last 30 days',
      });
    default:
      return reason;
  }
}

export const SkillPromptCostBadge: React.FC<{
  skillName: string;
  promptCost: SkillPromptCost;
}> = ({ skillName, promptCost }) => {
  const { t } = useTranslation();
  const normalized = normalizeTestId(skillName);
  const costTooltip = promptCost.truncated
    ? t('settings.skillGovernance.promptCostTruncatedTooltip', {
        indexChars: promptCost.indexLineChars,
        rawChars: promptCost.rawDescriptionChars,
        injectedChars: promptCost.injectedDescriptionChars,
        defaultValue:
          'First-turn index line: {{indexChars}} chars (description {{rawChars}} chars, truncated to {{injectedChars}} chars at the 200-char cap).',
      })
    : t('settings.skillGovernance.promptCostTooltip', {
        indexChars: promptCost.indexLineChars,
        rawChars: promptCost.rawDescriptionChars,
        defaultValue: 'First-turn index line: {{indexChars}} chars (description {{rawChars}} chars).',
      });

  return (
    <span className='inline-flex items-center gap-4px'>
      <span
        data-testid={`skill-prompt-cost-${normalized}`}
        title={costTooltip}
        className='inline-flex items-center rounded-4px border border-border-2 bg-fill-1 px-6px py-1px text-11px font-500 text-t-secondary tabular-nums'
      >
        {t('settings.skillGovernance.promptCostChars', {
          count: promptCost.indexLineChars,
          defaultValue: '{{count}} chars',
        })}
      </span>
      {promptCost.truncated ? (
        <span
          data-testid={`skill-truncated-badge-${normalized}`}
          title={costTooltip}
          className='inline-flex items-center rounded-4px border border-[rgba(var(--warning-6),0.28)] bg-[rgba(var(--warning-6),0.10)] px-5px py-1px text-10px font-600 text-warning-6'
        >
          {t('settings.skillGovernance.promptCostTruncated', { defaultValue: 'Truncated (>200)' })}
        </span>
      ) : null}
    </span>
  );
};

export const SkillUsageBadge: React.FC<{
  skillName: string;
  usage30d: SkillUsage30d;
  auditSnapshot?: SkillAuditSnapshot | null;
}> = ({ skillName, usage30d, auditSnapshot }) => {
  const { t, i18n } = useTranslation();
  const normalized = normalizeTestId(skillName);
  const badge = resolveSkillUsageBadge(usage30d, auditSnapshot);

  let label: string;
  let badgeClass: string;
  switch (badge.kind) {
    case 'active':
      label = t('settings.skillGovernance.usageActive', {
        count: badge.totalSessions,
        defaultValue: 'Active ({{count}})',
      });
      badgeClass = 'border-[rgba(var(--success-6),0.28)] bg-[rgba(var(--success-6),0.10)] text-[rgb(var(--success-6))]';
      break;
    case 'observing':
      label = t('settings.skillGovernance.usageObserving', {
        ageDays: badge.ageDays,
        observationDays: badge.observationDays,
        defaultValue: 'Observing {{ageDays}}/{{observationDays}}d',
      });
      badgeClass = 'border-[rgba(var(--primary-6),0.28)] bg-[rgba(var(--primary-6),0.08)] text-primary-6';
      break;
    case 'exempt':
      label = t('settings.skillGovernance.usageExempt', {
        defaultValue: 'Core exempt',
      });
      badgeClass = 'border-[rgba(var(--primary-6),0.24)] bg-[rgba(var(--primary-6),0.06)] text-primary-6';
      break;
    case 'insufficient_data':
      label = t('settings.skillGovernance.usageInsufficientData', {
        defaultValue: 'Insufficient data',
      });
      badgeClass = 'border-[rgba(var(--warning-6),0.28)] bg-[rgba(var(--warning-6),0.10)] text-warning-6';
      break;
    case 'low':
    default:
      label = t('settings.skillGovernance.usageLow', { defaultValue: 'Low usage' });
      badgeClass = 'border-border-2 bg-fill-2 text-t-tertiary';
      break;
  }

  const lastUsedText =
    typeof usage30d.lastUsedAt === 'number' && usage30d.lastUsedAt > 0
      ? formatGovernanceDateTime(usage30d.lastUsedAt, i18n.language)
      : t('settings.skillGovernance.usageNever', { defaultValue: 'None' });

  const tooltipLines = [
    t('settings.skillGovernance.usageTooltipSummary', {
      runtimeSessions: usage30d.runtimeSessions,
      shows: usage30d.runtimeShowCount,
      cats: usage30d.runtimeCatCount,
      memorySessions: usage30d.memorySessions,
      activeDays: usage30d.observedActiveDays,
      lastUsed: lastUsedText,
      defaultValue:
        '30d runtime sessions: {{runtimeSessions}} (show {{shows}}, cat {{cats}}), shared memory sessions: {{memorySessions}}, active days: {{activeDays}}, last used: {{lastUsed}}.',
    }),
  ];
  if (usage30d.silentReadsUnobserved) {
    tooltipLines.push(
      t('settings.skillGovernance.usageSilentReadsNotice', {
        defaultValue: 'Note: silent file reads performed directly by CLI drivers are not observed.',
      })
    );
  }

  return (
    <span
      data-testid={`skill-usage-badge-${normalized}`}
      data-usage-kind={badge.kind}
      title={tooltipLines.join('\n')}
      className={`inline-flex items-center rounded-4px border px-6px py-1px text-11px font-500 ${badgeClass}`}
    >
      {label}
    </span>
  );
};

export const SkillTierSelect: React.FC<{
  value: SkillTier;
  onChange: (tier: SkillTier) => void;
  disabled?: boolean;
  testId?: string;
}> = ({ value, onChange, disabled, testId }) => {
  const { t } = useTranslation();
  return (
    <div
      className='inline-flex'
      onClick={(e) => e.stopPropagation()}
      onMouseDown={(e) => e.stopPropagation()}
      onKeyDown={(e) => e.stopPropagation()}
    >
      <Select
        size='mini'
        aria-label={t('settings.skillGovernance.tierLabel', { defaultValue: 'Skill tier' })}
        data-testid={testId}
        value={value}
        disabled={disabled}
        style={{ width: 132 }}
        onChange={(nextValue) => onChange(nextValue as SkillTier)}
      >
        {SKILL_TIER_ORDER.map((tier) => (
          <Select.Option key={tier} value={tier}>
            {getSkillTierLabel(tier, t)}
          </Select.Option>
        ))}
      </Select>
    </div>
  );
};
