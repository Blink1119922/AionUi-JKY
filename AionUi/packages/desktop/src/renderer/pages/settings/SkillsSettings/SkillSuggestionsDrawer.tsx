/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type {
  SkillAuditAssetItem,
  SkillAuditSnapshot,
  SkillCatalogSyncStatus,
  SkillGovernanceAction,
  SkillGovernanceApplyResponse,
  SkillGovernancePreviewResponse,
  SkillHiddenItem,
} from '@/common/types/skillGovernance';
import { isHandledGovernanceConflictWarning } from '@/renderer/hooks/skills/useSkillGovernance';
import { Button, Checkbox, Drawer, Message, Tag } from '@arco-design/web-react';
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import {
  getAssetOriginLabel,
  getAuditBlockerLabel,
  getFindingGuidance,
  getFindingTitle,
  getHiddenReasonLabel,
  getSuggestionActionLabel,
  getSuggestionReasonLabel,
} from './SkillGovernanceBadges';
import { SkillGovernancePreviewContent } from './SkillGovernancePreviewModal';
import {
  formatGovernanceDate,
  formatGovernanceDateTime,
  formatSkippedSuggestionItem,
  isActionableDemotionSuggestion,
  normalizeFindingSeverity,
  resolveAuditEligibility,
  sortAuditFindings,
} from './skillGovernanceHelpers';

type ApplySuggestionsAction = Extract<SkillGovernanceAction, { type: 'apply_suggestions' }>;
type DrawerTab = 'findings' | 'suggestions';

const normalizeTestId = (name: string): string => name.replace(/[:/\s<>"'|?*]/g, '-');

interface LockedSuggestionPreviewSnapshot {
  requestSeq: number;
  action: ApplySuggestionsAction;
  result: SkillGovernancePreviewResponse;
}

export interface SkillSuggestionsDrawerProps {
  visible: boolean;
  auditSnapshot: SkillAuditSnapshot | null;
  hiddenSkills?: SkillHiddenItem[];
  catalogSync?: SkillCatalogSyncStatus | null;
  onClose: () => void;
  onPreviewAction: (
    action: SkillGovernanceAction,
    expectedRevision?: number
  ) => Promise<SkillGovernancePreviewResponse>;
  onApplyAction: (action: SkillGovernanceAction, expectedRevision?: number) => Promise<SkillGovernanceApplyResponse>;
}

const SkillSuggestionsDrawer: React.FC<SkillSuggestionsDrawerProps> = ({
  visible,
  auditSnapshot,
  hiddenSkills,
  catalogSync,
  onClose,
  onPreviewAction,
  onApplyAction,
}) => {
  const { t, i18n } = useTranslation();
  // Strictly allow only valid demote_to_dormant suggestions into checkbox selection and apply flow.
  const suggestions = useMemo(
    () => (auditSnapshot?.suggestions ?? []).filter(isActionableDemotionSuggestion),
    [auditSnapshot?.suggestions]
  );
  const sortedFindings = useMemo(
    () => sortAuditFindings(auditSnapshot?.assets?.findings),
    [auditSnapshot?.assets?.findings]
  );
  const assetByName = useMemo(() => {
    const map = new Map<string, SkillAuditAssetItem>();
    for (const item of auditSnapshot?.assets?.items ?? []) {
      map.set(item.name, item);
    }
    return map;
  }, [auditSnapshot?.assets?.items]);
  const eligibility = useMemo(() => resolveAuditEligibility(auditSnapshot), [auditSnapshot]);

  const suggestionsKey = useMemo(
    () => `${auditSnapshot?.runId ?? ''}:${suggestions.map((s) => s.id).join(',')}`,
    [auditSnapshot?.runId, suggestions]
  );
  const previewRequestSeqRef = useRef(0);
  const [drawerTab, setDrawerTab] = useState<DrawerTab>(() => (suggestions.length > 0 ? 'suggestions' : 'findings'));
  const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());
  const [step, setStep] = useState<'select' | 'preview'>('select');
  const [previewSnapshot, setPreviewSnapshot] = useState<LockedSuggestionPreviewSnapshot | null>(null);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [applySkippedNotice, setApplySkippedNotice] = useState<string[] | null>(null);
  const [applying, setApplying] = useState(false);

  useEffect(() => {
    previewRequestSeqRef.current += 1;
    setPreviewSnapshot(null);
    setPreviewLoading(false);
    setPreviewError(null);
    setApplySkippedNotice(null);
    if (visible) {
      setStep('select');
      setSelectedIds(new Set(suggestions.map((s) => s.id)));
      setDrawerTab(suggestions.length > 0 ? 'suggestions' : 'findings');
    }
  }, [visible, suggestionsKey, suggestions]);

  const handleClose = useCallback(() => {
    if (applying) return;
    previewRequestSeqRef.current += 1;
    setPreviewSnapshot(null);
    setPreviewLoading(false);
    setPreviewError(null);
    setApplySkippedNotice(null);
    onClose();
  }, [applying, onClose]);

  const handleTabChange = useCallback(
    (nextTab: DrawerTab) => {
      if (applying || nextTab === drawerTab) return;
      previewRequestSeqRef.current += 1;
      setStep('select');
      setPreviewSnapshot(null);
      setPreviewLoading(false);
      setPreviewError(null);
      setDrawerTab(nextTab);
    },
    [applying, drawerTab]
  );

  const handleBackToSelection = useCallback(() => {
    if (applying) return;
    previewRequestSeqRef.current += 1;
    setStep('select');
    setPreviewSnapshot(null);
    setPreviewLoading(false);
    setPreviewError(null);
    setApplySkippedNotice(null);
  }, [applying]);

  const toggleSuggestion = useCallback((id: string) => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) {
        next.delete(id);
      } else {
        next.add(id);
      }
      return next;
    });
  }, []);

  const allSelected = suggestions.length > 0 && suggestions.every((s) => selectedIds.has(s.id));
  const toggleSelectAll = useCallback(() => {
    if (allSelected) {
      setSelectedIds(new Set());
    } else {
      setSelectedIds(new Set(suggestions.map((s) => s.id)));
    }
  }, [allSelected, suggestions]);

  const totalEstimatedSavedChars = useMemo(
    () =>
      suggestions
        .filter((s) => selectedIds.has(s.id))
        .reduce((acc, item) => acc + Math.max(0, item.estimatedSavedChars || 0), 0),
    [selectedIds, suggestions]
  );

  const handlePreview = useCallback(async () => {
    const ids = Array.from(selectedIds);
    if (ids.length === 0) return;
    const requestSeq = ++previewRequestSeqRef.current;
    const action: ApplySuggestionsAction = { type: 'apply_suggestions', suggestionIds: [...ids] };
    setStep('preview');
    setPreviewSnapshot(null);
    setPreviewLoading(true);
    setPreviewError(null);
    setApplySkippedNotice(null);
    try {
      const result = await onPreviewAction(action);
      if (previewRequestSeqRef.current !== requestSeq) {
        return;
      }
      setPreviewSnapshot({ requestSeq, action, result });
      setPreviewLoading(false);
    } catch (err) {
      if (previewRequestSeqRef.current !== requestSeq) {
        return;
      }
      console.error('Failed to preview suggestions:', err);
      setPreviewError(
        err instanceof Error
          ? err.message
          : t('settings.skillGovernance.previewFailed', { defaultValue: 'Failed to build change preview' })
      );
      setPreviewLoading(false);
    }
  }, [onPreviewAction, selectedIds, t]);

  const handleApply = useCallback(async () => {
    const snapshot = previewSnapshot;
    if (!snapshot || previewLoading || previewError || snapshot.requestSeq !== previewRequestSeqRef.current) {
      return;
    }
    setApplying(true);
    setApplySkippedNotice(null);
    try {
      const receipt = await onApplyAction(snapshot.action, snapshot.result.revision);
      const requestedCount = snapshot.action.suggestionIds.length;
      const skippedItems = receipt?.skippedSuggestions ?? [];
      const formattedSkipped = skippedItems.map(formatSkippedSuggestionItem).filter(Boolean);
      const didCommit =
        Boolean(receipt?.backupId) ||
        (typeof receipt?.revision === 'number' && receipt.revision > snapshot.result.revision);
      const appliedCount = didCommit ? Math.max(0, requestedCount - skippedItems.length) : 0;

      if (!didCommit || appliedCount === 0) {
        previewRequestSeqRef.current += 1;
        setPreviewSnapshot(null);
        setApplySkippedNotice(formattedSkipped.length > 0 ? formattedSkipped : snapshot.action.suggestionIds);
        if (formattedSkipped.length > 0) {
          Message.warning(
            t('settings.skillGovernance.applySuggestionsAllSkippedWithReasons', {
              count: skippedItems.length || requestedCount,
              skipped: formattedSkipped.join(', '),
              defaultValue:
                'No suggestions were applied — all {{count}} selected suggestion(s) were skipped: {{skipped}}',
            })
          );
        } else {
          Message.warning(
            t('settings.skillGovernance.applySuggestionsAllSkipped', {
              count: requestedCount,
              defaultValue: 'No suggestions were applied — all {{count}} selected suggestion(s) were skipped.',
            })
          );
        }
        return;
      }

      if (skippedItems.length > 0) {
        Message.warning(
          t('settings.skillGovernance.applySuggestionsPartial', {
            applied: appliedCount,
            skipped: skippedItems.length,
            skippedDetails: formattedSkipped.join(', '),
            defaultValue: 'Applied {{applied}} suggestion(s), skipped {{skipped}}: {{skippedDetails}}',
          })
        );
      } else {
        Message.success(
          t('settings.skillGovernance.applySuggestionsSuccess', {
            count: appliedCount,
            defaultValue: 'Applied {{count}} suggestion(s)',
          })
        );
      }
      previewRequestSeqRef.current += 1;
      setPreviewSnapshot(null);
      onClose();
    } catch (err) {
      console.error('Failed to apply suggestions:', err);
      if (!isHandledGovernanceConflictWarning(err)) {
        Message.error(
          t('settings.skillGovernance.actionFailed', { defaultValue: 'Failed to update skill governance' })
        );
      }
    } finally {
      setApplying(false);
    }
  }, [onApplyAction, onClose, previewError, previewLoading, previewSnapshot, t]);

  const canConfirmApply =
    Boolean(previewSnapshot) &&
    !previewLoading &&
    !previewError &&
    previewSnapshot?.requestSeq === previewRequestSeqRef.current;

  const observed = auditSnapshot?.coverage?.observed ?? null;
  const ledgerReadyDate = eligibility?.ledgerReadyAtMs
    ? formatGovernanceDate(eligibility.ledgerReadyAtMs, i18n.language)
    : undefined;
  const blockerLabels = useMemo(
    () => (eligibility?.blockers ?? []).map((code) => getAuditBlockerLabel(code, t, ledgerReadyDate)),
    [eligibility?.blockers, ledgerReadyDate, t]
  );

  const assets = auditSnapshot?.assets ?? null;
  const ratchetEntries = useMemo(() => {
    const ratchet = assets?.ratchet;
    if (!ratchet) return [];
    const candidates: Array<{
      key: string;
      label: string;
      used?: number;
      limit?: number;
      headroom?: number;
    }> = [
      {
        key: 'primary',
        label: t('settings.skillGovernance.ratchetPrimary', { defaultValue: 'Shared primary' }),
        used: ratchet.primaryBytes,
        limit: ratchet.primaryLimitBytes,
        headroom: ratchet.primaryHeadroomBytes,
      },
      {
        key: 'extra',
        label: t('settings.skillGovernance.ratchetExtra', { defaultValue: 'Shared extra' }),
        used: ratchet.extraBytes,
        limit: ratchet.extraLimitBytes,
        headroom: ratchet.extraHeadroomBytes,
      },
      {
        key: 'implicit',
        label: t('settings.skillGovernance.ratchetImplicit', { defaultValue: 'Implicit injection' }),
        used: ratchet.implicitBytes,
        limit: ratchet.implicitLimitBytes,
        headroom: ratchet.implicitHeadroomBytes,
      },
    ];
    return candidates.filter(
      (entry): entry is { key: string; label: string; used: number; limit: number; headroom: number } =>
        typeof entry.used === 'number' &&
        Number.isFinite(entry.used) &&
        typeof entry.limit === 'number' &&
        Number.isFinite(entry.limit) &&
        entry.limit > 0 &&
        typeof entry.headroom === 'number' &&
        Number.isFinite(entry.headroom)
    );
  }, [assets?.ratchet, t]);

  const inventoryMetrics = useMemo(() => {
    const summary = assets?.summary;
    const metrics: Array<{ key: string; label: string; value: number }> = [];
    if (summary) {
      if (typeof summary.sharedPrimaryCount === 'number') {
        metrics.push({
          key: 'sharedPrimary',
          label: t('settings.skillGovernance.assetsSharedPrimary', { defaultValue: 'Shared primary' }),
          value: summary.sharedPrimaryCount,
        });
      }
      if (typeof summary.sharedExtraCount === 'number') {
        metrics.push({
          key: 'sharedExtra',
          label: t('settings.skillGovernance.assetsSharedExtra', { defaultValue: 'Shared extra' }),
          value: summary.sharedExtraCount,
        });
      }
      if (typeof summary.coreExportCount === 'number') {
        metrics.push({
          key: 'coreExport',
          label: t('settings.skillGovernance.assetsCoreExport', { defaultValue: 'Core catalog' }),
          value: summary.coreExportCount,
        });
      }
      if (typeof summary.coreBuiltinCount === 'number') {
        metrics.push({
          key: 'coreBuiltin',
          label: t('settings.skillGovernance.assetsCoreBuiltin', { defaultValue: 'AionUi built-in' }),
          value: summary.coreBuiltinCount,
        });
      }
      if (typeof summary.unionCount === 'number') {
        metrics.push({
          key: 'union',
          label: t('settings.skillGovernance.assetsUnion', { defaultValue: 'Cross-source union' }),
          value: summary.unionCount,
        });
      }
    }
    const resolvedHiddenCount =
      typeof catalogSync?.hiddenCount === 'number'
        ? catalogSync.hiddenCount
        : Array.isArray(hiddenSkills)
          ? hiddenSkills.length
          : null;
    if (resolvedHiddenCount !== null) {
      metrics.push({
        key: 'hidden',
        label: t('settings.skillGovernance.assetsHidden', { defaultValue: 'Hidden (deleted/disabled)' }),
        value: resolvedHiddenCount,
      });
    }
    return metrics;
  }, [assets?.summary, catalogSync?.hiddenCount, hiddenSkills, t]);

  const drawerFooter =
    drawerTab === 'findings' ? (
      <div className='flex items-center justify-end gap-8px'>
        <Button onClick={handleClose}>{t('common.close', { defaultValue: 'Close' })}</Button>
      </div>
    ) : step === 'select' ? (
      <div className='flex items-center justify-between gap-12px'>
        <span className='text-12px text-t-secondary' data-testid='suggestions-selected-savings'>
          {t('settings.skillGovernance.suggestionsSelectedSummary', {
            count: selectedIds.size,
            chars: totalEstimatedSavedChars,
            defaultValue: '{{count}} selected · est. -{{chars}} chars',
          })}
        </span>
        <div className='flex items-center gap-8px'>
          <Button onClick={handleClose}>{t('common.cancel', { defaultValue: 'Cancel' })}</Button>
          <Button
            type='primary'
            disabled={selectedIds.size === 0}
            onClick={() => void handlePreview()}
            data-testid='btn-preview-apply-suggestions'
          >
            {t('settings.skillGovernance.previewApplySuggestions', { defaultValue: 'Preview apply' })}
          </Button>
        </div>
      </div>
    ) : (
      <div className='flex items-center justify-end gap-8px'>
        <Button disabled={applying} onClick={handleBackToSelection} data-testid='btn-back-suggestions-select'>
          {t('settings.skillGovernance.backToSelection', { defaultValue: 'Back' })}
        </Button>
        <Button
          type='primary'
          loading={applying}
          disabled={!canConfirmApply}
          onClick={() => void handleApply()}
          data-testid='btn-confirm-apply-suggestions'
        >
          {t('settings.skillGovernance.confirmApply', { defaultValue: 'Confirm & apply' })}
        </Button>
      </div>
    );

  return (
    <Drawer
      visible={visible}
      width={640}
      title={t('settings.skillGovernance.auditDrawerTitle', { defaultValue: 'Audit & asset health' })}
      onCancel={handleClose}
      footer={drawerFooter}
    >
      <div className='flex flex-col gap-12px' data-testid='skill-suggestions-drawer'>
        {/* Snapshot metadata + Coverage summary */}
        {auditSnapshot ? (
          <div className='flex flex-col gap-6px rounded-8px border border-border-2 bg-fill-1 px-12px py-8px text-12px text-t-secondary'>
            <div className='flex flex-wrap items-center gap-8px'>
              <span>
                {t('settings.skillGovernance.snapshotGeneratedAt', {
                  time: formatGovernanceDateTime(auditSnapshot.generatedAt, i18n.language),
                  defaultValue: 'Snapshot: {{time}}',
                })}
              </span>
              {auditSnapshot.stale ? (
                <Tag size='small' color='orangered'>
                  {t('settings.skillGovernance.snapshotStale', { defaultValue: 'Stale (>7d)' })}
                </Tag>
              ) : null}
              {catalogSync ? (
                <span className='text-11px text-t-tertiary' data-testid='drawer-catalog-sync-summary'>
                  {t('settings.skillGovernance.catalogSyncSummary', {
                    stale: catalogSync.staleCount,
                    hidden: catalogSync.hiddenCount,
                    defaultValue: 'Catalog sync: {{stale}} stale · {{hidden}} hidden',
                  })}
                </span>
              ) : null}
            </div>
            {observed ? (
              <div className='text-11px text-t-secondary tabular-nums' data-testid='drawer-coverage-summary'>
                {observed.failed > 0
                  ? t('settings.skillGovernance.coverageRowObservedWithFailed', {
                      scanned: auditSnapshot.coverage.scannedSessions ?? observed.scanned,
                      listed: observed.listed,
                      cached: observed.cached,
                      skippedBlind: observed.skippedBlind,
                      failed: observed.failed,
                      indexTime:
                        typeof observed.indexVerifiedAtMs === 'number' && observed.indexVerifiedAtMs > 0
                          ? formatGovernanceDateTime(observed.indexVerifiedAtMs, i18n.language)
                          : t('settings.skillGovernance.coverageIndexTimeUnknown', { defaultValue: 'Unknown' }),
                      defaultValue:
                        'Scanned {{scanned}} / {{listed}} sessions (cached {{cached}}, skipped blind {{skippedBlind}}, failed {{failed}}), index through {{indexTime}}; Codex CLI / silent reads excluded',
                    })
                  : t('settings.skillGovernance.coverageRowObserved', {
                      scanned: auditSnapshot.coverage.scannedSessions ?? observed.scanned,
                      listed: observed.listed,
                      cached: observed.cached,
                      skippedBlind: observed.skippedBlind,
                      indexTime:
                        typeof observed.indexVerifiedAtMs === 'number' && observed.indexVerifiedAtMs > 0
                          ? formatGovernanceDateTime(observed.indexVerifiedAtMs, i18n.language)
                          : t('settings.skillGovernance.coverageIndexTimeUnknown', { defaultValue: 'Unknown' }),
                      defaultValue:
                        'Scanned {{scanned}} / {{listed}} sessions (cached {{cached}}, skipped blind {{skippedBlind}}), index through {{indexTime}}; Codex CLI / silent reads excluded',
                    })}
              </div>
            ) : null}
          </div>
        ) : (
          <div className='rounded-8px border border-border-2 bg-fill-1 px-12px py-10px text-12px text-t-tertiary'>
            {t('settings.skillGovernance.noAuditSnapshotYet', {
              defaultValue: 'No 06:30 daily audit snapshot ingested yet.',
            })}
          </div>
        )}

        {/* Demotion eligibility status banner */}
        {auditSnapshot && eligibility && !eligibility.eligible ? (
          <div
            data-testid='suggestions-insufficient-coverage-banner'
            className='rounded-8px border border-[rgba(var(--warning-6),0.3)] bg-[rgba(var(--warning-6),0.08)] px-12px py-10px text-12px text-warning-6'
          >
            <div className='font-600'>
              {eligibility.fromExplicitEligibility
                ? t('settings.skillGovernance.eligibilityDisabled', {
                    defaultValue: 'Auto-demotion suggestions: Disabled',
                  })
                : t('settings.skillGovernance.insufficientDataBanner', {
                    defaultValue: 'Insufficient data — automatic demotion was skipped in this run.',
                  })}
            </div>
            {blockerLabels.length > 0 ? (
              <div className='mt-4px text-11px opacity-90'>{blockerLabels.join(' · ')}</div>
            ) : null}
          </div>
        ) : null}

        {/* Two distinct tabs: strictly read-only Findings vs actionable Demotion Suggestions */}
        <div className='flex flex-wrap items-center gap-8px' data-testid='audit-drawer-tabs'>
          <Button
            size='mini'
            shape='round'
            type={drawerTab === 'findings' ? 'outline' : 'secondary'}
            aria-pressed={drawerTab === 'findings'}
            data-testid='drawer-tab-findings'
            onClick={() => handleTabChange('findings')}
            className={`!h-28px !px-12px !text-12px !font-500 ${
              drawerTab === 'findings'
                ? '!border-primary-6 !bg-[rgba(var(--primary-6),0.10)] !text-primary-6'
                : '!border-border-2 !bg-base !text-t-secondary'
            }`}
          >
            {t('settings.skillGovernance.drawerTabFindings', {
              count: sortedFindings.length,
              defaultValue: 'Asset health & findings ({{count}})',
            })}
          </Button>
          <Button
            size='mini'
            shape='round'
            type={drawerTab === 'suggestions' ? 'outline' : 'secondary'}
            aria-pressed={drawerTab === 'suggestions'}
            data-testid='drawer-tab-suggestions'
            onClick={() => handleTabChange('suggestions')}
            className={`!h-28px !px-12px !text-12px !font-500 ${
              drawerTab === 'suggestions'
                ? '!border-primary-6 !bg-[rgba(var(--primary-6),0.10)] !text-primary-6'
                : '!border-border-2 !bg-base !text-t-secondary'
            }`}
          >
            {t('settings.skillGovernance.drawerTabSuggestions', {
              count: suggestions.length,
              defaultValue: 'Demotion suggestions ({{count}})',
            })}
          </Button>
        </div>

        {drawerTab === 'findings' ? (
          <div className='flex flex-col gap-12px' data-testid='drawer-findings-panel'>
            <div className='rounded-8px border border-border-2 bg-fill-1 px-10px py-7px text-11px text-t-secondary'>
              {t('settings.skillGovernance.findingsReadonlyNotice', {
                defaultValue: 'Findings below are read-only diagnostics and never trigger bulk changes.',
              })}
            </div>

            {!auditSnapshot || !assets ? (
              <div
                data-testid='audit-assets-legacy-fallback'
                className='rounded-8px border border-dashed border-border-2 bg-fill-1 px-12px py-20px text-center text-12px text-t-tertiary'
              >
                {auditSnapshot
                  ? t('settings.skillGovernance.assetsUnavailableLegacy', {
                      defaultValue:
                        'Cross-source asset inventory is not included in this snapshot. Click Refresh after the next daily audit.',
                    })
                  : t('settings.skillGovernance.noAuditSnapshotYet', {
                      defaultValue: 'No 06:30 daily audit snapshot ingested yet.',
                    })}
              </div>
            ) : (
              <>
                {/* Cross-source inventory counts + hub sync */}
                {inventoryMetrics.length > 0 ? (
                  <div
                    data-testid='audit-assets-summary'
                    className='flex flex-col gap-8px rounded-10px border border-border-2 bg-base p-12px'
                  >
                    <div className='flex flex-wrap items-center justify-between gap-8px'>
                      <span className='text-12px font-600 text-t-primary'>
                        {t('settings.skillGovernance.assetsSummaryTitle', {
                          defaultValue: 'Cross-source skill inventory',
                        })}
                      </span>
                      {assets.hubSync ? (
                        <div className='flex flex-wrap items-center gap-6px'>
                          {assets.hubSync.available === false ? (
                            <Tag
                              size='small'
                              color='gray'
                              data-testid='audit-hub-sync-status'
                              data-hub-sync-state='unavailable'
                            >
                              {t('settings.skillGovernance.assetsHubSyncUnavailable', {
                                defaultValue: 'Hub sync status unavailable',
                              })}
                            </Tag>
                          ) : (assets.hubSync.conflictCount ?? 0) > 0 ? (
                            <Tag
                              size='small'
                              color='orangered'
                              data-testid='audit-hub-sync-status'
                              data-hub-sync-state='conflicts'
                            >
                              {t('settings.skillGovernance.assetsHubSyncConflicts', {
                                count: assets.hubSync.conflictCount,
                                defaultValue: 'Hub sync conflicts: {{count}}',
                              })}
                            </Tag>
                          ) : assets.hubSync.ok === false ? (
                            <Tag
                              size='small'
                              color='orangered'
                              data-testid='audit-hub-sync-status'
                              data-hub-sync-state='failed'
                            >
                              {t('settings.skillGovernance.assetsHubSyncFailed', {
                                defaultValue: 'Hub sync failed',
                              })}
                            </Tag>
                          ) : assets.hubSync.ok === true ? (
                            <Tag
                              size='small'
                              color='green'
                              data-testid='audit-hub-sync-status'
                              data-hub-sync-state='healthy'
                            >
                              {t('settings.skillGovernance.assetsHubSyncOk', { defaultValue: 'Hub sync healthy' })}
                            </Tag>
                          ) : (
                            <Tag
                              size='small'
                              color='gray'
                              data-testid='audit-hub-sync-status'
                              data-hub-sync-state='unavailable'
                            >
                              {t('settings.skillGovernance.assetsHubSyncUnavailable', {
                                defaultValue: 'Hub sync status unavailable',
                              })}
                            </Tag>
                          )}
                          {assets.hubSync.available !== false ? (
                            typeof assets.hubSync.coldStandbySkippedCount === 'number' &&
                            Number.isFinite(assets.hubSync.coldStandbySkippedCount) ? (
                              assets.hubSync.coldStandbySkippedCount > 0 ? (
                                <Tag size='small' color='gray' data-testid='audit-hub-sync-skipped'>
                                  {t('settings.skillGovernance.assetsHubSyncSkipped', {
                                    count: assets.hubSync.coldStandbySkippedCount,
                                    defaultValue: 'Cold standby skipped: {{count}}',
                                  })}
                                </Tag>
                              ) : null
                            ) : (
                              <Tag size='small' color='gray' data-testid='audit-hub-sync-skipped'>
                                {t('settings.skillGovernance.assetsHubSyncSkippedUnknown', {
                                  defaultValue: 'Cold standby skipped: Unknown',
                                })}
                              </Tag>
                            )
                          ) : null}
                        </div>
                      ) : null}
                    </div>
                    <div className='grid grid-cols-2 gap-8px sm:grid-cols-3'>
                      {inventoryMetrics.map((metric) => (
                        <div
                          key={metric.key}
                          data-testid={`audit-inventory-${metric.key}`}
                          className='rounded-8px border border-border-2 bg-fill-1 px-10px py-6px'
                        >
                          <div className='text-10px text-t-tertiary'>{metric.label}</div>
                          <div className='mt-2px text-15px font-600 text-t-primary tabular-nums'>{metric.value}</div>
                        </div>
                      ))}
                    </div>
                    {assets.summary?.compareScope === 'skill_md_lf_only' ? (
                      <div className='text-11px text-t-tertiary'>
                        {t('settings.skillGovernance.assetsCompareScopeSkillMd', {
                          defaultValue: 'Content comparison checks SKILL.md (LF-normalized) only.',
                        })}
                      </div>
                    ) : null}
                  </div>
                ) : null}

                {/* Description byte ratchet headroom bars */}
                {ratchetEntries.length > 0 ? (
                  <div
                    data-testid='audit-ratchet-bars'
                    className='flex flex-col gap-8px rounded-10px border border-border-2 bg-base p-12px'
                  >
                    <div className='text-12px font-600 text-t-primary'>
                      {t('settings.skillGovernance.ratchetTitle', {
                        defaultValue: 'Description byte ratchet headroom',
                      })}
                    </div>
                    <div className='flex flex-col gap-8px'>
                      {ratchetEntries.map((entry) => {
                        const pct = Math.min(100, Math.max(0, Math.round((entry.used / entry.limit) * 100)));
                        const isLow = entry.headroom <= 256 || pct >= 95;
                        return (
                          <div
                            key={entry.key}
                            data-testid={`ratchet-bar-${entry.key}`}
                            className='flex flex-col gap-4px'
                          >
                            <div className='flex flex-wrap items-center justify-between gap-6px text-11px'>
                              <span className='font-500 text-t-primary'>{entry.label}</span>
                              <span
                                className={`tabular-nums ${isLow ? 'font-600 text-warning-6' : 'text-t-secondary'}`}
                              >
                                {t('settings.skillGovernance.ratchetBytesSummary', {
                                  used: entry.used,
                                  limit: entry.limit,
                                  headroom: entry.headroom,
                                  defaultValue: '{{used}} / {{limit}} B ({{headroom}} B headroom)',
                                })}
                              </span>
                            </div>
                            <div className='h-6px w-full overflow-hidden rounded-999px bg-fill-2'>
                              <div
                                className={`h-full rounded-999px transition-all ${
                                  isLow ? 'bg-[rgb(var(--warning-6))]' : 'bg-[rgb(var(--primary-6))]'
                                }`}
                                style={{ width: `${pct}%` }}
                              />
                            </div>
                          </div>
                        );
                      })}
                    </div>
                  </div>
                ) : null}

                {assets.truncated ? (
                  <div
                    data-testid='audit-assets-truncated-notice'
                    className='rounded-8px border border-[rgba(var(--warning-6),0.28)] bg-[rgba(var(--warning-6),0.08)] px-10px py-8px text-11px text-warning-6'
                  >
                    {t('settings.skillGovernance.assetsTruncatedNotice', {
                      defaultValue:
                        'Detailed asset items or findings were trimmed to stay within the 4 MiB snapshot limit; demotion safety evidence is intact.',
                    })}
                  </div>
                ) : null}

                {/* 9-category deterministic findings (attention first, info second; strictly read-only) */}
                <div className='flex flex-col gap-8px' data-testid='audit-findings-list'>
                  <div className='text-12px font-600 text-t-primary'>
                    {t('settings.skillGovernance.findingsSectionTitle', { defaultValue: 'Health findings' })}
                  </div>
                  {sortedFindings.length === 0 ? (
                    <div className='rounded-8px border border-dashed border-border-2 bg-fill-1 px-12px py-18px text-center text-12px text-t-tertiary'>
                      {t('settings.skillGovernance.findingsEmpty', {
                        defaultValue: 'No asset health findings in the latest audit snapshot.',
                      })}
                    </div>
                  ) : (
                    sortedFindings.map((finding) => {
                      const severity = normalizeFindingSeverity(finding.severity);
                      const assetItem = finding.skillName ? assetByName.get(finding.skillName) : undefined;
                      const origins = assetItem?.origins ?? [];
                      return (
                        <div
                          key={finding.id}
                          data-testid={`audit-finding-${normalizeTestId(finding.id)}`}
                          data-finding-severity={severity}
                          data-finding-code={finding.code}
                          className={`flex flex-col gap-6px rounded-10px border p-12px ${
                            severity === 'attention'
                              ? 'border-[rgba(var(--warning-6),0.28)] bg-[rgba(var(--warning-6),0.04)]'
                              : 'border-border-2 bg-base'
                          }`}
                        >
                          <div className='flex flex-wrap items-center gap-6px'>
                            <Tag size='small' color={severity === 'attention' ? 'orangered' : 'arcoblue'}>
                              {severity === 'attention'
                                ? t('settings.skillGovernance.findingSeverityAttention', { defaultValue: 'Attention' })
                                : t('settings.skillGovernance.findingSeverityInfo', { defaultValue: 'Info' })}
                            </Tag>
                            <span className='text-12px font-600 text-t-primary'>
                              {getFindingTitle(finding.code, t)}
                            </span>
                            {finding.skillName ? (
                              <span className='rounded-4px border border-border-2 bg-fill-1 px-6px py-1px text-11px font-500 text-t-primary'>
                                {finding.skillName}
                              </span>
                            ) : null}
                            {origins.map((origin) => (
                              <span
                                key={origin}
                                className='rounded-4px border border-border-2 bg-fill-1 px-5px py-1px text-10px text-t-secondary'
                              >
                                {getAssetOriginLabel(origin, t)}
                              </span>
                            ))}
                            {assetItem?.hiddenReason ? (
                              <Tag size='small' color='gray'>
                                {getHiddenReasonLabel(assetItem.hiddenReason, t)}
                              </Tag>
                            ) : null}
                          </div>
                          <div className='text-12px leading-relaxed text-t-secondary'>
                            {getFindingGuidance(finding, t)}
                          </div>
                        </div>
                      );
                    })
                  )}
                </div>
              </>
            )}

            {/* Hidden catalog skills reference (deleted/disabled; never auto-restored) */}
            {hiddenSkills && hiddenSkills.length > 0 ? (
              <div
                data-testid='audit-hidden-skills-section'
                className='flex flex-col gap-6px rounded-10px border border-border-2 bg-base p-12px'
              >
                <div className='text-12px font-600 text-t-primary'>
                  {t('settings.skillGovernance.hiddenSkillsTitle', {
                    defaultValue: 'Hidden catalog skills (not auto-restored)',
                  })}
                </div>
                <div className='flex flex-wrap gap-6px'>
                  {hiddenSkills.map((item) => (
                    <span
                      key={`${item.name}-${item.reason}`}
                      className='inline-flex items-center gap-4px rounded-6px border border-border-2 bg-fill-1 px-8px py-2px text-11px text-t-secondary'
                    >
                      <span className='font-500 text-t-primary'>{item.name}</span>
                      <span>·</span>
                      <span>{getHiddenReasonLabel(item.reason, t)}</span>
                    </span>
                  ))}
                </div>
              </div>
            ) : null}
          </div>
        ) : (
          <div className='flex flex-col gap-12px' data-testid='drawer-suggestions-panel'>
            {applySkippedNotice && applySkippedNotice.length > 0 ? (
              <div
                role='alert'
                data-testid='suggestions-apply-result-notice'
                className='rounded-8px border border-[rgba(var(--warning-6),0.3)] bg-[rgba(var(--warning-6),0.08)] px-12px py-10px text-12px text-warning-6'
              >
                <div className='mb-4px font-600'>
                  {t('settings.skillGovernance.applySuggestionsSkippedBannerTitle', {
                    defaultValue: 'Skipped suggestions (no changes written)',
                  })}
                </div>
                <ul className='m-0 list-disc ps-16px'>
                  {applySkippedNotice.map((item, idx) => (
                    <li key={`${idx}-${item}`}>{item}</li>
                  ))}
                </ul>
              </div>
            ) : null}

            {step === 'select' ? (
              suggestions.length === 0 ? (
                <div className='rounded-8px border border-dashed border-border-2 bg-fill-1 px-12px py-24px text-center text-12px text-t-tertiary'>
                  {t('settings.skillGovernance.noSuggestions', {
                    defaultValue: 'No optimization suggestions in the latest audit snapshot.',
                  })}
                </div>
              ) : (
                <>
                  <div className='flex items-center justify-between text-12px'>
                    <Checkbox
                      checked={allSelected}
                      onChange={toggleSelectAll}
                      data-testid='checkbox-select-all-suggestions'
                    >
                      <span className='text-12px text-t-secondary'>
                        {t('conversation.history.selectAll', { defaultValue: 'Select All' })}
                      </span>
                    </Checkbox>
                    <span className='text-t-tertiary'>
                      {t('settings.skillGovernance.suggestionsCountLabel', {
                        count: suggestions.length,
                        defaultValue: '{{count}} suggestion(s)',
                      })}
                    </span>
                  </div>
                  <div className='flex flex-col gap-8px'>
                    {suggestions.map((suggestion) => (
                      <div
                        key={suggestion.id}
                        data-testid={`suggestion-item-${suggestion.id}`}
                        className='flex items-start gap-10px rounded-10px border border-border-2 bg-base p-12px'
                      >
                        <Checkbox
                          checked={selectedIds.has(suggestion.id)}
                          onChange={() => toggleSuggestion(suggestion.id)}
                          data-testid={`checkbox-suggestion-${suggestion.id}`}
                        />
                        <div className='min-w-0 flex-1'>
                          <div className='flex flex-wrap items-center gap-6px'>
                            <span className='text-13px font-600 text-t-primary'>{suggestion.skillName}</span>
                            <Tag size='small' color='orangered'>
                              {getSuggestionActionLabel(suggestion.action, t)}
                            </Tag>
                            {suggestion.canSuggestArchive ? (
                              <Tag size='small' color='gray'>
                                {t('settings.skillGovernance.canArchiveAfterApply', {
                                  defaultValue: 'Archivable after apply',
                                })}
                              </Tag>
                            ) : null}
                          </div>
                          <div className='mt-4px text-12px text-t-secondary'>
                            {getSuggestionReasonLabel(suggestion.reason, t)}
                          </div>
                          <div className='mt-4px flex flex-wrap gap-12px text-11px text-t-tertiary'>
                            <span>
                              {t('settings.skillGovernance.suggestionSavedChars', {
                                chars: suggestion.estimatedSavedChars,
                                defaultValue: 'Est. save {{chars}} chars',
                              })}
                            </span>
                            <span>
                              {t('settings.skillGovernance.suggestionAffectedAssistants', {
                                count: suggestion.affectedAssistantIds.length,
                                defaultValue: 'Affects {{count}} assistant(s)',
                              })}
                            </span>
                          </div>
                        </div>
                      </div>
                    ))}
                  </div>
                </>
              )
            ) : (
              <SkillGovernancePreviewContent
                preview={previewSnapshot?.result ?? null}
                loading={previewLoading}
                error={previewError}
              />
            )}
          </div>
        )}
      </div>
    </Drawer>
  );
};

export default SkillSuggestionsDrawer;
