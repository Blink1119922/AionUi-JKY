/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type { SkillGovernancePreviewResponse, SkillGovernanceSyncMode } from '@/common/types/skillGovernance';
import { Button, Modal, Radio, Spin, Tag } from '@arco-design/web-react';
import React from 'react';
import { useTranslation } from 'react-i18next';
import { formatSignedDelta, formatSkippedSuggestionItem } from './skillGovernanceHelpers';

export const SkillGovernancePreviewContent: React.FC<{
  preview: SkillGovernancePreviewResponse | null;
  loading: boolean;
  error?: string | null;
}> = ({ preview, loading, error }) => {
  const { t } = useTranslation();

  if (loading) {
    return (
      <div className='flex items-center justify-center py-32px' data-testid='governance-preview-loading'>
        <Spin />
      </div>
    );
  }

  if (error) {
    return (
      <div
        role='alert'
        data-testid='governance-preview-error'
        className='rounded-8px border border-[rgb(var(--danger-3))] bg-[rgb(var(--danger-1))] px-12px py-10px text-12px text-[rgb(var(--danger-6))]'
      >
        {error}
      </div>
    );
  }

  if (!preview) {
    return null;
  }

  return (
    <div className='flex flex-col gap-12px' data-testid='governance-preview-content'>
      <div className='flex flex-wrap items-center justify-between gap-8px rounded-8px border border-border-2 bg-fill-1 px-12px py-8px text-12px'>
        <span className='text-t-secondary'>
          {t('settings.skillGovernance.previewAffectedCount', {
            count: preview.affectedAssistants.length,
            defaultValue: 'Affected assistants: {{count}}',
          })}
        </span>
        <span
          data-testid='governance-preview-total-char-delta'
          className={`font-600 tabular-nums ${
            preview.totalCharDelta <= 0 ? 'text-[rgb(var(--success-6))]' : 'text-warning-6'
          }`}
        >
          {t('settings.skillGovernance.previewTotalCharDelta', {
            delta: formatSignedDelta(preview.totalCharDelta),
            defaultValue: 'Estimated prompt change: {{delta}} chars',
          })}
        </span>
      </div>

      {preview.warnings.length > 0 ? (
        <div
          data-testid='governance-preview-warnings'
          className='rounded-8px border border-[rgba(var(--warning-6),0.28)] bg-[rgba(var(--warning-6),0.08)] px-12px py-8px text-12px text-warning-6'
        >
          <ul className='m-0 list-disc ps-16px'>
            {preview.warnings.map((warning) => (
              <li key={warning}>{warning}</li>
            ))}
          </ul>
        </div>
      ) : null}

      {preview.skippedSuggestions.length > 0 ? (
        <div
          data-testid='governance-preview-skipped'
          className='rounded-8px border border-border-2 bg-fill-1 px-12px py-8px text-12px text-t-secondary'
        >
          <div className='mb-4px font-600 text-t-primary'>
            {t('settings.skillGovernance.previewSkippedTitle', { defaultValue: 'Protected / skipped items' })}
          </div>
          <ul className='m-0 list-disc ps-16px'>
            {preview.skippedSuggestions.map((item, idx) => (
              <li key={`${idx}-${formatSkippedSuggestionItem(item)}`}>{formatSkippedSuggestionItem(item)}</li>
            ))}
          </ul>
        </div>
      ) : null}

      {preview.affectedAssistants.length === 0 ? (
        <div className='rounded-8px border border-dashed border-border-2 bg-fill-1 px-12px py-16px text-center text-12px text-t-tertiary'>
          {t('settings.skillGovernance.previewNoAssistantChanges', {
            defaultValue: 'No assistant skill lists will change.',
          })}
        </div>
      ) : (
        <div className='flex max-h-320px flex-col gap-8px overflow-auto'>
          {preview.affectedAssistants.map((item) => (
            <div
              key={item.assistantId}
              data-testid={`preview-assistant-row-${item.assistantId}`}
              className='rounded-8px border border-border-2 bg-base px-12px py-10px text-12px'
            >
              <div className='flex flex-wrap items-center justify-between gap-8px'>
                <div className='flex flex-wrap items-center gap-6px'>
                  <span className='font-600 text-t-primary'>{item.name}</span>
                  {item.isBuiltin ? (
                    <Tag size='small' color='gray'>
                      {t('settings.skillsHub.detailBuiltinAssistant', { defaultValue: 'Built-in' })}
                    </Tag>
                  ) : null}
                  {item.willCreateClone ? (
                    <Tag size='small' color='arcoblue' data-testid={`preview-clone-badge-${item.assistantId}`}>
                      {t('settings.skillGovernance.previewWillCreateClone', {
                        defaultValue: 'First-time built-in clone',
                      })}
                    </Tag>
                  ) : null}
                  {item.modeChange ? (
                    <Tag size='small' color='orangered' data-testid={`preview-mode-change-${item.assistantId}`}>
                      {item.modeChange}
                    </Tag>
                  ) : null}
                </div>
                <span className='text-t-secondary tabular-nums'>
                  {item.beforeCount} → {item.afterCount} ({formatSignedDelta(item.charDelta)}{' '}
                  {t('settings.skillGovernance.charsUnit', { defaultValue: 'chars' })})
                </span>
              </div>

              <div className='mt-6px flex flex-wrap gap-x-12px gap-y-4px text-11px text-t-secondary'>
                {item.added.length > 0 ? (
                  <span className='text-[rgb(var(--success-6))]'>
                    +{item.added.length}: {item.added.join(', ')}
                  </span>
                ) : null}
                {item.removed.length > 0 ? (
                  <span className='text-[rgb(var(--danger-6))]'>
                    -{item.removed.length}: {item.removed.join(', ')}
                  </span>
                ) : null}
                {item.preservedOverrides.length > 0 ? (
                  <span className='text-primary-6' data-testid={`preview-preserved-${item.assistantId}`}>
                    {t('settings.skillGovernance.previewPreservedOverrides', {
                      skills: item.preservedOverrides.join(', '),
                      defaultValue: 'Preserved overrides: {{skills}}',
                    })}
                  </span>
                ) : null}
              </div>
            </div>
          ))}
        </div>
      )}
    </div>
  );
};

export interface SkillGovernancePreviewModalProps {
  visible: boolean;
  title: string;
  preview: SkillGovernancePreviewResponse | null;
  loading: boolean;
  submitting: boolean;
  canConfirm?: boolean;
  error?: string | null;
  syncMode?: SkillGovernanceSyncMode;
  onSyncModeChange?: (mode: SkillGovernanceSyncMode) => void;
  onConfirm: () => void;
  onCancel: () => void;
}

const SkillGovernancePreviewModal: React.FC<SkillGovernancePreviewModalProps> = ({
  visible,
  title,
  preview,
  loading,
  submitting,
  canConfirm,
  error,
  syncMode,
  onSyncModeChange,
  onConfirm,
  onCancel,
}) => {
  const { t } = useTranslation();
  const confirmEnabled = canConfirm ?? (!loading && !error && Boolean(preview));

  return (
    <Modal
      visible={visible}
      title={title}
      onCancel={onCancel}
      style={{ width: 640, maxWidth: '92vw' }}
      footer={
        <div className='flex items-center justify-end gap-8px'>
          <Button onClick={onCancel} disabled={submitting} data-testid='btn-cancel-governance-apply'>
            {t('common.cancel', { defaultValue: 'Cancel' })}
          </Button>
          <Button
            type='primary'
            loading={submitting}
            disabled={!confirmEnabled}
            onClick={onConfirm}
            data-testid='btn-confirm-governance-apply'
          >
            {t('settings.skillGovernance.confirmApply', { defaultValue: 'Confirm & apply' })}
          </Button>
        </div>
      }
    >
      <div className='flex flex-col gap-12px' data-testid='skill-governance-preview-modal'>
        {syncMode && onSyncModeChange ? (
          <div className='rounded-8px border border-border-2 bg-fill-1 px-12px py-10px'>
            <div className='mb-6px text-12px font-600 text-t-primary'>
              {t('settings.skillGovernance.syncModeTitle', { defaultValue: 'Sync strategy' })}
            </div>
            <Radio.Group
              value={syncMode}
              disabled={submitting}
              onChange={(value) => onSyncModeChange(value as SkillGovernanceSyncMode)}
              direction='vertical'
            >
              <Radio value='preserve_overrides' data-testid='radio-sync-preserve'>
                <span className='text-12px text-t-primary'>
                  {t('settings.skillGovernance.syncModePreserve', {
                    defaultValue: 'Preserve per-assistant overrides (recommended)',
                  })}
                </span>
              </Radio>
              <Radio value='reset_to_template' data-testid='radio-sync-reset'>
                <span className='text-12px text-t-primary'>
                  {t('settings.skillGovernance.syncModeReset', {
                    defaultValue: 'Overwrite all assistants in this role with template',
                  })}
                </span>
              </Radio>
            </Radio.Group>
          </div>
        ) : null}

        <SkillGovernancePreviewContent preview={preview} loading={loading} error={error} />
      </div>
    </Modal>
  );
};

export default SkillGovernancePreviewModal;
