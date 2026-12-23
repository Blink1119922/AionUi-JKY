/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { useEffect, useMemo, useState } from 'react';
import { Alert, Button, Drawer, Spin, Tag } from '@arco-design/web-react';
import { Copy, Edit, Refresh, SendOne } from '@icon-park/react';
import classNames from 'classnames';
import { useTranslation } from 'react-i18next';
import type {
  BackgroundTaskDetailResponse,
  BackgroundTaskHealthLevel,
  BackgroundTaskStatusItem,
} from '@/common/types/backgroundTasks';
import {
  buildDiagnosticMarkdown,
  buildTroubleshootPrefillPrompt,
  formatAlertText,
  formatDiagnosticBlock,
  formatIsoDateTime,
  getModeLabelKey,
  resolveSnapshotTimestamp,
  safePrettyJson,
  toSafeDisplayText,
  type DiagnosticLabels,
} from './backgroundTaskUtils';

type BackgroundTaskDetailDrawerProps = {
  visible: boolean;
  task: BackgroundTaskStatusItem | null;
  detail: BackgroundTaskDetailResponse | null;
  loading: boolean;
  error: string | null;
  dateFormat: Intl.DateTimeFormat;
  onClose: () => void;
  onReload: () => void;
  onEdit: (task: BackgroundTaskStatusItem, detail: BackgroundTaskDetailResponse | null) => void;
  onTroubleshoot: (prefillPrompt: string) => void;
};

function getArcoTagColor(level: BackgroundTaskHealthLevel): string {
  switch (level) {
    case 'RED':
      return 'red';
    case 'YELLOW':
      return 'orangered';
    case 'GREEN':
      return 'green';
    default:
      return 'gray';
  }
}

function getLevelLabelKey(level: BackgroundTaskHealthLevel): string {
  switch (level) {
    case 'RED':
      return 'backgroundTasks.levels.red';
    case 'YELLOW':
      return 'backgroundTasks.levels.yellow';
    case 'GREEN':
      return 'backgroundTasks.levels.green';
    default:
      return 'backgroundTasks.levels.inactive';
  }
}

async function copyTextToClipboard(text: string): Promise<boolean> {
  if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // Fallback below
    }
  }
  if (typeof document !== 'undefined') {
    const textarea = document.createElement('textarea');
    textarea.value = text;
    textarea.setAttribute('readonly', '');
    textarea.style.position = 'fixed';
    textarea.style.opacity = '0';
    document.body.appendChild(textarea);
    textarea.select();
    try {
      return document.execCommand('copy');
    } catch {
      return false;
    } finally {
      document.body.removeChild(textarea);
    }
  }
  return false;
}

const BackgroundTaskDetailDrawer: React.FC<BackgroundTaskDetailDrawerProps> = ({
  visible,
  task,
  detail,
  loading,
  error,
  dateFormat,
  onClose,
  onReload,
  onEdit,
  onTroubleshoot,
}) => {
  const { t } = useTranslation();
  const effective = detail ?? task;
  const [copyNotice, setCopyNotice] = useState<{ type: 'success' | 'error'; content: string } | null>(null);

  useEffect(() => {
    setCopyNotice(null);
  }, [visible, task?.id]);

  const diagnosticLabels = useMemo<DiagnosticLabels>(
    () => ({
      heading: t('backgroundTasks.diagnostic.heading'),
      taskId: t('backgroundTasks.diagnostic.taskId'),
      level: t('backgroundTasks.diagnostic.level'),
      status: t('backgroundTasks.diagnostic.status'),
      mode: t('backgroundTasks.diagnostic.mode'),
      summary: t('backgroundTasks.diagnostic.summary'),
      lastRun: t('backgroundTasks.lastRun'),
      nextRun: t('backgroundTasks.nextRun'),
      alerts: t('backgroundTasks.detail.alerts'),
      noAlerts: t('backgroundTasks.detail.noAlerts'),
      probes: t('backgroundTasks.detail.probes'),
      scheduledTasks: t('backgroundTasks.detail.scheduledTasks'),
      recentRuns: t('backgroundTasks.detail.recentRuns'),
      details: t('backgroundTasks.detail.rawDetails'),
      troubleshootIntro: t('backgroundTasks.diagnostic.troubleshootIntro'),
      troubleshootFooter: t('backgroundTasks.diagnostic.troubleshootFooter'),
    }),
    [t]
  );

  const handleCopyDiagnostic = async () => {
    if (!effective) return;
    const markdown = buildDiagnosticMarkdown(effective, detail, diagnosticLabels);
    const copied = await copyTextToClipboard(markdown);
    if (copied) {
      setCopyNotice({ type: 'success', content: t('backgroundTasks.detail.copySuccess') });
    } else {
      setCopyNotice({ type: 'error', content: t('backgroundTasks.detail.copyFailed') });
    }
  };

  const handleTroubleshootClick = () => {
    if (!effective) return;
    const prompt = buildTroubleshootPrefillPrompt(effective, detail, diagnosticLabels);
    onTroubleshoot(prompt);
  };

  const alerts = (Array.isArray(effective?.alerts) ? effective.alerts : []).map(formatAlertText).filter(Boolean);
  const sanitizedDetails = effective ? safePrettyJson(effective.details) : null;
  const sanitizedSpec = detail?.spec ? safePrettyJson(detail.spec) : null;
  const effectiveName = effective ? toSafeDisplayText(effective.name, '—') : '';
  const effectiveId = effective ? toSafeDisplayText(effective.id, '—') : '';
  const effectiveStatus = effective ? toSafeDisplayText(effective.status, '—') : '';
  const effectiveDescription = effective ? toSafeDisplayText(effective.description) : '';
  const effectiveSummary = effective ? toSafeDisplayText(effective.summary, '—') : '—';
  const probeResults = Array.isArray(detail?.probeResults) ? detail.probeResults : [];
  const scheduledTasks = Array.isArray(detail?.scheduledTasks) ? detail.scheduledTasks : [];
  const recentRuns = Array.isArray(detail?.recentRuns) ? detail.recentRuns : [];

  return (
    <Drawer
      visible={visible}
      unmountOnExit
      width={620}
      title={
        effective ? (
          <div className='flex items-center gap-8px min-w-0'>
            <span className='truncate font-600 text-15px text-t-primary'>{effectiveName}</span>
            <Tag size='small' color={getArcoTagColor(effective.level)}>
              {t(getLevelLabelKey(effective.level))}
            </Tag>
          </div>
        ) : (
          t('backgroundTasks.detail.title')
        )
      }
      footer={null}
      onCancel={onClose}
    >
      {!effective ? null : (
        <div data-testid='bg-task-detail-drawer' className='flex flex-col gap-16px pb-16px'>
          {/* Action toolbar */}
          <div className='flex flex-wrap items-center gap-8px'>
            <Button
              size='small'
              type='primary'
              icon={<SendOne theme='outline' size='14' />}
              data-testid='bg-task-troubleshoot-btn'
              onClick={handleTroubleshootClick}
            >
              {t('backgroundTasks.detail.troubleshoot')}
            </Button>
            <Button
              size='small'
              icon={<Copy theme='outline' size='14' />}
              data-testid='bg-task-copy-diagnostic-btn'
              onClick={() => void handleCopyDiagnostic()}
            >
              {t('backgroundTasks.detail.copyDiagnostic')}
            </Button>
            <Button
              size='small'
              icon={<Edit theme='outline' size='14' />}
              data-testid='bg-task-detail-edit-btn'
              onClick={() => onEdit(effective, detail)}
            >
              {t('backgroundTasks.actions.edit')}
            </Button>
            <Button size='small' icon={<Refresh theme='outline' size='14' />} loading={loading} onClick={onReload}>
              {t('common.refresh')}
            </Button>
          </div>

          {copyNotice && (
            <Alert
              type={copyNotice.type}
              showIcon
              closable
              content={copyNotice.content}
              onClose={() => setCopyNotice(null)}
            />
          )}

          {error && <Alert type='warning' showIcon content={error} />}

          {/* Core overview */}
          <div className='rounded-10px border border-solid border-[var(--color-border-2)] bg-fill-1 p-12px flex flex-col gap-8px text-13px'>
            <div className='flex flex-wrap items-center gap-x-16px gap-y-6px text-12px text-t-secondary'>
              <span>
                {t('backgroundTasks.diagnostic.taskId')}: <code className='text-t-primary'>{effectiveId}</code>
              </span>
              <span>
                {t('backgroundTasks.diagnostic.mode')}:{' '}
                <strong className='text-t-primary'>{t(getModeLabelKey(effective.mode))}</strong>
              </span>
              <span>
                {t('backgroundTasks.diagnostic.status')}: <strong className='text-t-primary'>{effectiveStatus}</strong>
              </span>
            </div>
            {effectiveDescription && <p className='m-0 text-12px text-t-secondary'>{effectiveDescription}</p>}
            <div className='text-13px text-t-primary leading-20px'>{effectiveSummary}</div>
            <div className='flex flex-wrap gap-x-20px gap-y-4px text-12px text-t-secondary'>
              <span>
                {t('backgroundTasks.lastRun')}: {formatIsoDateTime(effective.lastRunAt, dateFormat)}
              </span>
              <span>
                {t('backgroundTasks.nextRun')}: {formatIsoDateTime(effective.nextRunAt, dateFormat)}
              </span>
            </div>
          </div>

          {/* Alerts */}
          <section className='flex flex-col gap-6px'>
            <h3 className='m-0 text-13px font-600 text-t-primary'>{t('backgroundTasks.detail.alerts')}</h3>
            {alerts.length > 0 ? (
              <div className='flex flex-col gap-6px'>
                {alerts.map((alertText, idx) => (
                  <Alert
                    key={`${idx}-${alertText.slice(0, 24)}`}
                    type={effective.level === 'RED' ? 'error' : 'warning'}
                    showIcon
                    content={<span className='break-words'>{alertText}</span>}
                  />
                ))}
              </div>
            ) : (
              <div className='text-12px text-t-tertiary'>{t('backgroundTasks.detail.noAlerts')}</div>
            )}
          </section>

          {loading && !detail ? (
            <div className='py-24px flex items-center justify-center'>
              <Spin />
            </div>
          ) : (
            <>
              {/* Probe results */}
              <section className='flex flex-col gap-6px'>
                <h3 className='m-0 text-13px font-600 text-t-primary'>{t('backgroundTasks.detail.probes')}</h3>
                {probeResults.length > 0 ? (
                  <div className='flex flex-col gap-8px'>
                    {probeResults.map((entry, idx) => {
                      const safeEntry = entry && typeof entry === 'object' ? entry : {};
                      const probeKind =
                        toSafeDisplayText(safeEntry.probe?.kind) ||
                        toSafeDisplayText(safeEntry.kind) ||
                        `Probe #${idx + 1}`;
                      const rawProbeLevel = safeEntry.result?.level ?? safeEntry.level;
                      const probeLevel =
                        typeof rawProbeLevel === 'string' && rawProbeLevel.trim()
                          ? (rawProbeLevel.trim() as BackgroundTaskHealthLevel)
                          : undefined;
                      const probeStatus =
                        toSafeDisplayText(safeEntry.result?.status) || toSafeDisplayText(safeEntry.status);
                      const probeSummary =
                        toSafeDisplayText(safeEntry.result?.summary) || toSafeDisplayText(safeEntry.summary);
                      const rawProbeAlerts = safeEntry.result?.alerts ?? safeEntry.alerts;
                      const probeAlerts = (Array.isArray(rawProbeAlerts) ? rawProbeAlerts : [])
                        .map(formatAlertText)
                        .filter(Boolean);
                      const probeDetailsText = safePrettyJson(safeEntry.result?.details ?? safeEntry.details);

                      return (
                        <div
                          key={`${probeKind}-${idx}`}
                          data-testid={`bg-task-probe-result-${idx}`}
                          className='rounded-8px border border-solid border-[var(--color-border-2)] bg-fill-1 p-10px flex flex-col gap-4px text-12px'
                        >
                          <div className='flex items-center justify-between gap-8px'>
                            <div className='flex items-center gap-6px min-w-0'>
                              <span className='font-600 text-t-primary'>{probeKind}</span>
                              {probeStatus && (
                                <span className='text-11px text-t-secondary truncate'>{probeStatus}</span>
                              )}
                            </div>
                            {probeLevel && (
                              <Tag size='small' color={getArcoTagColor(probeLevel)}>
                                {t(getLevelLabelKey(probeLevel))}
                              </Tag>
                            )}
                          </div>
                          {probeSummary && <div className='text-t-primary'>{probeSummary}</div>}
                          {probeAlerts.length > 0 && (
                            <div className='flex flex-col gap-2px text-11px text-[rgb(var(--warning-6))]'>
                              {probeAlerts.map((alertText, aIdx) => (
                                <span key={`${aIdx}-${alertText.slice(0, 16)}`} className='break-words'>
                                  • {alertText}
                                </span>
                              ))}
                            </div>
                          )}
                          {probeDetailsText && (
                            <pre className='m-0 max-h-160px overflow-auto rounded-6px bg-fill-2 p-8px text-11px leading-16px text-t-secondary whitespace-pre-wrap break-words'>
                              {probeDetailsText}
                            </pre>
                          )}
                        </div>
                      );
                    })}
                  </div>
                ) : (
                  <div className='text-12px text-t-tertiary'>{t('backgroundTasks.detail.emptySection')}</div>
                )}
              </section>

              {/* Scheduled tasks snapshots */}
              {scheduledTasks.length > 0 && (
                <section className='flex flex-col gap-6px'>
                  <h3 className='m-0 text-13px font-600 text-t-primary'>
                    {t('backgroundTasks.detail.scheduledTasks')}
                  </h3>
                  <div className='flex flex-col gap-6px'>
                    {scheduledTasks.map((snap, idx) => {
                      const safeSnap = snap && typeof snap === 'object' ? snap : {};
                      const taskUri =
                        toSafeDisplayText(safeSnap.uri) ||
                        toSafeDisplayText(safeSnap.taskPath) ||
                        toSafeDisplayText(safeSnap.task_path) ||
                        toSafeDisplayText(safeSnap.taskName) ||
                        toSafeDisplayText(safeSnap.task_name) ||
                        `#${idx + 1}`;
                      const stateText = toSafeDisplayText(safeSnap.state);
                      const lastRun = resolveSnapshotTimestamp(
                        safeSnap.lastRunAt,
                        safeSnap.lastRunTime,
                        safeSnap.last_run_time,
                        safeSnap.last_run_at
                      );
                      const nextRun = resolveSnapshotTimestamp(
                        safeSnap.nextRunAt,
                        safeSnap.nextRunTime,
                        safeSnap.next_run_time,
                        safeSnap.next_run_at
                      );
                      const lastTaskResultText =
                        toSafeDisplayText(safeSnap.lastTaskResult) || toSafeDisplayText(safeSnap.last_task_result);

                      return (
                        <div
                          key={`${taskUri}-${idx}`}
                          data-testid={`bg-task-scheduled-snapshot-${idx}`}
                          className='rounded-8px border border-solid border-[var(--color-border-2)] bg-fill-1 p-10px text-12px flex flex-col gap-4px'
                        >
                          <div className='flex items-center justify-between gap-8px'>
                            <code className='font-600 text-t-primary break-all'>{taskUri}</code>
                            {stateText && (
                              <span
                                className={classNames(
                                  'px-6px py-1px rounded-6px text-11px bg-fill-2 text-t-secondary shrink-0'
                                )}
                              >
                                {stateText}
                              </span>
                            )}
                          </div>
                          <div className='flex flex-wrap gap-x-14px gap-y-2px text-11px text-t-secondary'>
                            {lastRun.present && (
                              <span>
                                {t('backgroundTasks.lastRun')}: {formatIsoDateTime(lastRun.value, dateFormat)}
                              </span>
                            )}
                            {nextRun.present && (
                              <span>
                                {t('backgroundTasks.nextRun')}: {formatIsoDateTime(nextRun.value, dateFormat)}
                              </span>
                            )}
                            {lastTaskResultText && (
                              <span>
                                {t('backgroundTasks.detail.exitCode')}: {lastTaskResultText}
                              </span>
                            )}
                          </div>
                        </div>
                      );
                    })}
                  </div>
                </section>
              )}

              {/* Recent action runs */}
              <section className='flex flex-col gap-6px'>
                <h3 className='m-0 text-13px font-600 text-t-primary'>{t('backgroundTasks.detail.recentRuns')}</h3>
                {recentRuns.length > 0 ? (
                  <div className='flex flex-col gap-6px'>
                    {recentRuns.map((run, idx) => {
                      const safeRun = run && typeof run === 'object' ? run : {};
                      const runTime = resolveSnapshotTimestamp(safeRun.at, safeRun.startedAt, safeRun.started_at);
                      const runAction = toSafeDisplayText(safeRun.action, 'action');
                      const runState = toSafeDisplayText(safeRun.state) || toSafeDisplayText(safeRun.status);
                      const formattedOutput = formatDiagnosticBlock(
                        safeRun.output ?? safeRun.stdout ?? safeRun.message
                      );
                      const formattedError = formatDiagnosticBlock(safeRun.error ?? safeRun.stderr);
                      const exitCodeSuffix =
                        typeof safeRun.exitCode === 'number' && Number.isFinite(safeRun.exitCode)
                          ? ` · code ${safeRun.exitCode}`
                          : '';
                      const statusBadge =
                        typeof safeRun.success === 'boolean' ? (
                          <Tag size='small' color={safeRun.success ? 'green' : 'red'}>
                            {safeRun.success
                              ? t('backgroundTasks.detail.runSuccess')
                              : t('backgroundTasks.detail.runFailed')}
                          </Tag>
                        ) : runState === 'started' ? (
                          <Tag size='small' color='arcoblue'>
                            {t('backgroundTasks.detail.runStarted')}
                          </Tag>
                        ) : (
                          <span className='text-11px text-t-secondary'>
                            {runState || '—'}
                            {exitCodeSuffix}
                          </span>
                        );
                      const runKeyBase =
                        toSafeDisplayText(safeRun.runId) ||
                        toSafeDisplayText(safeRun.id) ||
                        `${toSafeDisplayText(safeRun.taskId, 'task')}-${runAction}-${runTime.value ?? idx}`;

                      return (
                        <div
                          key={`${runKeyBase}-${idx}`}
                          data-testid={`bg-task-recent-run-${idx}`}
                          className='rounded-8px border border-solid border-[var(--color-border-2)] bg-fill-1 p-10px text-12px flex flex-col gap-4px'
                        >
                          <div className='flex items-center justify-between gap-8px'>
                            <span className='font-600 text-t-primary'>{runAction}</span>
                            {statusBadge}
                          </div>
                          {(runTime.value ||
                            (typeof safeRun.durationMs === 'number' && Number.isFinite(safeRun.durationMs))) && (
                            <div className='text-11px text-t-secondary'>
                              {formatIsoDateTime(runTime.value, dateFormat)}
                              {typeof safeRun.durationMs === 'number' && Number.isFinite(safeRun.durationMs)
                                ? ` (${safeRun.durationMs}ms)`
                                : ''}
                            </div>
                          )}
                          {formattedOutput && (
                            <pre className='m-0 max-h-120px overflow-auto rounded-6px bg-fill-2 p-6px text-11px text-t-primary whitespace-pre-wrap break-words'>
                              {formattedOutput}
                            </pre>
                          )}
                          {formattedError && (
                            <pre className='m-0 max-h-120px overflow-auto rounded-6px bg-[rgba(var(--danger-6),0.08)] p-6px text-11px text-[rgb(var(--danger-6))] whitespace-pre-wrap break-words'>
                              {formattedError}
                            </pre>
                          )}
                        </div>
                      );
                    })}
                  </div>
                ) : (
                  <div className='text-12px text-t-tertiary'>{t('backgroundTasks.detail.noRuns')}</div>
                )}
              </section>

              {/* Raw details */}
              {sanitizedDetails && sanitizedDetails !== '{}' && sanitizedDetails !== '[]' && (
                <section className='flex flex-col gap-6px'>
                  <h3 className='m-0 text-13px font-600 text-t-primary'>{t('backgroundTasks.detail.rawDetails')}</h3>
                  <pre className='m-0 max-h-240px overflow-auto rounded-8px bg-fill-2 p-10px text-11px leading-16px text-t-primary whitespace-pre-wrap break-words'>
                    {sanitizedDetails}
                  </pre>
                </section>
              )}

              {/* Spec snapshot */}
              {sanitizedSpec && (
                <section className='flex flex-col gap-6px'>
                  <h3 className='m-0 text-13px font-600 text-t-primary'>{t('backgroundTasks.detail.spec')}</h3>
                  <pre className='m-0 max-h-220px overflow-auto rounded-8px bg-fill-2 p-10px text-11px leading-16px text-t-secondary whitespace-pre-wrap break-words'>
                    {sanitizedSpec}
                  </pre>
                </section>
              )}
            </>
          )}
        </div>
      )}
    </Drawer>
  );
};

export default BackgroundTaskDetailDrawer;
