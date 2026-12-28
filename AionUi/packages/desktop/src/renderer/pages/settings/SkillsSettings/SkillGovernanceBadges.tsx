/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type {
  AssistantRoleId,
  SkillAuditAssetItem,
  SkillAuditFinding,
  SkillAuditSnapshot,
  SkillPromptCost,
  SkillTier,
  SkillUsage30d,
} from '@/common/types/skillGovernance';
import { Select } from '@arco-design/web-react';
import type { TFunction } from 'i18next';
import React from 'react';
import { useTranslation } from 'react-i18next';
import {
  SKILL_TIER_ORDER,
  formatGovernanceDate,
  formatGovernanceDateTime,
  resolveEffectiveLastUsedAt,
  resolveSkillUsageBadge,
} from './skillGovernanceHelpers';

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

export function getAuditBlockerLabel(code: string, t: TFunction, ledgerReadyDate?: string): string {
  switch (code) {
    case 'ledger_immature':
      if (ledgerReadyDate) {
        return t('settings.skillGovernance.blockerLedgerImmatureReady', {
          date: ledgerReadyDate,
          defaultValue: 'Runtime ledger < 30 days (ready {{date}})',
        });
      }
      return t('settings.skillGovernance.blockerLedgerImmature', {
        defaultValue: 'Runtime ledger < 30 days',
      });
    case 'export_stale':
      return t('settings.skillGovernance.blockerExportStale', {
        defaultValue: 'Runtime export stale (>24h)',
      });
    case 'index_lagging':
      return t('settings.skillGovernance.blockerIndexLagging', {
        defaultValue: 'Shared memory index lagging',
      });
    case 'sessions_unscanned':
      return t('settings.skillGovernance.blockerSessionsUnscanned', {
        defaultValue: 'Sessions remaining unscanned',
      });
    case 'source_blind':
      return t('settings.skillGovernance.blockerSourceBlind', {
        defaultValue: 'Source blind spot (Codex CLI / unobservable reads)',
      });
    case 'incomplete_index':
      return t('settings.skillGovernance.blockerIncompleteIndex', {
        defaultValue: 'Shared memory index incomplete',
      });
    case 'incomplete_listing':
      return t('settings.skillGovernance.blockerIncompleteListing', {
        defaultValue: 'Session listing incomplete',
      });
    case 'incomplete_session':
      return t('settings.skillGovernance.blockerIncompleteSession', {
        defaultValue: 'Session reading incomplete',
      });
    case 'timeout':
      return t('settings.skillGovernance.blockerTimeout', {
        defaultValue: 'Audit scan reached time budget',
      });
    default:
      return code;
  }
}

export function getAssetOriginLabel(origin: string, t: TFunction): string {
  switch (origin) {
    case 'shared_primary':
      return t('settings.skillGovernance.originSharedPrimary', { defaultValue: 'Shared primary' });
    case 'shared_extra':
      return t('settings.skillGovernance.originSharedExtra', { defaultValue: 'Shared extra' });
    case 'core_builtin':
    case 'builtin':
      return t('settings.skillGovernance.originCoreBuiltin', { defaultValue: 'AionUi built-in' });
    case 'core_user':
      return t('settings.skillGovernance.originCoreUser', { defaultValue: 'AionUi catalog' });
    default:
      return origin;
  }
}

export function getAssetStatusLabel(status: string, t: TFunction): string | null {
  switch (status) {
    case 'synced':
      return null;
    case 'catalog_stale':
      return t('settings.skillGovernance.assetStatusCatalogStale', { defaultValue: 'Description stale' });
    case 'catalog_hidden':
      return t('settings.skillGovernance.assetStatusCatalogHidden', { defaultValue: 'Hidden in catalog' });
    case 'catalog_missing':
      return t('settings.skillGovernance.assetStatusCatalogMissing', { defaultValue: 'Missing from catalog' });
    case 'shadowed_by_builtin':
      return t('settings.skillGovernance.assetStatusShadowedByBuiltin', { defaultValue: 'Overlaps built-in' });
    case 'variant_drift':
      return t('settings.skillGovernance.assetStatusVariantDrift', { defaultValue: 'SKILL.md differs' });
    case 'external_only':
      return t('settings.skillGovernance.assetStatusExternalOnly', { defaultValue: 'Shared repo only' });
    default:
      return status;
  }
}

export function getHiddenReasonLabel(reason: string, t: TFunction): string {
  switch (reason) {
    case 'deleted':
      return t('settings.skillGovernance.hiddenReasonDeleted', { defaultValue: 'Deleted' });
    case 'disabled':
      return t('settings.skillGovernance.hiddenReasonDisabled', { defaultValue: 'Disabled' });
    default:
      return reason;
  }
}

export function getFindingTitle(code: string, t: TFunction): string {
  switch (code) {
    case 'catalog_stale':
      return t('settings.skillGovernance.findingTitleCatalogStale', {
        defaultValue: 'Catalog description out of sync',
      });
    case 'catalog_hidden':
      return t('settings.skillGovernance.findingTitleCatalogHidden', {
        defaultValue: 'Hidden in AionUi catalog',
      });
    case 'catalog_missing':
      return t('settings.skillGovernance.findingTitleCatalogMissing', {
        defaultValue: 'Missing from AionUi catalog',
      });
    case 'untracked_skill':
      return t('settings.skillGovernance.findingTitleUntrackedSkill', {
        defaultValue: 'Untracked skill in shared repo',
      });
    case 'headroom_low':
      return t('settings.skillGovernance.findingTitleHeadroomLow', {
        defaultValue: 'Description byte headroom low',
      });
    case 'link_conflict':
      return t('settings.skillGovernance.findingTitleLinkConflict', {
        defaultValue: 'CLI hub link conflict',
      });
    case 'shadowed_by_builtin':
      return t('settings.skillGovernance.findingTitleShadowedByBuiltin', {
        defaultValue: 'Same name as built-in skill',
      });
    case 'variant_drift':
      return t('settings.skillGovernance.findingTitleVariantDrift', {
        defaultValue: 'SKILL.md differs from built-in',
      });
    case 'uncommitted_changes':
      return t('settings.skillGovernance.findingTitleUncommittedChanges', {
        defaultValue: 'Uncommitted shared repo changes',
      });
    default:
      return code;
  }
}

export function getFindingGuidance(finding: Pick<SkillAuditFinding, 'code'>, t: TFunction): string {
  switch (finding.code) {
    case 'catalog_stale':
      return t('settings.skillGovernance.findingGuidanceCatalogStale', {
        defaultValue:
          'Click Refresh in the top governance bar to sync enabled user skill descriptions from disk. Built-in, deleted, and disabled skills are never overwritten or revived.',
      });
    case 'catalog_hidden':
      return t('settings.skillGovernance.findingGuidanceCatalogHidden', {
        defaultValue:
          'This skill is deleted or disabled in AionUi and will not be auto-restored. Re-import or re-enable manually only if you want it back.',
      });
    case 'catalog_missing':
      return t('settings.skillGovernance.findingGuidanceCatalogMissing', {
        defaultValue:
          "Present in the shared skills repo but missing from AionUi's active catalog. Check hub links or import manually if needed.",
      });
    case 'untracked_skill':
      return t('settings.skillGovernance.findingGuidanceUntrackedSkill', {
        defaultValue:
          'This skill directory is untracked in .agents Git. Review and either commit intentionally or clean up temporary drafts.',
      });
    case 'headroom_low':
      return t('settings.skillGovernance.findingGuidanceHeadroomLow', {
        defaultValue:
          'Description byte budget headroom is low. Tighten verbose SKILL.md descriptions or move unused skills to cold standby.',
      });
    case 'link_conflict':
      return t('settings.skillGovernance.findingGuidanceLinkConflict', {
        defaultValue:
          'A real directory or wrong link conflicts with hub sync in a CLI skills folder. Run sync-shared-hub.ps1 -Action Status to inspect and resolve.',
      });
    case 'shadowed_by_builtin':
      return t('settings.skillGovernance.findingGuidanceShadowedByBuiltin', {
        defaultValue:
          'Shares a name with an AionUi built-in skill. Confirm which variant should stay active; AionUi will not auto-overwrite either side.',
      });
    case 'variant_drift':
      return t('settings.skillGovernance.findingGuidanceVariantDrift', {
        defaultValue:
          'Only SKILL.md (LF-normalized) was compared. Inspect both files manually before deciding whether to keep separate variants or align them.',
      });
    case 'uncommitted_changes':
      return t('settings.skillGovernance.findingGuidanceUncommittedChanges', {
        defaultValue:
          'The shared .agents repository has uncommitted changes. Review with git status when convenient (informational only).',
      });
    default:
      return t('settings.skillGovernance.findingGuidanceDefault', {
        defaultValue: 'Review this finding manually; no automatic changes will be applied.',
      });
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
      label =
        badge.observedActiveDays > 0
          ? t('settings.skillGovernance.usageActiveDays', {
              days: badge.observedActiveDays,
              defaultValue: 'Active · {{days}}d',
            })
          : t('settings.skillGovernance.usageActiveRecent', {
              defaultValue: 'Recently active',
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

  const effectiveLastUsedAt = resolveEffectiveLastUsedAt(usage30d);
  const lastUsedText =
    effectiveLastUsedAt !== null
      ? formatGovernanceDateTime(effectiveLastUsedAt, i18n.language)
      : t('settings.skillGovernance.usageNever', { defaultValue: 'None' });

  const activeLine =
    badge.observedActiveDays7d !== null
      ? t('settings.skillGovernance.usageTooltipActiveDaysWith7d', {
          activeDays: badge.observedActiveDays,
          activeDays7d: badge.observedActiveDays7d,
          lastUsed: lastUsedText,
          defaultValue: '30d active days: {{activeDays}} (7d: {{activeDays7d}}) · Last used: {{lastUsed}}',
        })
      : t('settings.skillGovernance.usageTooltipActiveDays', {
          activeDays: badge.observedActiveDays,
          lastUsed: lastUsedText,
          defaultValue: '30d active days: {{activeDays}} · Last used: {{lastUsed}}',
        });

  let runtimeLine = t('settings.skillGovernance.usageTooltipRuntime', {
    sessions: usage30d.runtimeSessions,
    shows: usage30d.runtimeShowCount,
    cats: usage30d.runtimeCatCount,
    defaultValue: 'Runtime ledger: {{sessions}} session(s) (show {{shows}}, cat {{cats}})',
  });
  if (typeof usage30d.runtimeProtocolLoads === 'number') {
    runtimeLine += t('settings.skillGovernance.usageTooltipRuntimeProtocol', {
      loads: usage30d.runtimeProtocolLoads,
      defaultValue: ', protocol {{loads}}',
    });
  }
  if (typeof usage30d.runtimeNativeCalls === 'number' && usage30d.runtimeNativeCalls > 0) {
    runtimeLine += t('settings.skillGovernance.usageTooltipRuntimeNative', {
      calls: usage30d.runtimeNativeCalls,
      defaultValue: ', native {{calls}}',
    });
  }

  const memoryLine =
    typeof usage30d.memoryActiveDays30d === 'number'
      ? t('settings.skillGovernance.usageTooltipMemoryWithDays', {
          sessions: usage30d.memorySessions,
          activeDays: usage30d.memoryActiveDays30d,
          defaultValue: 'Shared memory: {{sessions}} session(s) ({{activeDays}} active day(s))',
        })
      : t('settings.skillGovernance.usageTooltipMemory', {
          sessions: usage30d.memorySessions,
          defaultValue: 'Shared memory: {{sessions}} session(s)',
        });

  const tooltipLines = [activeLine, runtimeLine, memoryLine];
  if (usage30d.silentReadsUnobserved) {
    tooltipLines.push(
      t('settings.skillGovernance.usageSilentReadsNotice', {
        defaultValue: 'Note: silent file reads performed directly by CLI drivers are not observed.',
      })
    );
  }

  return (
    <span className='inline-flex flex-wrap items-center gap-6px'>
      <span
        data-testid={`skill-usage-badge-${normalized}`}
        data-usage-kind={badge.kind}
        title={tooltipLines.join('\n')}
        className={`inline-flex items-center rounded-4px border px-6px py-1px text-11px font-500 tabular-nums ${badgeClass}`}
      >
        {label}
      </span>
      {badge.kind === 'active' && effectiveLastUsedAt !== null ? (
        <span data-testid={`skill-last-used-${normalized}`} className='text-11px text-t-tertiary tabular-nums'>
          {t('settings.skillGovernance.usageLastUsedInline', {
            time: lastUsedText,
            defaultValue: 'Last used {{time}}',
          })}
        </span>
      ) : null}
    </span>
  );
};

export const SkillOriginMetaBadges: React.FC<{
  skillName: string;
  assetItem?: SkillAuditAssetItem | null;
}> = ({ skillName, assetItem }) => {
  const { t, i18n } = useTranslation();
  if (!assetItem) return null;

  const normalized = normalizeTestId(skillName);
  const rawOrigins = Array.isArray(assetItem.origins) ? assetItem.origins : [];
  const hasSharedOrigin = rawOrigins.some((o) => o === 'shared_primary' || o === 'shared_extra');
  const displayOrigins = rawOrigins.filter((o) => !(o === 'core_user' && hasSharedOrigin));
  const statusLabel = getAssetStatusLabel(assetItem.status, t);
  const isAttentionStatus = assetItem.status === 'catalog_stale' || assetItem.status === 'catalog_missing';
  const hasUpdatedAt =
    typeof assetItem.lastCommitAtMs === 'number' &&
    Number.isFinite(assetItem.lastCommitAtMs) &&
    assetItem.lastCommitAtMs > 0;

  if (displayOrigins.length === 0 && !statusLabel && !hasUpdatedAt) {
    return null;
  }

  return (
    <span className='inline-flex flex-wrap items-center gap-4px' data-testid={`skill-origin-meta-${normalized}`}>
      {displayOrigins.map((origin) => (
        <span
          key={origin}
          data-testid={`skill-origin-badge-${normalized}-${origin}`}
          className='inline-flex items-center rounded-4px border border-border-2 bg-fill-1 px-5px py-1px text-10px font-500 text-t-secondary'
        >
          {getAssetOriginLabel(origin, t)}
        </span>
      ))}
      {statusLabel ? (
        <span
          data-testid={`skill-asset-status-${normalized}`}
          className={`inline-flex items-center rounded-4px border px-5px py-1px text-10px font-500 ${
            isAttentionStatus
              ? 'border-[rgba(var(--warning-6),0.28)] bg-[rgba(var(--warning-6),0.10)] text-warning-6'
              : 'border-[rgba(var(--primary-6),0.24)] bg-[rgba(var(--primary-6),0.06)] text-primary-6'
          }`}
        >
          {statusLabel}
        </span>
      ) : null}
      {assetItem.variantDiffers && assetItem.status !== 'variant_drift' ? (
        <span
          data-testid={`skill-variant-drift-${normalized}`}
          className='inline-flex items-center rounded-4px border border-[rgba(var(--primary-6),0.24)] bg-[rgba(var(--primary-6),0.06)] px-5px py-1px text-10px font-500 text-primary-6'
        >
          {t('settings.skillGovernance.assetStatusVariantDrift', { defaultValue: 'SKILL.md differs' })}
        </span>
      ) : null}
      {hasUpdatedAt ? (
        <span data-testid={`skill-updated-at-${normalized}`} className='text-11px text-t-tertiary tabular-nums'>
          {t('settings.skillGovernance.skillUpdatedAt', {
            time: formatGovernanceDate(assetItem.lastCommitAtMs, i18n.language),
            defaultValue: 'Updated {{time}}',
          })}
        </span>
      ) : null}
    </span>
  );
};

export const SkillUsageSourceBreakdown: React.FC<{
  usage30d: SkillUsage30d;
}> = ({ usage30d }) => {
  const { t, i18n } = useTranslation();
  const effectiveLastUsedAt = resolveEffectiveLastUsedAt(usage30d);
  const lastUsedText =
    effectiveLastUsedAt !== null
      ? formatGovernanceDateTime(effectiveLastUsedAt, i18n.language)
      : t('settings.skillGovernance.usageNever', { defaultValue: 'None' });

  const has7d = typeof usage30d.observedActiveDays7d === 'number' && Number.isFinite(usage30d.observedActiveDays7d);
  const hasProtocol =
    typeof usage30d.runtimeProtocolLoads === 'number' && Number.isFinite(usage30d.runtimeProtocolLoads);
  const hasNative =
    typeof usage30d.runtimeNativeCalls === 'number' &&
    Number.isFinite(usage30d.runtimeNativeCalls) &&
    usage30d.runtimeNativeCalls > 0;
  const hasMemoryDays =
    typeof usage30d.memoryActiveDays30d === 'number' && Number.isFinite(usage30d.memoryActiveDays30d);

  let runtimeDetail = t('settings.skillGovernance.usageTooltipRuntime', {
    sessions: usage30d.runtimeSessions,
    shows: usage30d.runtimeShowCount,
    cats: usage30d.runtimeCatCount,
    defaultValue: 'Runtime ledger: {{sessions}} session(s) (show {{shows}}, cat {{cats}})',
  });
  if (hasProtocol) {
    runtimeDetail += t('settings.skillGovernance.usageTooltipRuntimeProtocol', {
      loads: usage30d.runtimeProtocolLoads,
      defaultValue: ', protocol {{loads}}',
    });
  }
  if (hasNative) {
    runtimeDetail += t('settings.skillGovernance.usageTooltipRuntimeNative', {
      calls: usage30d.runtimeNativeCalls,
      defaultValue: ', native {{calls}}',
    });
  }

  const memoryDetail = hasMemoryDays
    ? t('settings.skillGovernance.usageTooltipMemoryWithDays', {
        sessions: usage30d.memorySessions,
        activeDays: usage30d.memoryActiveDays30d,
        defaultValue: 'Shared memory: {{sessions}} session(s) ({{activeDays}} active day(s))',
      })
    : t('settings.skillGovernance.usageTooltipMemory', {
        sessions: usage30d.memorySessions,
        defaultValue: 'Shared memory: {{sessions}} session(s)',
      });

  return (
    <div
      data-testid='skill-usage-source-breakdown'
      className='mt-8px flex flex-col gap-4px rounded-8px border border-border-2 bg-fill-1 px-10px py-8px text-11px text-t-secondary'
    >
      <div className='font-600 text-t-primary'>
        {t('settings.skillGovernance.usageBreakdownTitle', {
          defaultValue: '30-day observability (separated by source)',
        })}
      </div>
      <div className='tabular-nums'>
        {has7d
          ? t('settings.skillGovernance.usageTooltipActiveDaysWith7d', {
              activeDays: usage30d.observedActiveDays,
              activeDays7d: usage30d.observedActiveDays7d,
              lastUsed: lastUsedText,
              defaultValue: '30d active days: {{activeDays}} (7d: {{activeDays7d}}) · Last used: {{lastUsed}}',
            })
          : t('settings.skillGovernance.usageTooltipActiveDays', {
              activeDays: usage30d.observedActiveDays,
              lastUsed: lastUsedText,
              defaultValue: '30d active days: {{activeDays}} · Last used: {{lastUsed}}',
            })}
      </div>
      <div className='tabular-nums'>{runtimeDetail}</div>
      <div className='tabular-nums'>{memoryDetail}</div>
      {usage30d.silentReadsUnobserved ? (
        <div className='text-t-tertiary'>
          {t('settings.skillGovernance.usageSilentReadsNotice', {
            defaultValue: 'Note: silent file reads performed directly by CLI drivers are not observed.',
          })}
        </div>
      ) : null}
    </div>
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
