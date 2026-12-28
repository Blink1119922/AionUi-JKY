import { ipcBridge } from '@/common';
import type { Assistant } from '@/common/types/agent/assistantTypes';
import type {
  SkillGovernanceOverview,
  SkillGovernanceRollbackConflict,
  SkillTier,
} from '@/common/types/skillGovernance';
import { useLayoutContext } from '@/renderer/hooks/context/LayoutContext';
import {
  extractUndoConflicts,
  isHandledGovernanceConflictWarning,
  isUndoConflictError,
  useSkillGovernance,
} from '@/renderer/hooks/skills/useSkillGovernance';
import { Button, Checkbox, InputNumber, Message, Modal, Spin, Tag } from '@arco-design/web-react';
import { Delete, Help, Lightning, Puzzle } from '@icon-park/react';
import React, { useCallback, useEffect, useRef, useState, useMemo } from 'react';
import { useTranslation } from 'react-i18next';
import { useLocation, useNavigate, useSearchParams } from 'react-router-dom';
import useSWR from 'swr';
import SkillColdStandbyModal from './SkillColdStandbyModal';
import {
  SkillOriginMetaBadges,
  SkillPromptCostBadge,
  SkillTierSelect,
  SkillUsageBadge,
  getAuditBlockerLabel,
  getSkillTierLabel,
} from './SkillGovernanceBadges';
import SkillRoleMatrixTab from './SkillRoleMatrixTab';
import SkillSuggestionsDrawer from './SkillSuggestionsDrawer';
import SkillUsedByStack from './SkillUsedByStack';
import {
  formatGovernanceDate,
  formatGovernanceDateTime,
  isActionableDemotionSuggestion,
  isProtectedCoreSkill,
  isSkillUnobserved30d,
  normalizeFindingSeverity,
  resolveAuditEligibility,
  resolveUsedByAssistants,
} from './skillGovernanceHelpers';
import SettingsPageWrapper from '../components/SettingsPageWrapper';
import SettingsPageHeader from '../components/SettingsPageHeader';
import TalkToButlerButton from '@/renderer/components/base/TalkToButlerButton';
import { AionSearchInput } from '@/renderer/components/base';
import { formatDateTime } from '@/renderer/services/i18n/format';
import { buildSkillImportNotice, getSkillImportErrorMessage } from './skillImportMessages';

// Skill 信息类型 / Skill info type
interface SkillInfo {
  name: string;
  description: string;
  location: string;
  /**
   * Relative location under the builtin-skills corpus (e.g.
   * `auto-inject/cron/SKILL.md`). Present only for built-in sources; the
   * export-to-external-source flow still uses absolute `location` paths.
   */
  relative_location?: string;
  is_auto_inject: boolean;
  is_custom: boolean;
  source?: 'builtin' | 'custom' | 'cron' | 'extension';
}

const isAutoInjectedBuiltinSkill = (skill: SkillInfo) => skill.source === 'builtin' && skill.is_auto_inject;

interface SkillImportRecord {
  id: string;
  operation_id: string;
  source_label: string;
  source_path?: string;
  source_name: string;
  skill_name?: string;
  status: 'imported' | 'failed' | 'overwritten' | string;
  error_code?: string;
  error_path?: string;
  actual_bytes?: number;
  limit_bytes?: number;
  line?: number;
  column?: number;
  created_at: number;
}

interface SkillImportLimits {
  max_file_bytes: number;
  max_total_bytes: number;
}

interface SkillImportHistoryGroup {
  operationId: string;
  sourceLabel: string;
  createdAt: number;
  importedCount: number;
  failedCount: number;
  records: SkillImportRecord[];
}

// Normalize skill name for data-testid usage
const normalizeTestId = (name: string): string => {
  return name.replace(/[:/\s<>"'|?*]/g, '-');
};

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

const formatBytes = (bytes?: number): string | null => {
  if (typeof bytes !== 'number' || !Number.isFinite(bytes)) return null;
  if (bytes < 1024) return `${bytes} B`;
  const mb = bytes / (1024 * 1024);
  if (mb >= 1) return `${mb.toFixed(mb >= 10 ? 0 : 1)} MB`;
  const kb = bytes / 1024;
  return `${kb.toFixed(kb >= 10 ? 0 : 1)} KB`;
};

const buildImportHistoryGroups = (records: SkillImportRecord[]): SkillImportHistoryGroup[] => {
  const byOperation = new Map<string, SkillImportHistoryGroup>();
  for (const record of records) {
    const existing = byOperation.get(record.operation_id);
    const group =
      existing ??
      ({
        operationId: record.operation_id,
        sourceLabel: record.source_label,
        createdAt: record.created_at,
        importedCount: 0,
        failedCount: 0,
        records: [],
      } satisfies SkillImportHistoryGroup);
    group.records.push(record);
    group.createdAt = Math.max(group.createdAt, record.created_at);
    if (record.status === 'failed') {
      group.failedCount += 1;
    } else {
      group.importedCount += 1;
    }
    byOperation.set(record.operation_id, group);
  }
  return Array.from(byOperation.values()).toSorted((a, b) => b.createdAt - a.createdAt);
};

const hasImportedRecords = (group: SkillImportHistoryGroup): boolean =>
  group.records.some((r) => r.status !== 'failed');

interface SkillsHubSettingsProps {
  /** When false, renders without SettingsPageWrapper — useful for embedding in a tab */
  withWrapper?: boolean;
}

type SkillsTab = 'custom' | 'official' | 'matrix';
type TierFilter = 'all' | SkillTier | 'unobserved_30d' | 'archived';

const getSkillsTabFromState = (state: unknown): SkillsTab => {
  if (typeof state === 'object' && state !== null && 'skillsTab' in state) {
    if (state.skillsTab === 'official') return 'official';
    if (state.skillsTab === 'matrix') return 'matrix';
  }
  return 'custom';
};

interface LockedRollbackTarget {
  backupId: string;
  expectedRevision: number;
  summary: string;
}

interface PendingRollbackConflict extends LockedRollbackTarget {
  conflicts: Array<string | SkillGovernanceRollbackConflict>;
}

const isRollbackTargetValid = (
  target: LockedRollbackTarget,
  latestOverview: SkillGovernanceOverview | undefined
): boolean => {
  return Boolean(latestOverview?.lastBackup?.canRollback && latestOverview.lastBackup.backupId === target.backupId);
};

const SkillsHubSettings: React.FC<SkillsHubSettingsProps> = ({ withWrapper = true }) => {
  const { t, i18n } = useTranslation();
  const tRef = useRef(t);
  tRef.current = t;
  const layout = useLayoutContext();
  const isMobile = layout?.isMobile ?? false;
  const location = useLocation();
  const navigate = useNavigate();
  const [searchParams, setSearchParams] = useSearchParams();
  const highlightName = searchParams.get('highlight');
  const isImportHistoryView =
    location.pathname === '/settings/skills/import-history' || searchParams.get('view') === 'import-history';
  const [highlightedSkill, setHighlightedSkill] = useState<string | null>(null);
  const skillRefs = useRef<Record<string, HTMLDivElement | null>>({});
  const [loading, setLoading] = useState(false);
  const [availableSkills, setAvailableSkills] = useState<SkillInfo[]>([]);
  const [search_query, setSearchQuery] = useState('');
  const [importHistory, setImportHistory] = useState<SkillImportRecord[]>([]);
  const [importLimits, setImportLimits] = useState<SkillImportLimits | null>(null);
  const [activeTab, setActiveTab] = useState<SkillsTab>(() => getSkillsTabFromState(location.state));
  const [tierFilter, setTierFilter] = useState<TierFilter>('all');
  // Batch management (Custom tab only): multi-select skills for bulk deletion.
  const [batchMode, setBatchMode] = useState(false);
  const [selectedSkillNames, setSelectedSkillNames] = useState<Set<string>>(new Set());
  // Governance UI dialogs & inline settings.
  const [suggestionsDrawerOpen, setSuggestionsDrawerOpen] = useState(false);
  const [coldStandbyTarget, setColdStandbyTarget] = useState<{
    action: 'archive' | 'restore';
    skillName: string;
  } | null>(null);
  const [observationDaysDraft, setObservationDaysDraft] = useState<number>(21);
  const [savingObservationDays, setSavingObservationDays] = useState(false);
  const [updatingTierSkill, setUpdatingTierSkill] = useState<string | null>(null);
  const [rollbackConflictState, setRollbackConflictState] = useState<PendingRollbackConflict | null>(null);
  const [rollingBackForce, setRollingBackForce] = useState(false);
  // Assistant catalog for the "used by" avatar stacks on skill cards.
  const { data: assistantCatalog } = useSWR<Assistant[]>('assistants.list', () => ipcBridge.assistants.list.invoke());
  const {
    overview: governanceOverview,
    isLoading: governanceLoading,
    busyAction: governanceBusyAction,
    hasBridge: hasGovernanceBridge,
    skillMap: governanceSkillMap,
    assetMap: governanceAssetMap,
    getLatestOverview: getLatestGovernanceOverview,
    refreshOverview: refreshGovernanceOverview,
    previewAction: previewGovernanceAction,
    applyAction: applyGovernanceAction,
    rollback: rollbackGovernance,
    refreshSuggestions: refreshGovernanceSuggestions,
    coldStandby: runColdStandby,
  } = useSkillGovernance({ enabled: !isImportHistoryView });

  useEffect(() => {
    if (typeof governanceOverview?.settings?.observationDays === 'number') {
      setObservationDaysDraft(governanceOverview.settings.observationDays);
    }
  }, [governanceOverview?.settings?.observationDays]);

  const openSkillDetail = useCallback(
    (skillName: string) => {
      const returnTab = activeTab === 'official' ? 'official' : 'custom';
      void navigate(`/settings/skills/detail/${encodeURIComponent(skillName)}`, { state: { skillsTab: returnTab } });
    },
    [activeTab, navigate]
  );

  // "Custom" tab: only user-imported skills.
  const mySkills = useMemo(() => availableSkills.filter((s) => s.source === 'custom'), [availableSkills]);
  // "Official" tab: built-in non-auto-injected skills shown as the primary list,
  // with extension skills and auto-injected skills kept as separate read-only sections.
  const officialSkills = useMemo(
    () => availableSkills.filter((s) => s.source === 'builtin' && !s.is_auto_inject),
    [availableSkills]
  );
  const builtinAutoSkills = useMemo(() => availableSkills.filter(isAutoInjectedBuiltinSkill), [availableSkills]);
  const extensionSkills = useMemo(() => availableSkills.filter((s) => s.source === 'extension'), [availableSkills]);
  const importHistoryGroups = useMemo(() => buildImportHistoryGroups(importHistory), [importHistory]);

  const matchesQueryAndTier = useCallback(
    (list: SkillInfo[]) => {
      const lowerQuery = search_query.trim().toLowerCase();
      return list.filter((s) => {
        if (tierFilter === 'unobserved_30d') {
          const gov = governanceSkillMap.get(s.name);
          if (!gov || !isSkillUnobserved30d(gov.usage30d)) return false;
        } else if (tierFilter !== 'all' && tierFilter !== 'archived') {
          const gov = governanceSkillMap.get(s.name);
          if (!gov || gov.tier !== tierFilter) return false;
        }
        if (!lowerQuery) return true;
        return (
          s.name.toLowerCase().includes(lowerQuery) ||
          (s.description && s.description.toLowerCase().includes(lowerQuery))
        );
      });
    },
    [governanceSkillMap, search_query, tierFilter]
  );

  const unobserved30dCount = useMemo(() => {
    const scopeList =
      activeTab === 'official' ? [...officialSkills, ...extensionSkills, ...builtinAutoSkills] : mySkills;
    let count = 0;
    for (const item of scopeList) {
      const gov = governanceSkillMap.get(item.name);
      if (gov && isSkillUnobserved30d(gov.usage30d)) {
        count += 1;
      }
    }
    return count;
  }, [activeTab, builtinAutoSkills, extensionSkills, governanceSkillMap, mySkills, officialSkills]);

  const filteredSkills = useMemo(() => matchesQueryAndTier(mySkills), [matchesQueryAndTier, mySkills]);
  const filteredOfficialSkills = useMemo(
    () => matchesQueryAndTier(officialSkills),
    [matchesQueryAndTier, officialSkills]
  );
  const filteredExtensionSkills = useMemo(
    () => matchesQueryAndTier(extensionSkills),
    [matchesQueryAndTier, extensionSkills]
  );
  const filteredAutoSkills = useMemo(
    () => matchesQueryAndTier(builtinAutoSkills),
    [matchesQueryAndTier, builtinAutoSkills]
  );
  const filteredDormantExtras = useMemo(() => {
    const extras = governanceOverview?.dormantExtras ?? [];
    const lowerQuery = search_query.trim().toLowerCase();
    if (!lowerQuery) return extras;
    return extras.filter(
      (item) =>
        item.skillName.toLowerCase().includes(lowerQuery) ||
        (item.description && item.description.toLowerCase().includes(lowerQuery))
    );
  }, [governanceOverview?.dormantExtras, search_query]);

  const fetchData = useCallback(async () => {
    setLoading(true);
    try {
      const skills = await ipcBridge.fs.listAvailableSkills.invoke();
      setAvailableSkills(skills);

      const history = await ipcBridge.fs.listSkillImportHistory.invoke();
      setImportHistory(history as SkillImportRecord[]);

      const limits = await ipcBridge.fs.getSkillImportLimits.invoke();
      setImportLimits(limits);
    } catch (error) {
      console.error('Failed to fetch skills:', error);
      Message.error(tRef.current('settings.skillsHub.fetchError', { defaultValue: 'Failed to fetch skills' }));
    } finally {
      setLoading(false);
    }
  }, []);

  const reloadAvailableSkills = useCallback(async () => {
    try {
      const skills = await ipcBridge.fs.listAvailableSkills.invoke();
      setAvailableSkills(skills);
    } catch (error) {
      console.error('Failed to reload skills:', error);
    }
  }, []);

  const handleColdStandby = useCallback(
    async (params: {
      action: 'archive' | 'restore';
      skillName: string;
      dryRun?: boolean;
      expectedRevision?: number;
    }) => {
      const result = await runColdStandby(params);
      if (!params.dryRun) {
        await reloadAvailableSkills();
      }
      return result;
    },
    [reloadAvailableSkills, runColdStandby]
  );

  useEffect(() => {
    void fetchData();
  }, [fetchData]);

  // When deep-linked to a specific skill, open the tab that actually contains it
  // so the highlight/scroll below can find its rendered card.
  useEffect(() => {
    if (!highlightName || loading) return;
    const target = availableSkills.find((s) => s.name === highlightName);
    if (target) {
      setTierFilter('all');
      setActiveTab(target.source === 'custom' ? 'custom' : 'official');
    }
  }, [highlightName, loading, availableSkills]);

  // Scroll to and highlight a skill when navigated with ?highlight=skillName
  useEffect(() => {
    if (!highlightName || loading) return;
    const el = skillRefs.current[highlightName];
    if (el) {
      // Small delay to ensure layout is settled
      requestAnimationFrame(() => {
        el.scrollIntoView({ behavior: 'smooth', block: 'center' });
        setHighlightedSkill(highlightName);
        // Clear highlight after animation
        const timer = setTimeout(() => setHighlightedSkill(null), 2000);
        // Clean up the search param so refreshing won't re-highlight
        setSearchParams({}, { replace: true });
        return () => clearTimeout(timer);
      });
    }
  }, [highlightName, loading, availableSkills, setSearchParams]);

  const showImportHistory = useCallback(() => {
    void navigate('/settings/skills/import-history');
  }, [navigate]);

  const showSkillList = useCallback(() => {
    void navigate('/settings/skills');
  }, [navigate]);

  const handleImport = async (skillPath: string) => {
    try {
      const result = await ipcBridge.fs.importSkills.invoke({ skill_path: skillPath });
      const notice = buildSkillImportNotice(result, t);
      if (notice.type === 'error') {
        Message.error(notice.message);
      } else if (notice.type === 'warning') {
        Message.warning(notice.message);
      } else {
        Message.success(notice.message);
      }
      if (notice.importedNames.length > 0) {
        setSearchQuery('');
        void fetchData();
        if (hasGovernanceBridge) void refreshGovernanceOverview();
      } else if (notice.type !== 'success') {
        void fetchData();
      }
    } catch (error) {
      console.error('Failed to import skill:', error);
      Message.error(getSkillImportErrorMessage(error, t));
    }
  };

  const handleDelete = async (skillName: string) => {
    try {
      await ipcBridge.fs.deleteSkill.invoke({ skill_name: skillName });
      Message.success(t('settings.skillsHub.deleteSuccess', { defaultValue: 'Skill deleted' }));
      void fetchData();
      if (hasGovernanceBridge) void refreshGovernanceOverview();
    } catch (error) {
      console.error('Failed to delete skill:', error);
      Message.error(t('settings.skillsHub.deleteError', { defaultValue: 'Error deleting skill' }));
    }
  };

  const handleQuickTierChange = useCallback(
    async (skillName: string, nextTier: SkillTier) => {
      setUpdatingTierSkill(skillName);
      try {
        await applyGovernanceAction({
          type: 'set_config',
          skillTiers: { [skillName]: nextTier },
        });
        Message.success(
          t('settings.skillGovernance.tierUpdated', {
            name: skillName,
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
        setUpdatingTierSkill(null);
      }
    },
    [applyGovernanceAction, t]
  );

  const handleSaveObservationDays = useCallback(async () => {
    const clamped = Math.min(30, Math.max(14, Math.round(observationDaysDraft)));
    setObservationDaysDraft(clamped);
    setSavingObservationDays(true);
    try {
      await applyGovernanceAction({
        type: 'set_config',
        observationDays: clamped,
      });
      Message.success(
        t('settings.skillGovernance.observationDaysSaved', {
          days: clamped,
          defaultValue: 'Observation window saved ({{days}} days)',
        })
      );
    } catch (error) {
      console.error('Failed to save observation days:', error);
      if (!isHandledGovernanceConflictWarning(error)) {
        Message.error(
          t('settings.skillGovernance.actionFailed', { defaultValue: 'Failed to update skill governance' })
        );
      }
    } finally {
      setSavingObservationDays(false);
    }
  }, [applyGovernanceAction, observationDaysDraft, t]);

  const handleRefreshSuggestions = useCallback(async () => {
    try {
      const result = await refreshGovernanceSuggestions();
      const refreshedCount = typeof result.catalogRefreshedCount === 'number' ? result.catalogRefreshedCount : 0;
      if (refreshedCount > 0) {
        await reloadAvailableSkills();
        if (result.status === 'ingested') {
          Message.success(
            t('settings.skillGovernance.refreshCatalogAndSnapshotSuccess', {
              count: refreshedCount,
              defaultValue: 'Synced {{count}} skill description(s) from disk and refreshed the audit snapshot',
            })
          );
          return;
        }
        Message.success(
          t('settings.skillGovernance.refreshCatalogOnlySuccess', {
            count: refreshedCount,
            defaultValue: 'Synced {{count}} skill description(s) from disk',
          })
        );
      }
      switch (result.status) {
        case 'ingested':
          Message.success(
            t('settings.skillGovernance.refreshIngested', {
              defaultValue: 'Latest daily governance snapshot ingested',
            })
          );
          break;
        case 'already_latest':
          Message.info(
            t('settings.skillGovernance.refreshAlreadyLatest', {
              defaultValue: 'Governance suggestions are already up to date',
            })
          );
          break;
        case 'no_staging_file':
          Message.info(
            t('settings.skillGovernance.refreshNoStagingFile', {
              defaultValue: 'No new daily audit snapshot found in exchange folder',
            })
          );
          break;
        case 'isolated_disabled':
          Message.warning(
            t('settings.skillGovernance.refreshIsolatedDisabled', {
              defaultValue: 'Suggestion ingestion is disabled in isolated mode without configured exchange path',
            })
          );
          break;
      }
    } catch (error) {
      console.error('Failed to refresh governance suggestions:', error);
      Message.error(
        t('settings.skillGovernance.refreshFailed', {
          defaultValue: 'Failed to refresh governance suggestions',
        })
      );
    }
  }, [refreshGovernanceSuggestions, reloadAvailableSkills, t]);

  const warnRollbackTargetChanged = useCallback(() => {
    Message.warning(
      tRef.current('settings.skillGovernance.rollbackTargetChanged', {
        defaultValue: 'The latest rollback backup has changed. Please review and confirm rollback again.',
      })
    );
  }, []);

  // Invalidate an open force-rollback modal immediately if the server's latest backup changes.
  useEffect(() => {
    if (!rollbackConflictState) return;
    if (!isRollbackTargetValid(rollbackConflictState, governanceOverview)) {
      setRollbackConflictState(null);
      warnRollbackTargetChanged();
    }
  }, [governanceOverview, rollbackConflictState, warnRollbackTargetChanged]);

  const executeRollback = useCallback(
    async (lockedTarget: LockedRollbackTarget, force: boolean) => {
      try {
        const result = await rollbackGovernance({
          force,
          expectedRevision: lockedTarget.expectedRevision,
        });
        setRollbackConflictState(null);
        Message.success(
          t('settings.skillGovernance.rollbackSuccess', {
            count: result.restoredAssistantIds.length,
            defaultValue: 'Rolled back {{count}} assistant(s) to previous state',
          })
        );
      } catch (error) {
        if (!force && isUndoConflictError(error)) {
          const latest = getLatestGovernanceOverview();
          if (!isRollbackTargetValid(lockedTarget, latest)) {
            setRollbackConflictState(null);
            warnRollbackTargetChanged();
            return;
          }
          setRollbackConflictState({
            ...lockedTarget,
            conflicts: extractUndoConflicts(error),
          });
          return;
        }
        if (isHandledGovernanceConflictWarning(error)) {
          setRollbackConflictState(null);
          return;
        }
        console.error('Failed to rollback governance change:', error);
        Message.error(
          t('settings.skillGovernance.actionFailed', { defaultValue: 'Failed to update skill governance' })
        );
      }
    },
    [getLatestGovernanceOverview, rollbackGovernance, t, warnRollbackTargetChanged]
  );

  const handleRequestRollback = useCallback(() => {
    const backup = governanceOverview?.lastBackup;
    if (!backup?.canRollback || typeof governanceOverview?.revision !== 'number') return;
    const lockedTarget: LockedRollbackTarget = {
      backupId: backup.backupId,
      expectedRevision: governanceOverview.revision,
      summary: backup.summary,
    };
    Modal.confirm({
      title: t('settings.skillGovernance.rollbackConfirmTitle', {
        defaultValue: 'Roll back last governance change?',
      }),
      content: (
        <div className='text-13px text-t-secondary'>
          <div>
            {t('settings.skillGovernance.rollbackConfirmContent', {
              summary: lockedTarget.summary,
              defaultValue: 'This restores assistant skill assignments from backup: {{summary}}',
            })}
          </div>
        </div>
      ),
      okButtonProps: { status: 'warning' },
      okText: t('settings.skillGovernance.rollbackButton', { defaultValue: 'Roll back previous' }),
      onOk: async () => {
        if (!isRollbackTargetValid(lockedTarget, getLatestGovernanceOverview())) {
          warnRollbackTargetChanged();
          return;
        }
        await executeRollback(lockedTarget, false);
      },
    });
  }, [
    executeRollback,
    getLatestGovernanceOverview,
    governanceOverview?.lastBackup,
    governanceOverview?.revision,
    t,
    warnRollbackTargetChanged,
  ]);

  const handleForceRollbackConfirm = useCallback(async () => {
    const target = rollbackConflictState;
    if (!target) return;
    if (!isRollbackTargetValid(target, getLatestGovernanceOverview())) {
      setRollbackConflictState(null);
      warnRollbackTargetChanged();
      return;
    }
    setRollingBackForce(true);
    try {
      await executeRollback(target, true);
    } finally {
      setRollingBackForce(false);
    }
  }, [executeRollback, getLatestGovernanceOverview, rollbackConflictState, warnRollbackTargetChanged]);

  const exitBatchMode = useCallback(() => {
    setBatchMode(false);
    setSelectedSkillNames(new Set());
  }, []);

  const toggleSkillSelected = useCallback((skillName: string) => {
    setSelectedSkillNames((prev) => {
      const next = new Set(prev);
      if (next.has(skillName)) {
        next.delete(skillName);
      } else {
        next.add(skillName);
      }
      return next;
    });
  }, []);

  const handleBatchDelete = useCallback(() => {
    if (selectedSkillNames.size === 0) return;
    Modal.confirm({
      title: t('settings.skillsHub.batchDeleteConfirmTitle', { defaultValue: 'Delete Skills' }),
      content: (
        <div>
          <div>
            {t('settings.skillsHub.batchDeleteConfirmContent', {
              count: selectedSkillNames.size,
              defaultValue: `Are you sure you want to delete the ${selectedSkillNames.size} selected skill(s)?`,
            })}
          </div>
          <div className='text-12px text-t-tertiary mt-8px'>
            {t('settings.skillsHub.deleteAffectsNewOnlyHint', {
              defaultValue:
                'Deleting only affects new conversations. Skills already selected in existing conversations keep working.',
            })}
          </div>
        </div>
      ),
      okButtonProps: { status: 'warning' },
      okText: t('common.delete', { defaultValue: 'Delete' }),
      wrapClassName: 'modal-delete-skill',
      onOk: async () => {
        const names = Array.from(selectedSkillNames);
        const results = await Promise.allSettled(
          names.map((name) => ipcBridge.fs.deleteSkill.invoke({ skill_name: name }))
        );
        const successCount = results.filter((r) => r.status === 'fulfilled').length;
        const failedCount = results.length - successCount;
        if (failedCount === 0) {
          Message.success(
            t('settings.skillsHub.batchDeleteSuccess', {
              count: successCount,
              defaultValue: `Deleted ${successCount} skill(s)`,
            })
          );
        } else if (successCount > 0) {
          Message.warning(
            t('settings.skillsHub.batchDeletePartial', {
              successCount,
              failedCount,
              defaultValue: `Deleted ${successCount} skill(s), ${failedCount} failed`,
            })
          );
        } else {
          Message.error(t('settings.skillsHub.deleteError', { defaultValue: 'Error deleting skill' }));
        }
        exitBatchMode();
        void fetchData();
        if (hasGovernanceBridge) void refreshGovernanceOverview();
      },
    });
  }, [selectedSkillNames, exitBatchMode, fetchData, hasGovernanceBridge, refreshGovernanceOverview, t]);

  const handleManualImport = async () => {
    try {
      const result = await ipcBridge.dialog.showOpen.invoke({
        properties: ['openFile', 'openDirectory'],
        filters: [{ name: 'Skill folders or zip archives', extensions: ['zip'] }],
      });
      if (result && result.length > 0) {
        await handleImport(result[0]);
      }
    } catch (error) {
      console.error('Failed to open directory dialog:', error);
    }
  };

  const getImportHistoryStatusLabel = (group: SkillImportHistoryGroup) => {
    if (group.failedCount > 0 && hasImportedRecords(group)) {
      return t('settings.skillsHub.importHistoryStatusPartial', { defaultValue: 'Partial' });
    }
    if (group.failedCount > 0) {
      return t('settings.skillsHub.importHistoryStatusFailed', { defaultValue: 'Failed' });
    }
    if (group.records.some((record) => record.status === 'overwritten')) {
      return t('settings.skillsHub.importHistoryStatusOverwritten', { defaultValue: 'Overwritten' });
    }
    return t('settings.skillsHub.importHistoryStatusSuccess', { defaultValue: 'Success' });
  };

  const getImportHistoryStatusClass = (group: SkillImportHistoryGroup) => {
    if (group.failedCount > 0) {
      return 'bg-[rgba(var(--warning-6),0.10)] text-warning-6 border-[rgba(var(--warning-6),0.20)]';
    }
    if (group.records.some((record) => record.status === 'overwritten')) {
      return 'bg-[rgba(var(--warning-6),0.10)] text-warning-6 border-[rgba(var(--warning-6),0.20)]';
    }
    return 'bg-[rgba(var(--success-6),0.10)] text-[rgb(var(--success-6))] border-[rgba(var(--success-6),0.20)]';
  };

  const getFailedImportRepairTitle = (record: SkillImportRecord) => {
    switch (record.error_code) {
      case 'SKILL_IMPORT_FILE_TOO_LARGE':
        return t('settings.skillsHub.importHistoryRepairFileTooLarge', {
          defaultValue: 'Repair: remove the oversized file and import again',
        });
      case 'SKILL_IMPORT_TOTAL_TOO_LARGE':
        return t('settings.skillsHub.importHistoryRepairTotalTooLarge', {
          defaultValue: 'Repair: remove unrelated large files and import again',
        });
      case 'SKILL_INVALID_FRONTMATTER':
        return t('settings.skillsHub.importHistoryRepairFrontmatter', {
          defaultValue: 'Repair: update the SKILL.md header and import again',
        });
      case 'SKILL_IMPORT_NO_SKILL_FOUND':
        return t('settings.skillsHub.importHistoryRepairNoSkillFound', {
          defaultValue: 'Repair: choose a folder or zip that contains SKILL.md',
        });
      case 'SKILL_IMPORT_INVALID_SOURCE':
        return t('settings.skillsHub.importHistoryRepairInvalidSource', {
          defaultValue: 'Repair: choose a skill folder, parent folder, or zip file',
        });
      case 'SKILL_IMPORT_INVALID_ZIP':
        return t('settings.skillsHub.importHistoryRepairInvalidZip', {
          defaultValue: 'Repair: create the zip again and import it',
        });
      case 'SKILL_IMPORT_SYMLINK_ENTRY':
        return t('settings.skillsHub.importHistoryRepairSymlinkEntry', {
          defaultValue: 'Repair: replace linked files with real files and import again',
        });
      case 'SKILL_IMPORT_INVALID_NAME':
        return t('settings.skillsHub.importHistoryRepairInvalidName', {
          defaultValue: 'Repair: rename the skill using lowercase letters, numbers, and hyphens',
        });
      default:
        return t('settings.skillsHub.importHistoryRepairFailed', {
          defaultValue: 'Repair: check this skill package and import again',
        });
    }
  };

  const getFailedImportDescription = (record: SkillImportRecord) => {
    const actual = formatBytes(record.actual_bytes);
    const limit = formatBytes(record.limit_bytes);
    switch (record.error_code) {
      case 'SKILL_IMPORT_FILE_TOO_LARGE':
        if (record.error_path && actual && limit) {
          return t('settings.skillsHub.importHistoryFileTooLargeDescription', {
            path: record.error_path,
            actual,
            limit,
            defaultValue: `${record.error_path} is ${actual}, over the ${limit} per-file limit. This file will not be copied into the skill directory.`,
          });
        }
        break;
      case 'SKILL_IMPORT_TOTAL_TOO_LARGE':
        if (actual && limit) {
          return t('settings.skillsHub.importHistoryTotalTooLargeDescription', {
            actual,
            limit,
            defaultValue: `This skill is ${actual}, over the ${limit} total size limit.`,
          });
        }
        break;
      case 'SKILL_INVALID_FRONTMATTER':
        return t('settings.skillsHub.importHistoryFrontmatterDescription', {
          defaultValue: 'The SKILL.md header could not be parsed, so the skill description could not be read.',
        });
      case 'SKILL_IMPORT_NO_SKILL_FOUND':
        return t('settings.skillsHub.importHistoryNoSkillFoundDescription', {
          defaultValue: 'The selected location does not contain a valid SKILL.md file.',
        });
      case 'SKILL_IMPORT_INVALID_SOURCE':
        return t('settings.skillsHub.importHistoryInvalidSourceDescription', {
          defaultValue: 'The selected item is not a folder or zip file that can be imported as a skill.',
        });
      case 'SKILL_IMPORT_INVALID_ZIP':
        return t('settings.skillsHub.importHistoryInvalidZipDescription', {
          defaultValue: 'The zip file could not be opened or extracted.',
        });
      case 'SKILL_IMPORT_SYMLINK_ENTRY':
        return t('settings.skillsHub.importHistorySymlinkEntryDescription', {
          defaultValue: 'This package contains linked files, which are not copied during import.',
        });
      case 'SKILL_IMPORT_INVALID_NAME':
        return t('settings.skillsHub.importHistoryInvalidNameDescription', {
          defaultValue: 'The skill name cannot be used as a folder name.',
        });
      default:
        break;
    }
    return t('settings.skillsHub.importHistoryFailedDescription', {
      defaultValue: 'This skill package could not be imported.',
    });
  };

  const renderFailedImportDetails = (record: SkillImportRecord) => {
    const actual = formatBytes(record.actual_bytes);
    const limit = formatBytes(record.limit_bytes);
    const detailLines: string[] = [];
    if (record.error_path) {
      detailLines.push(
        t('settings.skillsHub.importHistoryFileLine', {
          path: record.error_path,
          defaultValue: `File: ${record.error_path}`,
        })
      );
    }
    if (actual && limit) {
      detailLines.push(
        t('settings.skillsHub.importHistorySizeLine', {
          actual,
          limit,
          defaultValue: `Size: ${actual}, limit: ${limit}`,
        })
      );
    }
    if (typeof record.line === 'number' && typeof record.column === 'number') {
      detailLines.push(
        t('settings.skillsHub.importHistoryLocationLine', {
          line: record.line,
          column: record.column,
          defaultValue: `Location: line ${record.line}, column ${record.column}`,
        })
      );
    }
    const source = record.source_path || record.source_name;
    if (source) {
      detailLines.push(
        t('settings.skillsHub.importHistorySourceLine', {
          source,
          defaultValue: `Source: ${source}`,
        })
      );
    }

    return (
      <div className='mt-10px border border-[rgba(var(--warning-6),0.24)] bg-[rgba(var(--warning-6),0.08)] rd-10px px-12px py-10px'>
        <div className='flex items-start gap-8px'>
          <span className='shrink-0 mt-1px text-warning-6 text-13px'>!</span>
          <div className='min-w-0 text-12px leading-relaxed text-warning-6'>
            <div className='font-semibold text-warning-6'>{getFailedImportRepairTitle(record)}</div>
            <div className='mt-2px'>{getFailedImportDescription(record)}</div>
            {detailLines.length > 0 && (
              <ul className='mt-6px m-0 p-0 list-none flex flex-col gap-2px'>
                {detailLines.map((line) => (
                  <li key={line} className='truncate' title={line}>
                    {line}
                  </li>
                ))}
              </ul>
            )}
          </div>
        </div>
      </div>
    );
  };

  const importHistoryContent = (
    <div data-testid='skill-import-history-page' className='flex flex-col h-full w-full'>
      <div className='space-y-16px pb-24px'>
        <div className='px-[16px] md:px-[32px] py-20px bg-base rd-16px md:rd-24px shadow-sm border border-b-base'>
          <div className='flex flex-col sm:flex-row sm:items-start justify-between gap-12px'>
            <div>
              <div className='flex items-center gap-10px'>
                <span className='text-16px md:text-18px text-t-primary font-bold tracking-tight'>
                  {t('settings.skillsHub.importHistoryTitle', { defaultValue: 'Import history' })}
                </span>
              </div>
              <p className='mt-6px text-12px text-t-tertiary leading-relaxed'>
                {t('settings.skillsHub.importHistoryDescription', {
                  defaultValue: 'If an import fails, follow the note in the record and import again.',
                })}
              </p>
            </div>
            <button
              data-testid='btn-back-to-skills'
              className='flex items-center justify-center px-14px py-7px bg-base border border-border-1 hover:border-border-2 hover:bg-fill-1 text-t-primary rd-8px shadow-sm transition-all focus:outline-none shrink-0 cursor-pointer whitespace-nowrap text-13px font-medium'
              onClick={showSkillList}
            >
              {t('settings.skillsHub.backToSkills', { defaultValue: 'Back to skills' })}
            </button>
          </div>
        </div>

        <div className='px-[16px] md:px-[32px] py-16px bg-base rd-16px md:rd-24px shadow-sm border border-b-base'>
          {importHistoryGroups.length === 0 ? (
            <div className='border border-dashed border-border-1 bg-fill-1 rd-10px px-12px py-14px text-12px text-t-tertiary'>
              {t('settings.skillsHub.importHistoryEmpty', { defaultValue: 'No import records yet.' })}
            </div>
          ) : (
            <div className='flex flex-col gap-8px'>
              {importHistoryGroups.map((group) => {
                const failedRecords = group.records.filter((record) => record.status === 'failed');
                const importedNames = group.records
                  .filter((record) => record.status !== 'failed')
                  .map((record) => record.skill_name || record.source_name)
                  .filter(Boolean)
                  .join(', ');

                return (
                  <div
                    key={group.operationId}
                    data-testid={`skill-import-history-record-${normalizeTestId(group.sourceLabel)}`}
                    className={`border rd-12px px-12px py-10px ${
                      failedRecords.length > 0
                        ? 'border-[rgba(var(--warning-6),0.28)] bg-[rgba(var(--warning-6),0.03)]'
                        : 'border-border-1 bg-fill-1'
                    }`}
                  >
                    <div className='flex flex-col sm:flex-row sm:items-start justify-between gap-8px'>
                      <div className='min-w-0'>
                        <div className='flex items-center gap-8px min-w-0'>
                          <span className='text-13px font-semibold text-t-primary truncate' title={group.sourceLabel}>
                            {group.sourceLabel}
                          </span>
                          <span
                            className={`shrink-0 border text-11px px-6px py-1px rd-4px font-medium ${getImportHistoryStatusClass(group)}`}
                          >
                            {getImportHistoryStatusLabel(group)}
                          </span>
                        </div>
                        <div className='mt-5px flex flex-wrap gap-x-8px gap-y-2px text-12px text-t-tertiary'>
                          <span>{formatDateTime(group.createdAt, i18n.language)}</span>
                          {importedNames && <span>{importedNames}</span>}
                        </div>
                      </div>
                    </div>

                    {failedRecords.map((record) => (
                      <div key={record.id}>{renderFailedImportDetails(record)}</div>
                    ))}
                  </div>
                );
              })}
            </div>
          )}
        </div>
      </div>
    </div>
  );

  // Shared governance metadata strip shown under skill description when overview is available.
  const renderSkillGovernanceMeta = (skillName: string) => {
    const gov = governanceSkillMap.get(skillName);
    if (!gov) return null;
    const assetItem = governanceAssetMap.get(skillName);
    return (
      <div className='mt-4px flex flex-wrap items-center gap-6px'>
        <SkillPromptCostBadge skillName={skillName} promptCost={gov.promptCost} />
        <SkillUsageBadge
          skillName={skillName}
          usage30d={gov.usage30d}
          auditSnapshot={governanceOverview?.auditSnapshot}
        />
        <SkillOriginMetaBadges skillName={skillName} assetItem={assetItem} />
        {gov.usedByDisabledAssistantCount > 0 ? (
          <span
            data-testid={`skill-disabled-used-by-${normalizeTestId(skillName)}`}
            className='text-11px text-t-tertiary'
          >
            {t('settings.skillGovernance.disabledUsedByHint', {
              count: gov.usedByDisabledAssistantCount,
              defaultValue: '+{{count}} disabled',
            })}
          </span>
        ) : null}
      </div>
    );
  };

  // Read-only skill card used by the Official / Extension / Auto-injected sections.
  const renderReadonlySkillCard = (skill: SkillInfo, variant: 'official' | 'extension' | 'auto', testId?: string) => {
    const isAuto = variant === 'auto';
    const isExtension = variant === 'extension';
    const accent = isAuto ? 'success' : 'primary';
    const gov = governanceSkillMap.get(skill.name);
    const usedByAssistants = resolveUsedByAssistants(
      skill.name,
      assistantCatalog ?? [],
      gov,
      governanceOverview?.assistants
    );
    return (
      <div
        key={skill.name}
        data-testid={testId}
        ref={(el) => {
          skillRefs.current[skill.name] = el;
        }}
        onClick={() => openSkillDetail(skill.name)}
        className={`flex flex-col sm:flex-row gap-16px p-16px bg-base border hover:border-border-1 hover:bg-fill-1 rd-12px transition-all duration-200 cursor-pointer ${highlightedSkill === skill.name ? 'border-primary-5 bg-primary-1' : 'border-transparent'}`}
      >
        <div className='shrink-0 flex items-start sm:mt-2px'>
          {isExtension || isAuto ? (
            <div
              className={`w-40px h-40px rd-10px bg-[rgba(var(--${accent}-6),0.08)] flex items-center justify-center shadow-sm`}
            >
              {isExtension ? (
                <Puzzle theme='filled' size={20} fill='rgb(var(--primary-6))' />
              ) : (
                <Lightning theme='filled' size={20} fill='rgb(var(--success-6))' />
              )}
            </div>
          ) : (
            <div
              className={`w-40px h-40px rd-10px flex items-center justify-center font-bold text-16px shadow-sm text-transform-uppercase ${getAvatarColorClass(skill.name)}`}
            >
              {skill.name.charAt(0).toUpperCase()}
            </div>
          )}
        </div>
        <div className='flex-1 min-w-0 flex flex-col justify-center gap-4px'>
          <h3 className='text-14px font-semibold text-t-primary/90 truncate m-0'>{skill.name}</h3>
          {skill.description && (
            <p className='text-13px text-t-secondary leading-relaxed line-clamp-2 m-0' title={skill.description}>
              {skill.description}
            </p>
          )}
          {renderSkillGovernanceMeta(skill.name)}
        </div>
        <div className='shrink-0 sm:self-center flex flex-wrap items-center justify-end gap-8px ps-4px'>
          {gov ? (
            <SkillTierSelect
              value={gov.tier}
              disabled={updatingTierSkill === skill.name || isProtectedCoreSkill(skill.name)}
              testId={`select-skill-tier-${normalizeTestId(skill.name)}`}
              onChange={(nextTier) => void handleQuickTierChange(skill.name, nextTier)}
            />
          ) : null}
          <SkillUsedByStack assistants={usedByAssistants} />
        </div>
      </div>
    );
  };

  const searchBox = (testId: string) => (
    <AionSearchInput
      className='shrink-0 w-[200px] hidden md:flex'
      data-testid={testId}
      placeholder={t('settings.skillsHub.searchPlaceholder', { defaultValue: 'Search skills...' })}
      value={search_query}
      onChange={setSearchQuery}
    />
  );

  // Read-only section wrapper (extension / auto-injected) using the shared list container.
  const readonlySection = (
    testId: string,
    icon: React.ReactNode,
    title: React.ReactNode,
    count: number,
    countClass: string,
    skills: SkillInfo[],
    variant: 'extension' | 'auto',
    hint?: React.ReactNode
  ) => (
    <div data-testid={testId}>
      <div className='flex items-center gap-10px mb-12px'>
        {icon}
        <span className='text-14px font-bold text-t-primary'>{title}</span>
        {hint ? (
          <span className='inline-flex shrink-0' title={typeof hint === 'string' ? hint : undefined}>
            <Help theme='outline' size={14} className='text-t-tertiary hover:text-t-secondary cursor-help shrink-0' />
          </span>
        ) : null}
        <span className={`text-12px px-10px py-2px rd-[100px] font-medium ${countClass}`}>{count}</span>
      </div>
      <div className='flex flex-col gap-8px rounded-12px border border-border-2 bg-2 p-8px md:rounded-16px md:p-10px'>
        {skills.length > 0 ? (
          skills.map((skill) => renderReadonlySkillCard(skill, variant))
        ) : (
          <div className='text-center text-t-secondary text-13px py-32px bg-fill-1 rd-12px border border-border-2 border-dashed'>
            {t('settings.skillsHub.noSearchResults', { defaultValue: 'No matching skills.' })}
          </div>
        )}
      </div>
    </div>
  );

  // Batch selection helpers scoped to the visible (filtered) custom skills.
  const allVisibleSelected = filteredSkills.length > 0 && filteredSkills.every((s) => selectedSkillNames.has(s.name));
  const toggleSelectAllVisible = () => {
    setSelectedSkillNames((prev) => {
      const next = new Set(prev);
      if (allVisibleSelected) {
        filteredSkills.forEach((s) => next.delete(s.name));
      } else {
        filteredSkills.forEach((s) => next.add(s.name));
      }
      return next;
    });
  };

  // Top governance status bar: two orthogonal rows (observable coverage vs demotion eligibility),
  // persistent audit & asset health drawer entry, refresh, rollback, and observation window.
  const auditSnapshot = governanceOverview?.auditSnapshot ?? null;
  const auditEligibility = resolveAuditEligibility(auditSnapshot);
  const actionableSuggestions = useMemo(
    () => (auditSnapshot?.suggestions ?? []).filter(isActionableDemotionSuggestion),
    [auditSnapshot?.suggestions]
  );
  const suggestionCount = actionableSuggestions.length;
  const attentionFindingsCount = useMemo(() => {
    const findings = auditSnapshot?.assets?.findings ?? [];
    if (findings.length > 0) {
      return findings.filter((item) => normalizeFindingSeverity(item.severity) === 'attention').length;
    }
    return typeof auditSnapshot?.assets?.summary?.attentionCount === 'number'
      ? auditSnapshot.assets.summary.attentionCount
      : 0;
  }, [auditSnapshot?.assets?.findings, auditSnapshot?.assets?.summary?.attentionCount]);
  const observationDaysDirty =
    governanceOverview !== undefined && observationDaysDraft !== governanceOverview.settings.observationDays;

  const observedCoverage = auditSnapshot?.coverage?.observed ?? null;
  const ledgerReadyDate = auditEligibility?.ledgerReadyAtMs
    ? formatGovernanceDate(auditEligibility.ledgerReadyAtMs, i18n.language)
    : undefined;
  const eligibilityBlockerTexts = (auditEligibility?.blockers ?? []).map((code) =>
    getAuditBlockerLabel(code, t, ledgerReadyDate)
  );

  const governanceStatusBar = governanceOverview ? (
    <div
      data-testid='skill-governance-status-bar'
      className='flex flex-col gap-10px rounded-12px border border-border-2 bg-2 px-14px py-12px md:rounded-16px'
    >
      <div className='flex flex-col gap-10px lg:flex-row lg:items-start lg:justify-between'>
        {/* Two orthogonal status rows: Row 1 observable coverage, Row 2 demotion eligibility */}
        <div className='flex min-w-0 flex-1 flex-col gap-6px text-12px'>
          {/* Row 1: Observable coverage */}
          <div data-testid='governance-coverage-row' className='flex flex-wrap items-center gap-6px text-t-secondary'>
            {auditSnapshot ? (
              observedCoverage ? (
                <span className='tabular-nums'>
                  {observedCoverage.failed > 0
                    ? t('settings.skillGovernance.coverageRowObservedWithFailed', {
                        scanned: auditSnapshot.coverage.scannedSessions ?? observedCoverage.scanned,
                        listed: observedCoverage.listed,
                        cached: observedCoverage.cached,
                        skippedBlind: observedCoverage.skippedBlind,
                        failed: observedCoverage.failed,
                        indexTime:
                          typeof observedCoverage.indexVerifiedAtMs === 'number' &&
                          observedCoverage.indexVerifiedAtMs > 0
                            ? formatGovernanceDateTime(observedCoverage.indexVerifiedAtMs, i18n.language)
                            : t('settings.skillGovernance.coverageIndexTimeUnknown', { defaultValue: 'Unknown' }),
                        defaultValue:
                          'Scanned {{scanned}} / {{listed}} sessions (cached {{cached}}, skipped blind {{skippedBlind}}, failed {{failed}}), index through {{indexTime}}; Codex CLI / silent reads excluded',
                      })
                    : t('settings.skillGovernance.coverageRowObserved', {
                        scanned: auditSnapshot.coverage.scannedSessions ?? observedCoverage.scanned,
                        listed: observedCoverage.listed,
                        cached: observedCoverage.cached,
                        skippedBlind: observedCoverage.skippedBlind,
                        indexTime:
                          typeof observedCoverage.indexVerifiedAtMs === 'number' &&
                          observedCoverage.indexVerifiedAtMs > 0
                            ? formatGovernanceDateTime(observedCoverage.indexVerifiedAtMs, i18n.language)
                            : t('settings.skillGovernance.coverageIndexTimeUnknown', { defaultValue: 'Unknown' }),
                        defaultValue:
                          'Scanned {{scanned}} / {{listed}} sessions (cached {{cached}}, skipped blind {{skippedBlind}}), index through {{indexTime}}; Codex CLI / silent reads excluded',
                      })}
                </span>
              ) : typeof auditSnapshot.coverage.scannedSessions === 'number' ? (
                <span className='tabular-nums' data-testid='governance-audit-clean-status'>
                  {t('settings.skillGovernance.coverageRowLegacyWithCount', {
                    scanned: auditSnapshot.coverage.scannedSessions,
                    time: formatGovernanceDateTime(auditSnapshot.generatedAt, i18n.language),
                    defaultValue:
                      'Scanned {{scanned}} session(s) · Snapshot: {{time}}; Codex CLI / silent reads excluded',
                  })}
                </span>
              ) : (
                <span data-testid='governance-audit-clean-status'>
                  {t('settings.skillGovernance.coverageRowLegacyUnknown', {
                    time: formatGovernanceDateTime(auditSnapshot.generatedAt, i18n.language),
                    defaultValue: 'Coverage breakdown unavailable in legacy snapshot · Snapshot: {{time}}',
                  })}
                </span>
              )
            ) : (
              <span className='text-t-tertiary' data-testid='governance-audit-empty-status'>
                {t('settings.skillGovernance.noAuditSnapshotYet', {
                  defaultValue: 'No 06:30 daily audit snapshot ingested yet.',
                })}
              </span>
            )}
            {auditSnapshot?.stale ? (
              <Tag size='small' color='orangered'>
                {t('settings.skillGovernance.snapshotStale', { defaultValue: 'Stale (>7d)' })}
              </Tag>
            ) : null}
          </div>

          {/* Row 2: Demotion eligibility */}
          <div data-testid='governance-eligibility-row' className='flex flex-wrap items-center gap-8px'>
            {!auditSnapshot || !auditEligibility ? (
              <span className='text-t-tertiary'>
                {t('settings.skillGovernance.eligibilityWaiting', {
                  defaultValue: 'Auto-demotion suggestions: Waiting for audit snapshot',
                })}
              </span>
            ) : auditEligibility.eligible ? (
              <>
                <span className='rounded-6px border border-[rgba(var(--success-6),0.28)] bg-[rgba(var(--success-6),0.10)] px-8px py-2px font-500 text-[rgb(var(--success-6))]'>
                  {t('settings.skillGovernance.eligibilityEnabled', {
                    defaultValue: 'Auto-demotion suggestions: Enabled',
                  })}
                </span>
                {suggestionCount > 0 ? (
                  <span className='font-500 text-t-primary' data-testid='governance-suggestions-banner'>
                    {t('settings.skillGovernance.suggestionsBannerText', {
                      count: suggestionCount,
                      defaultValue: '06:30 daily audit found {{count}} optimization suggestion(s).',
                    })}
                  </span>
                ) : (
                  <span className='text-t-secondary'>
                    {t('settings.skillGovernance.noSuggestions', {
                      defaultValue: 'No optimization suggestions in the latest audit snapshot.',
                    })}
                  </span>
                )}
              </>
            ) : (
              <span
                data-testid='governance-insufficient-data-banner'
                className='rounded-6px border border-[rgba(var(--warning-6),0.3)] bg-[rgba(var(--warning-6),0.10)] px-8px py-3px font-500 text-warning-6'
              >
                {auditEligibility.fromExplicitEligibility
                  ? eligibilityBlockerTexts.length > 0
                    ? `${t('settings.skillGovernance.eligibilityDisabled', {
                        defaultValue: 'Auto-demotion suggestions: Disabled',
                      })} · ${t('settings.skillGovernance.eligibilityBlockersPrefix', {
                        reasons: eligibilityBlockerTexts.join(' / '),
                        defaultValue: 'Blockers: {{reasons}}',
                      })}`
                    : t('settings.skillGovernance.eligibilityDisabled', {
                        defaultValue: 'Auto-demotion suggestions: Disabled',
                      })
                  : `${t('settings.skillGovernance.eligibilityDisabled', {
                      defaultValue: 'Auto-demotion suggestions: Disabled',
                    })} — ${t('settings.skillGovernance.insufficientDataBanner', {
                      defaultValue: 'Insufficient data — automatic demotion was skipped in this run.',
                    })}`}
              </span>
            )}
          </div>
        </div>

        {/* Persistent audit drawer entry + controls */}
        <div className='flex shrink-0 flex-wrap items-center gap-8px'>
          <Button
            size='mini'
            type={suggestionCount > 0 ? 'primary' : 'outline'}
            data-testid='btn-open-suggestions-drawer'
            onClick={() => setSuggestionsDrawerOpen(true)}
          >
            {suggestionCount > 0
              ? t('settings.skillGovernance.previewSuggestionsAction', {
                  count: suggestionCount,
                  defaultValue: 'Review & preview ({{count}})',
                })
              : attentionFindingsCount > 0
                ? t('settings.skillGovernance.openAuditDrawerAttention', {
                    count: attentionFindingsCount,
                    defaultValue: 'Audit & asset health ({{count}})',
                  })
                : t('settings.skillGovernance.openAuditDrawer', {
                    defaultValue: 'Audit & asset health',
                  })}
          </Button>

          <div className='flex items-center gap-6px text-12px text-t-secondary'>
            <span>{t('settings.skillGovernance.observationDaysLabel', { defaultValue: 'Observation' })}</span>
            <InputNumber
              size='mini'
              min={14}
              max={30}
              value={observationDaysDraft}
              onChange={(val) => {
                if (typeof val === 'number' && Number.isFinite(val)) {
                  setObservationDaysDraft(val);
                }
              }}
              style={{ width: 68 }}
              data-testid='input-observation-days'
            />
            <span>{t('settings.skillGovernance.daysSuffix', { defaultValue: 'd' })}</span>
            {observationDaysDirty ? (
              <Button
                size='mini'
                type='primary'
                loading={savingObservationDays}
                data-testid='btn-save-observation-days'
                onClick={() => void handleSaveObservationDays()}
              >
                {t('common.save', { defaultValue: 'Save' })}
              </Button>
            ) : null}
          </div>

          <Button
            size='mini'
            type='outline'
            loading={governanceBusyAction === 'refreshSuggestions'}
            data-testid='btn-refresh-suggestions'
            onClick={() => void handleRefreshSuggestions()}
          >
            {t('settings.skillGovernance.refreshSuggestions', { defaultValue: 'Refresh suggestions' })}
          </Button>

          {governanceOverview.lastBackup?.canRollback ? (
            <Button
              size='mini'
              status='warning'
              loading={governanceBusyAction === 'rollback'}
              data-testid='btn-rollback-governance'
              title={governanceOverview.lastBackup.summary}
              onClick={handleRequestRollback}
            >
              {t('settings.skillGovernance.rollbackButton', { defaultValue: 'Roll back previous' })}
            </Button>
          ) : null}
        </div>
      </div>
    </div>
  ) : null;

  const handleSelectTierFilter = useCallback(
    (nextFilter: TierFilter) => {
      setTierFilter(nextFilter);
      if (nextFilter === 'unobserved_30d' || nextFilter === 'archived') {
        exitBatchMode();
      }
    },
    [exitBatchMode]
  );

  const tierFilterBar = governanceOverview ? (
    <div className='flex flex-col gap-6px'>
      <div className='flex flex-wrap items-center gap-6px' data-testid='skill-tier-filter-bar'>
        {(
          [
            { key: 'all', label: t('settings.skillGovernance.filterAll', { defaultValue: 'All' }) },
            { key: 'core', label: getSkillTierLabel('core', t) },
            { key: 'role', label: getSkillTierLabel('role', t) },
            { key: 'dormant', label: getSkillTierLabel('dormant', t) },
            {
              key: 'unobserved_30d',
              label: t('settings.skillGovernance.filterUnobserved30d', {
                count: unobserved30dCount,
                defaultValue: 'Unobserved 30d ({{count}})',
              }),
            },
            {
              key: 'archived',
              label: t('settings.skillGovernance.filterArchived', {
                count: governanceOverview.dormantExtras.length,
                defaultValue: 'Archived standby ({{count}})',
              }),
            },
          ] as const
        ).map((pill) => {
          const active = tierFilter === pill.key;
          return (
            <Button
              key={pill.key}
              size='mini'
              shape='round'
              type={active ? 'outline' : 'secondary'}
              aria-pressed={active}
              data-testid={`tier-filter-${pill.key}`}
              onClick={() => handleSelectTierFilter(pill.key)}
              className={`!h-26px !px-10px !text-12px !font-500 ${
                active
                  ? '!border-primary-6 !bg-[rgba(var(--primary-6),0.10)] !text-primary-6'
                  : '!border-border-2 !bg-base !text-t-secondary hover:!border-border-1 hover:!text-t-primary'
              }`}
            >
              {pill.label}
            </Button>
          );
        })}
      </div>
      {tierFilter === 'unobserved_30d' ? (
        <div
          data-testid='unobserved-30d-notice'
          className='rounded-8px border border-border-2 bg-fill-1 px-10px py-6px text-12px text-t-secondary'
        >
          {t('settings.skillGovernance.unobserved30dNotice', {
            defaultValue: 'Unobserved does not mean unused (Codex CLI and direct file reads are not visible).',
          })}
        </div>
      ) : null}
    </div>
  ) : null;

  const dormantExtrasPane = (
    <div data-testid='dormant-extras-section' className='flex flex-col gap-10px'>
      <p className='m-0 text-12px text-t-tertiary'>
        {t('settings.skillGovernance.archivedStandbyHint', {
          defaultValue:
            'Shared skills moved to extra-skills/ and recorded in dormant-unmounted.json. Restore to move back into primary skills/.',
        })}
      </p>
      {filteredDormantExtras.length === 0 ? (
        <div className='rounded-12px border border-dashed border-border-2 bg-fill-1 py-36px text-center text-13px text-t-secondary'>
          {t('settings.skillGovernance.noArchivedStandby', {
            defaultValue: 'No archived cold standby skills.',
          })}
        </div>
      ) : (
        <div className='flex flex-col gap-8px rounded-12px border border-border-2 bg-2 p-8px md:rounded-16px md:p-10px'>
          {filteredDormantExtras.map((item) => {
            const normalized = normalizeTestId(item.skillName);
            return (
              <div
                key={item.skillName}
                data-testid={`dormant-extra-card-${normalized}`}
                className='flex flex-col gap-12px rounded-12px border border-border-2 bg-base p-14px sm:flex-row sm:items-center sm:justify-between'
              >
                <div className='min-w-0 flex-1'>
                  <div className='flex flex-wrap items-center gap-8px'>
                    <span className='text-14px font-600 text-t-primary'>{item.skillName}</span>
                    <span className='text-11px text-t-tertiary'>
                      {t('settings.skillGovernance.archivedAtLabel', {
                        time: formatGovernanceDateTime(item.archivedAt, i18n.language),
                        defaultValue: 'Archived {{time}}',
                      })}
                    </span>
                  </div>
                  {item.description ? (
                    <p className='m-0 mt-4px text-12px text-t-secondary line-clamp-2'>{item.description}</p>
                  ) : null}
                </div>
                <Button
                  size='small'
                  type='outline'
                  data-testid={`btn-restore-skill-${normalized}`}
                  onClick={() => setColdStandbyTarget({ action: 'restore', skillName: item.skillName })}
                >
                  {t('settings.skillGovernance.restoreToPrimary', { defaultValue: 'Restore to primary' })}
                </Button>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );

  // ======== Custom tab ========
  const customPane = (
    <div data-testid='my-skills-section' className='flex flex-col gap-12px'>
      {tierFilterBar}
      {tierFilter === 'archived' ? (
        dormantExtrasPane
      ) : (
        <>
          <div className='flex items-start justify-between gap-12px'>
            <p className='m-0 flex-1 min-w-0 text-12px leading-relaxed text-t-tertiary'>
              {t('settings.skillsHub.customHint', {
                maxFileSize:
                  formatBytes(importLimits?.max_file_bytes) ??
                  t('settings.skillsHub.importHelpConfiguredLimit', { defaultValue: 'configured limit' }),
                maxTotalSize:
                  formatBytes(importLimits?.max_total_bytes) ??
                  t('settings.skillsHub.importHelpConfiguredLimit', { defaultValue: 'configured limit' }),
                defaultValue:
                  'Import a skill folder, parent folder, or zip; up to {{maxFileSize}} per file and {{maxTotalSize}} per skill; importing the same name overwrites the existing skill.',
              })}
            </p>
            {mySkills.length > 0 && tierFilter !== 'unobserved_30d' && (
              <div className='flex shrink-0 items-center gap-8px'>
                {batchMode ? (
                  <>
                    <Button
                      size='mini'
                      type='text'
                      className='!h-24px !px-8px !text-12px'
                      data-testid='btn-batch-cancel'
                      onClick={exitBatchMode}
                    >
                      {t('common.cancel', { defaultValue: 'Cancel' })}
                    </Button>
                    <Button
                      size='mini'
                      status='warning'
                      className='!h-24px !px-8px !text-12px'
                      data-testid='btn-batch-delete'
                      disabled={selectedSkillNames.size === 0}
                      onClick={handleBatchDelete}
                    >
                      {t('settings.skillsHub.batchDeleteAction', {
                        count: selectedSkillNames.size,
                        defaultValue: `Delete (${selectedSkillNames.size})`,
                      })}
                    </Button>
                  </>
                ) : (
                  <Button
                    size='mini'
                    type='text'
                    className='!h-24px !px-8px !text-12px !text-t-secondary hover:!text-t-primary'
                    data-testid='btn-batch-manage'
                    onClick={() => setBatchMode(true)}
                  >
                    {t('settings.skillsHub.batchManage', { defaultValue: 'Batch manage' })}
                  </Button>
                )}
              </div>
            )}
          </div>
          {batchMode && mySkills.length > 0 && tierFilter !== 'unobserved_30d' && (
            <div className='flex items-center justify-between gap-12px text-12px text-t-secondary'>
              <Checkbox
                data-testid='checkbox-select-all-skills'
                checked={allVisibleSelected}
                onChange={toggleSelectAllVisible}
              >
                <span className='text-12px text-t-secondary'>
                  {t('conversation.history.selectAll', { defaultValue: 'Select All' })}
                </span>
              </Checkbox>
              <span>
                {t('settings.skillsHub.batchSelectedCount', {
                  count: selectedSkillNames.size,
                  defaultValue: `${selectedSkillNames.size} selected`,
                })}
              </span>
            </div>
          )}
          {mySkills.length > 0 ? (
            <div className='flex flex-col gap-8px rounded-12px border border-border-2 bg-2 p-8px md:rounded-16px md:p-10px'>
              {filteredSkills.length === 0 && (
                <div className='text-center text-t-secondary text-13px py-32px bg-fill-1 rd-12px border border-border-2 border-dashed'>
                  {t('settings.skillsHub.noSearchResults', { defaultValue: 'No matching skills.' })}
                </div>
              )}
              {filteredSkills.map((skill) => {
                const normalized = normalizeTestId(skill.name);
                const gov = governanceSkillMap.get(skill.name);
                const usedByAssistants = resolveUsedByAssistants(
                  skill.name,
                  assistantCatalog ?? [],
                  gov,
                  governanceOverview?.assistants
                );
                const showArchiveButton = Boolean(
                  gov && !gov.isBuiltin && (gov.canArchiveToExtra || gov.tier === 'dormant')
                );
                return (
                  <div
                    key={skill.name}
                    data-testid={`my-skill-card-${normalized}`}
                    ref={(el) => {
                      skillRefs.current[skill.name] = el;
                    }}
                    onClick={batchMode ? () => toggleSkillSelected(skill.name) : () => openSkillDetail(skill.name)}
                    className={`group flex flex-col sm:flex-row gap-16px p-14px border rd-12px transition-all duration-200 cursor-pointer ${highlightedSkill === skill.name ? 'border-primary-5 bg-primary-1' : selectedSkillNames.has(skill.name) && batchMode ? 'border-transparent bg-[rgba(var(--primary-6),0.06)]' : 'border-transparent bg-base hover:border-border-2'}`}
                  >
                    {batchMode && (
                      <div className='shrink-0 flex items-center sm:self-center'>
                        <Checkbox
                          data-testid={`checkbox-skill-${normalized}`}
                          checked={selectedSkillNames.has(skill.name)}
                          onChange={() => toggleSkillSelected(skill.name)}
                          onClick={(e) => e.stopPropagation()}
                        />
                      </div>
                    )}
                    <div className='shrink-0 flex items-start sm:mt-2px'>
                      <div
                        className={`w-40px h-40px rd-10px flex items-center justify-center font-bold text-16px shadow-sm text-transform-uppercase ${getAvatarColorClass(skill.name)}`}
                      >
                        {skill.name.charAt(0).toUpperCase()}
                      </div>
                    </div>

                    <div className='flex-1 min-w-0 flex flex-col justify-center gap-4px'>
                      <h3 className='text-14px font-semibold text-t-primary/90 truncate m-0'>{skill.name}</h3>
                      {skill.description && (
                        <p
                          className='text-13px text-t-secondary leading-relaxed line-clamp-2 m-0'
                          title={skill.description}
                        >
                          {skill.description}
                        </p>
                      )}
                      {renderSkillGovernanceMeta(skill.name)}
                    </div>

                    {!batchMode && (
                      <div className='shrink-0 sm:self-center flex flex-wrap items-center justify-end gap-8px mt-12px sm:mt-0 ps-4px'>
                        {gov ? (
                          <SkillTierSelect
                            value={gov.tier}
                            disabled={updatingTierSkill === skill.name || isProtectedCoreSkill(skill.name)}
                            testId={`select-skill-tier-${normalized}`}
                            onChange={(nextTier) => void handleQuickTierChange(skill.name, nextTier)}
                          />
                        ) : null}
                        {showArchiveButton ? (
                          <Button
                            size='mini'
                            type='outline'
                            data-testid={`btn-archive-skill-${normalized}`}
                            onClick={(e) => {
                              e.stopPropagation();
                              setColdStandbyTarget({ action: 'archive', skillName: skill.name });
                            }}
                          >
                            {t('settings.skillGovernance.archiveToExtra', { defaultValue: 'Archive to extra' })}
                          </Button>
                        ) : null}
                        <SkillUsedByStack assistants={usedByAssistants} />
                        <button
                          data-testid={`btn-delete-${normalized}`}
                          className='p-8px hover:bg-danger-1 hover:text-danger-6 text-t-tertiary rd-6px outline-none flex items-center justify-center border border-transparent cursor-pointer transition-colors shadow-sm bg-base sm:bg-transparent sm:shadow-none opacity-100 sm:opacity-0 group-hover:opacity-100 transition-opacity'
                          onClick={(e) => {
                            e.stopPropagation();
                            Modal.confirm({
                              title: t('settings.skillsHub.deleteConfirmTitle', { defaultValue: 'Delete Skill' }),
                              content: (
                                <div>
                                  <div>
                                    {t('settings.skillsHub.deleteConfirmContent', {
                                      name: skill.name,
                                      defaultValue: `Are you sure you want to delete "${skill.name}"?`,
                                    })}
                                  </div>
                                  <div className='text-12px text-t-tertiary mt-8px'>
                                    {t('settings.skillsHub.deleteAffectsNewOnlyHint', {
                                      defaultValue:
                                        'Deleting only affects new conversations. Skills already selected in existing conversations keep working.',
                                    })}
                                  </div>
                                </div>
                              ),
                              okButtonProps: { status: 'danger' },
                              okText: t('common.delete', { defaultValue: 'Delete' }),
                              onOk: () => void handleDelete(skill.name),
                              wrapClassName: 'modal-delete-skill',
                            });
                          }}
                          title={t('common.delete', { defaultValue: 'Delete' })}
                        >
                          <Delete size={16} />
                        </button>
                      </div>
                    )}
                  </div>
                );
              })}
            </div>
          ) : (
            <div className='text-center text-t-secondary text-13px py-40px bg-fill-1 rd-12px border border-border-2 border-dashed'>
              {loading
                ? t('common.loading', { defaultValue: 'Please wait...' })
                : t('settings.skillsHub.noSkills', {
                    defaultValue: 'No skills found. Import some to get started.',
                  })}
            </div>
          )}
        </>
      )}
    </div>
  );

  // ======== Official tab (official builtin list + extension + auto-injected sections) ========
  const officialPane = (
    <div className='flex flex-col gap-16px'>
      {tierFilterBar}
      {tierFilter === 'archived' ? (
        dormantExtrasPane
      ) : (
        <div className='flex flex-col gap-24px'>
          <div data-testid='official-skills-section'>
            <p className='m-0 mb-12px text-12px leading-relaxed text-t-tertiary'>
              {t('settings.skillsHub.officialHint', {
                defaultValue: 'Built-in skills maintained by AionUi — read-only and updated with each release.',
              })}
            </p>
            {officialSkills.length > 0 ? (
              <div className='flex flex-col gap-8px rounded-12px border border-border-2 bg-2 p-8px md:rounded-16px md:p-10px'>
                {filteredOfficialSkills.length === 0 && (
                  <div className='text-center text-t-secondary text-13px py-32px bg-fill-1 rd-12px border border-border-2 border-dashed'>
                    {t('settings.skillsHub.noSearchResults', { defaultValue: 'No matching skills.' })}
                  </div>
                )}
                {filteredOfficialSkills.map((skill) =>
                  renderReadonlySkillCard(skill, 'official', `official-skill-card-${normalizeTestId(skill.name)}`)
                )}
              </div>
            ) : (
              <div className='text-center text-t-secondary text-13px py-40px bg-fill-1 rd-12px border border-border-2 border-dashed'>
                {loading
                  ? t('common.loading', { defaultValue: 'Please wait...' })
                  : t('settings.skillsHub.officialSkillsEmpty', { defaultValue: 'No official skills available.' })}
              </div>
            )}
          </div>

          {extensionSkills.length > 0 &&
            readonlySection(
              'extension-skills-section',
              <Puzzle theme='filled' size={18} fill='var(--color-primary-6)' />,
              t('settings.extensionSkills', { defaultValue: 'Extension Skills' }),
              extensionSkills.length,
              'bg-[rgba(var(--primary-6),0.08)] text-primary-6',
              filteredExtensionSkills,
              'extension'
            )}

          {builtinAutoSkills.length > 0 &&
            readonlySection(
              'auto-skills-section',
              <Lightning theme='filled' size={18} fill='var(--color-success-6)' />,
              t('settings.autoInjectedSkills'),
              builtinAutoSkills.length,
              'bg-[rgba(var(--success-6),0.08)] text-[rgb(var(--success-6))]',
              filteredAutoSkills,
              'auto',
              t('settings.autoInjectedSkillsHint', {
                defaultValue:
                  'Loaded automatically into every conversation — no need to enable them; the agent decides when to use them.',
              })
            )}
        </div>
      )}
    </div>
  );

  // ======== Role Matrix tab ========
  const matrixPane = governanceOverview ? (
    <SkillRoleMatrixTab
      overview={governanceOverview}
      onPreviewAction={previewGovernanceAction}
      onApplyAction={applyGovernanceAction}
    />
  ) : governanceLoading ? (
    <div className='flex items-center justify-center py-48px'>
      <Spin />
    </div>
  ) : (
    <div className='rounded-12px border border-dashed border-border-2 bg-fill-1 py-40px text-center text-13px text-t-secondary'>
      {t('settings.skillGovernance.overviewUnavailable', {
        defaultValue: 'Skill governance data is currently unavailable.',
      })}
    </div>
  );

  const headerTabs = [
    {
      key: 'custom',
      label: t('settings.skillsHub.tabCustom', { defaultValue: 'Custom' }),
      count: mySkills.length,
    },
    {
      key: 'official',
      label: t('settings.skillsHub.tabOfficial', { defaultValue: 'Official' }),
      count: officialSkills.length + extensionSkills.length + builtinAutoSkills.length,
    },
    ...(hasGovernanceBridge
      ? [
          {
            key: 'matrix',
            label: t('settings.skillGovernance.tabMatrix', { defaultValue: 'Role Matrix' }),
            count: governanceOverview?.assistants.length,
          },
        ]
      : []),
  ];

  const mainContent = isImportHistoryView ? (
    importHistoryContent
  ) : (
    <div className='flex flex-col gap-16px'>
      <SettingsPageHeader
        data-testid='skills-header'
        title={t('settings.skills', { defaultValue: 'Skills' })}
        description={t('settings.skillsHub.description', {
          defaultValue: 'Centrally manage AI skill packs — install once, use across all assistants.',
        })}
        actions={
          <>
            {/* Mobile: the actions row is too crowded — drop the search box entirely. */}
            {!isMobile && activeTab !== 'matrix' && searchBox('input-search-my-skills')}
            <Button
              type='text'
              size='small'
              data-testid='btn-open-import-history'
              className='!text-t-secondary hover:!text-t-primary !px-8px'
              onClick={showImportHistory}
            >
              {t('settings.skillsHub.importHistoryTitle', { defaultValue: 'Import history' })}
            </Button>
            <TalkToButlerButton
              label={t('settings.skillsHub.addSkill', { defaultValue: 'Add Skill' })}
              chatLabel={t('settings.talkToButler.addViaChat', { defaultValue: 'Add via chat' })}
              onManual={handleManualImport}
              manualLabel={t('settings.skillsHub.manualImport', { defaultValue: 'Import Skills' })}
              prompt={t('settings.talkToButler.prompt.addSkill', {
                defaultValue: 'Help me import a skill and attach it to an assistant.',
              })}
              data-testid='btn-add-skill'
            />
          </>
        }
        tabs={headerTabs}
        activeTab={activeTab}
        onTabChange={(key) => {
          setActiveTab(key as SkillsTab);
          exitBatchMode();
        }}
      />

      {governanceStatusBar}

      {activeTab === 'custom' ? customPane : activeTab === 'official' ? officialPane : matrixPane}

      <SkillSuggestionsDrawer
        visible={suggestionsDrawerOpen}
        auditSnapshot={auditSnapshot}
        hiddenSkills={governanceOverview?.hiddenSkills}
        catalogSync={governanceOverview?.catalogSync}
        onClose={() => setSuggestionsDrawerOpen(false)}
        onPreviewAction={previewGovernanceAction}
        onApplyAction={applyGovernanceAction}
      />

      <SkillColdStandbyModal
        visible={coldStandbyTarget !== null}
        action={coldStandbyTarget?.action ?? 'archive'}
        skillName={coldStandbyTarget?.skillName ?? null}
        onColdStandby={handleColdStandby}
        onClose={() => setColdStandbyTarget(null)}
      />

      <Modal
        visible={rollbackConflictState !== null}
        title={t('settings.skillGovernance.rollbackConflictTitle', {
          defaultValue: 'Rollback conflict detected',
        })}
        onCancel={() => {
          if (!rollingBackForce) setRollbackConflictState(null);
        }}
        footer={
          <div className='flex items-center justify-end gap-8px'>
            <Button disabled={rollingBackForce} onClick={() => setRollbackConflictState(null)}>
              {t('common.cancel', { defaultValue: 'Cancel' })}
            </Button>
            <Button
              type='primary'
              status='warning'
              loading={rollingBackForce}
              data-testid='btn-force-rollback'
              onClick={() => void handleForceRollbackConfirm()}
            >
              {t('settings.skillGovernance.rollbackForceConfirm', { defaultValue: 'Force overwrite & roll back' })}
            </Button>
          </div>
        }
      >
        <div className='flex flex-col gap-8px text-12px text-t-secondary' data-testid='rollback-conflict-modal'>
          <p className='m-0'>
            {t('settings.skillGovernance.rollbackConflictDescription', {
              defaultValue:
                'One or more assistants were modified after the last governance apply. Confirm force rollback to overwrite them anyway.',
            })}
          </p>
          {rollbackConflictState && rollbackConflictState.conflicts.length > 0 ? (
            <ul className='m-0 list-disc ps-16px text-t-primary'>
              {rollbackConflictState.conflicts.map((item, idx) => {
                if (typeof item === 'string') {
                  const matched = governanceOverview?.assistants.find((a) => a.assistantId === item);
                  return <li key={`${idx}-${item}`}>{matched ? matched.name : item}</li>;
                }
                return (
                  <li key={`${idx}-${item.assistantId}`}>
                    {`${item.name || item.assistantId}${item.reason ? ` (${item.reason})` : ''}`}
                  </li>
                );
              })}
            </ul>
          ) : null}
        </div>
      </Modal>
    </div>
  );

  return withWrapper ? <SettingsPageWrapper>{mainContent}</SettingsPageWrapper> : mainContent;
};

export default SkillsHubSettings;
