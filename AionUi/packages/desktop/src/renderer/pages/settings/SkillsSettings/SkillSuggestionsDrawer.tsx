/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type {
  SkillAuditSnapshot,
  SkillGovernanceAction,
  SkillGovernanceApplyResponse,
  SkillGovernancePreviewResponse,
} from '@/common/types/skillGovernance';
import { isHandledGovernanceConflictWarning } from '@/renderer/hooks/skills/useSkillGovernance';
import { Button, Checkbox, Drawer, Message, Tag } from '@arco-design/web-react';
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { getSuggestionActionLabel, getSuggestionReasonLabel } from './SkillGovernanceBadges';
import { SkillGovernancePreviewContent } from './SkillGovernancePreviewModal';
import {
  formatGovernanceDateTime,
  formatSkippedSuggestionItem,
  isAuditCoverageComplete,
} from './skillGovernanceHelpers';

type ApplySuggestionsAction = Extract<SkillGovernanceAction, { type: 'apply_suggestions' }>;

interface LockedSuggestionPreviewSnapshot {
  requestSeq: number;
  action: ApplySuggestionsAction;
  result: SkillGovernancePreviewResponse;
}

export interface SkillSuggestionsDrawerProps {
  visible: boolean;
  auditSnapshot: SkillAuditSnapshot | null;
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
  onClose,
  onPreviewAction,
  onApplyAction,
}) => {
  const { t, i18n } = useTranslation();
  const suggestions = useMemo(() => auditSnapshot?.suggestions ?? [], [auditSnapshot?.suggestions]);
  const suggestionsKey = useMemo(
    () => `${auditSnapshot?.runId ?? ''}:${suggestions.map((s) => s.id).join(',')}`,
    [auditSnapshot?.runId, suggestions]
  );
  const previewRequestSeqRef = useRef(0);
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

  return (
    <Drawer
      visible={visible}
      width={560}
      title={t('settings.skillGovernance.suggestionsDrawerTitle', { defaultValue: 'Daily governance suggestions' })}
      onCancel={handleClose}
      footer={
        step === 'select' ? (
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
        )
      }
    >
      <div className='flex flex-col gap-12px' data-testid='skill-suggestions-drawer'>
        {auditSnapshot ? (
          <div className='flex flex-wrap items-center gap-8px rounded-8px border border-border-2 bg-fill-1 px-12px py-8px text-12px text-t-secondary'>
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
          </div>
        ) : null}

        {auditSnapshot && !isAuditCoverageComplete(auditSnapshot) ? (
          <div
            data-testid='suggestions-insufficient-coverage-banner'
            className='rounded-8px border border-[rgba(var(--warning-6),0.3)] bg-[rgba(var(--warning-6),0.08)] px-12px py-10px text-12px text-warning-6'
          >
            <div className='font-600'>
              {t('settings.skillGovernance.insufficientDataBanner', {
                defaultValue: 'Insufficient data — automatic demotion was skipped in this run.',
              })}
            </div>
            {auditSnapshot.coverage.gaps.length > 0 ? (
              <div className='mt-4px text-11px opacity-90'>{auditSnapshot.coverage.gaps.join(', ')}</div>
            ) : null}
          </div>
        ) : null}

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
    </Drawer>
  );
};

export default SkillSuggestionsDrawer;
