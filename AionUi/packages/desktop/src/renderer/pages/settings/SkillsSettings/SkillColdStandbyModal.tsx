/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type { SkillGovernanceColdStandbyResponse } from '@/common/types/skillGovernance';
import {
  extractArchiveBlockers,
  isArchiveBlockedError,
  isHandledGovernanceConflictWarning,
} from '@/renderer/hooks/skills/useSkillGovernance';
import { Button, Message, Modal, Spin, Tag } from '@arco-design/web-react';
import React, { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { getArchiveBlockerLabel } from './SkillGovernanceBadges';

export interface SkillColdStandbyModalProps {
  visible: boolean;
  action: 'archive' | 'restore';
  skillName: string | null;
  onColdStandby: (params: {
    action: 'archive' | 'restore';
    skillName: string;
    dryRun?: boolean;
    expectedRevision?: number;
  }) => Promise<SkillGovernanceColdStandbyResponse>;
  onClose: () => void;
}

const SkillColdStandbyModal: React.FC<SkillColdStandbyModalProps> = ({
  visible,
  action,
  skillName,
  onColdStandby,
  onClose,
}) => {
  const { t } = useTranslation();
  const tRef = useRef(t);
  tRef.current = t;
  const [dryRunResult, setDryRunResult] = useState<SkillGovernanceColdStandbyResponse | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    if (!visible || !skillName) {
      setDryRunResult(null);
      setError(null);
      setLoading(false);
      return;
    }

    let cancelled = false;
    setLoading(true);
    setError(null);
    setDryRunResult(null);

    void onColdStandby({ action, skillName, dryRun: true })
      .then((result) => {
        if (!cancelled) {
          setDryRunResult(result);
        }
      })
      .catch((err) => {
        if (!cancelled) {
          console.error('Cold standby dry-run failed:', err);
          setError(
            err instanceof Error
              ? err.message
              : tRef.current('settings.skillGovernance.coldStandbyPreflightFailed', {
                  defaultValue: 'Preflight check failed',
                })
          );
        }
      })
      .finally(() => {
        if (!cancelled) {
          setLoading(false);
        }
      });

    return () => {
      cancelled = true;
    };
  }, [action, onColdStandby, skillName, visible]);

  const hasBlockers = Boolean(dryRunResult && dryRunResult.blockers.length > 0);
  const canConfirm = !loading && !submitting && !error && Boolean(dryRunResult) && !hasBlockers;

  const handleConfirm = useCallback(async () => {
    if (!skillName || !dryRunResult || dryRunResult.blockers.length > 0) return;
    setSubmitting(true);
    try {
      await onColdStandby({
        action,
        skillName,
        dryRun: false,
        expectedRevision: dryRunResult.revision,
      });
      Message.success(
        action === 'archive'
          ? t('settings.skillGovernance.archiveSuccess', {
              name: skillName,
              defaultValue: 'Moved "{{name}}" to extra cold standby',
            })
          : t('settings.skillGovernance.restoreSuccess', {
              name: skillName,
              defaultValue: 'Restored "{{name}}" to primary skills',
            })
      );
      onClose();
    } catch (err) {
      if (isArchiveBlockedError(err)) {
        const blockers = extractArchiveBlockers(err);
        if (blockers.length > 0) {
          setDryRunResult((prev) => (prev ? { ...prev, blockers } : prev));
          return;
        }
      }
      console.error('Cold standby execution failed:', err);
      if (!isHandledGovernanceConflictWarning(err)) {
        Message.error(
          t('settings.skillGovernance.actionFailed', { defaultValue: 'Failed to update skill governance' })
        );
      }
    } finally {
      setSubmitting(false);
    }
  }, [action, dryRunResult, onClose, onColdStandby, skillName, t]);

  const title =
    action === 'archive'
      ? t('settings.skillGovernance.archiveModalTitle', {
          name: skillName ?? '',
          defaultValue: 'Move "{{name}}" to extra cold standby',
        })
      : t('settings.skillGovernance.restoreModalTitle', {
          name: skillName ?? '',
          defaultValue: 'Restore "{{name}}" to primary skills',
        });

  return (
    <Modal
      visible={visible}
      title={title}
      onCancel={() => {
        if (!submitting) onClose();
      }}
      style={{ width: 560, maxWidth: '92vw' }}
      footer={
        <div className='flex items-center justify-end gap-8px'>
          <Button onClick={onClose} disabled={submitting} data-testid='btn-cancel-cold-standby'>
            {t('common.cancel', { defaultValue: 'Cancel' })}
          </Button>
          <Button
            type='primary'
            status={action === 'archive' ? 'warning' : 'default'}
            loading={submitting}
            disabled={!canConfirm}
            onClick={() => void handleConfirm()}
            data-testid='btn-confirm-cold-standby'
          >
            {action === 'archive'
              ? t('settings.skillGovernance.confirmArchive', { defaultValue: 'Move to extra standby' })
              : t('settings.skillGovernance.confirmRestore', { defaultValue: 'Restore to primary' })}
          </Button>
        </div>
      }
    >
      <div className='flex flex-col gap-12px' data-testid='skill-cold-standby-modal'>
        <p className='m-0 text-12px leading-relaxed text-t-secondary'>
          {action === 'archive'
            ? t('settings.skillGovernance.archiveModalDescription', {
                defaultValue:
                  'Moves this shared skill from skills/ to extra-skills/, records it in dormant-unmounted.json so daily sync will not remount it, and removes its per-skill junctions from the 4 CLI targets.',
              })
            : t('settings.skillGovernance.restoreModalDescription', {
                defaultValue:
                  'Moves this skill back from extra-skills/ to skills/, removes it from dormant-unmounted.json, and restores per-skill junctions for the 4 CLI targets.',
              })}
        </p>

        {loading ? (
          <div className='flex items-center justify-center py-24px' data-testid='cold-standby-loading'>
            <Spin />
          </div>
        ) : error ? (
          <div
            role='alert'
            data-testid='cold-standby-error'
            className='rounded-8px border border-[rgb(var(--danger-3))] bg-[rgb(var(--danger-1))] px-12px py-10px text-12px text-[rgb(var(--danger-6))]'
          >
            {error}
          </div>
        ) : dryRunResult ? (
          <>
            {hasBlockers ? (
              <div
                role='alert'
                data-testid='cold-standby-blockers'
                className='rounded-8px border border-[rgb(var(--danger-3))] bg-[rgb(var(--danger-1))] px-12px py-10px text-12px text-[rgb(var(--danger-6))]'
              >
                <div className='mb-4px font-600'>
                  {t('settings.skillGovernance.coldStandbyBlockedTitle', {
                    defaultValue: 'Cannot proceed due to safety checks:',
                  })}
                </div>
                <ul className='m-0 list-disc ps-16px'>
                  {dryRunResult.blockers.map((blocker) => (
                    <li key={blocker}>{getArchiveBlockerLabel(blocker, t)}</li>
                  ))}
                </ul>
              </div>
            ) : (
              <div
                data-testid='cold-standby-ready'
                className='rounded-8px border border-[rgba(var(--success-6),0.28)] bg-[rgba(var(--success-6),0.08)] px-12px py-8px text-12px text-[rgb(var(--success-6))]'
              >
                {t('settings.skillGovernance.coldStandbyPreflightPassed', {
                  defaultValue: 'All safety preflight checks passed.',
                })}
              </div>
            )}

            {dryRunResult.cliTargets.length > 0 ? (
              <div className='rounded-8px border border-border-2 bg-fill-1 p-10px'>
                <div className='mb-6px text-12px font-600 text-t-primary'>
                  {t('settings.skillGovernance.coldStandbyCliTargets', { defaultValue: 'Affected CLI targets' })}
                </div>
                <div className='flex flex-col gap-6px'>
                  {dryRunResult.cliTargets.map((target) => (
                    <div
                      key={`${target.name}-${target.targetPath}`}
                      className='flex flex-wrap items-center justify-between gap-6px text-11px'
                    >
                      <span className='font-500 text-t-primary'>{target.name}</span>
                      <span className='truncate text-t-tertiary' title={target.targetPath}>
                        {target.targetPath}
                      </span>
                      <Tag
                        size='small'
                        color={
                          target.status === 'blocked' || target.status === 'conflict'
                            ? 'red'
                            : target.status === 'done'
                              ? 'green'
                              : 'arcoblue'
                        }
                      >
                        {target.action} · {target.status}
                      </Tag>
                    </div>
                  ))}
                </div>
              </div>
            ) : null}
          </>
        ) : null}
      </div>
    </Modal>
  );
};

export default SkillColdStandbyModal;
