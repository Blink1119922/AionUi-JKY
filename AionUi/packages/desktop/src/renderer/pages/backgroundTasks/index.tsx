/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Alert, Button, Empty, Modal, Spin, Tag, Tooltip } from '@arco-design/web-react';
import { Attention, Delete, Edit, Plus, Refresh } from '@icon-park/react';
import classNames from 'classnames';
import { useTranslation } from 'react-i18next';
import { useNavigate } from 'react-router-dom';
import { backgroundTasks } from '@/common/adapter/ipcBridge';
import type {
  BackgroundTaskActionName,
  BackgroundTaskDetailResponse,
  BackgroundTaskHealthLevel,
  BackgroundTasksStatusResponse,
  BackgroundTaskSpec,
  BackgroundTaskStatusItem,
} from '@/common/types/backgroundTasks';
import AionSelect from '@renderer/components/base/AionSelect';
import {
  BackgroundTasksStateProvider,
  useBackgroundTasksState,
  useOptionalBackgroundTasksState,
} from '@renderer/context/BackgroundTasksStateContext';
import { useLayoutContext } from '@renderer/hooks/context/LayoutContext';
import SettingsPageHeader from '@renderer/pages/settings/components/SettingsPageHeader';
import BackgroundTaskConfirmModal, { type PendingBackgroundTaskConfirmation } from './BackgroundTaskConfirmModal';
import BackgroundTaskDetailDrawer from './BackgroundTaskDetailDrawer';
import BackgroundTaskEditorModal from './BackgroundTaskEditorModal';
import {
  extractBackgroundTaskConfirmationError,
  formatAlertText,
  formatIsoDateTime,
  getActionLabelKey,
  getBackendErrorCode,
  getBackendErrorMessage,
  getLevelSeverityOrder,
  getModeLabelKey,
  hasAnyBoundAction,
  isActionAvailable,
  isRevisionConflictError,
  toSafeDisplayText,
} from './backgroundTaskUtils';
import { BACKGROUND_TASKS_REFRESH_INTERVALS } from './useBackgroundTasksAutoRefresh';

type LevelFilter = 'ALL' | BackgroundTaskHealthLevel;

type ActionNotice = {
  type: 'success' | 'error' | 'warning';
  content: string;
};

function getLevelTagColor(level: BackgroundTaskHealthLevel): string {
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

function getLevelDotClass(level: BackgroundTaskHealthLevel): string {
  switch (level) {
    case 'RED':
      return 'bg-[rgb(var(--danger-6))]';
    case 'YELLOW':
      return 'bg-[rgb(var(--warning-6))]';
    case 'GREEN':
      return 'bg-[rgb(var(--success-6))]';
    default:
      return 'bg-[var(--color-text-4)]';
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

const BackgroundTasksPageContent: React.FC = () => {
  const { t, i18n } = useTranslation();
  const navigate = useNavigate();
  const layout = useLayoutContext();
  const isMobile = layout?.isMobile ?? false;

  const { summary, status, loading, failed, intervalMinutes, setIntervalMinutes, loadStatus, refreshNow, applyStatus } =
    useBackgroundTasksState();

  const [levelFilter, setLevelFilter] = useState<LevelFilter>('ALL');
  const [notice, setNotice] = useState<ActionNotice | null>(null);
  const [busyKey, setBusyKey] = useState<string | null>(null);

  // 428 confirmation modal state
  const [pendingConfirm, setPendingConfirm] = useState<PendingBackgroundTaskConfirmation | null>(null);

  // Detail drawer state
  const [detailVisible, setDetailVisible] = useState(false);
  const [selectedTask, setSelectedTask] = useState<BackgroundTaskStatusItem | null>(null);
  const [detailData, setDetailData] = useState<BackgroundTaskDetailResponse | null>(null);
  const [detailRevision, setDetailRevision] = useState<number | undefined>(undefined);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);
  const detailRequestIdRef = useRef(0);
  const statusRevisionRef = useRef<number | undefined>(status?.revision);
  statusRevisionRef.current = status?.revision;

  // Create / Edit modal state (editingRevision is frozen when opening the editor so auto-refresh cannot bypass 409)
  const [editorVisible, setEditorVisible] = useState(false);
  const [editorMode, setEditorMode] = useState<'create' | 'edit'>('create');
  const [editorEditingTaskId, setEditorEditingTaskId] = useState<string | null>(null);
  const [editorInitialSpec, setEditorInitialSpec] = useState<BackgroundTaskSpec | null>(null);
  const [editorBaseRevision, setEditorBaseRevision] = useState<number | undefined>(undefined);
  const [editorReloadSeq, setEditorReloadSeq] = useState(0);
  const [editorSubmitting, setEditorSubmitting] = useState(false);
  const [editorConflictError, setEditorConflictError] = useState<string | null>(null);
  const [editorReloading, setEditorReloading] = useState(false);
  const editorSessionSeqRef = useRef(0);
  const editorReloadingRef = useRef(false);

  // Delete / Reset seed confirmation state
  const [pendingDelete, setPendingDelete] = useState<BackgroundTaskStatusItem | null>(null);
  const [resetSeedVisible, setResetSeedVisible] = useState(false);
  const [mutationBusy, setMutationBusy] = useState(false);

  const language = i18n.resolvedLanguage ?? i18n.language;
  const dateFormat = useMemo(
    () => new Intl.DateTimeFormat(language || undefined, { dateStyle: 'medium', timeStyle: 'short' }),
    [language]
  );

  // Load full task list when opening /background-tasks
  useEffect(() => {
    if (!status) {
      void loadStatus();
    }
  }, [status, loadStatus]);

  const fetchTaskDetail = useCallback(
    async (taskId: string, explicitRevision?: number) => {
      const reqId = ++detailRequestIdRef.current;
      const capturedRevision = explicitRevision ?? statusRevisionRef.current;
      setDetailLoading(true);
      setDetailError(null);
      try {
        const result = await backgroundTasks.getTask.invoke({ id: taskId });
        if (reqId === detailRequestIdRef.current) {
          setDetailData(result);
          setDetailRevision(capturedRevision);
        }
      } catch (error) {
        if (reqId === detailRequestIdRef.current) {
          setDetailError(getBackendErrorMessage(error) || t('backgroundTasks.detail.loadFailed'));
        }
      } finally {
        if (reqId === detailRequestIdRef.current) {
          setDetailLoading(false);
        }
      }
    },
    [t]
  );

  const formatActionError = useCallback(
    (error: unknown, fallbackKey: string): string => {
      const code = getBackendErrorCode(error);
      if (code === 'BACKGROUND_TASK_ALREADY_RUNNING') {
        return t('backgroundTasks.errors.alreadyRunning');
      }
      if (code === 'BACKGROUND_TASK_ACTION_NOT_BOUND') {
        return t('backgroundTasks.errors.actionNotBound');
      }
      if (code === 'ISOLATED_RUNTIME_FORBIDDEN') {
        return t('backgroundTasks.errors.isolatedForbidden');
      }
      if (code === 'BACKGROUND_TASK_REVISION_CONFLICT' || code === 'REVISION_CONFLICT') {
        return t('backgroundTasks.errors.revisionConflict');
      }
      if (code === 'BACKGROUND_TASK_COMMAND_REQUIRES_LOCAL_CLI') {
        return t('backgroundTasks.errors.commandRequiresLocalCli');
      }
      const msg = getBackendErrorMessage(error);
      return msg || t(fallbackKey);
    },
    [t]
  );

  const executeTaskAction = useCallback(
    async (task: BackgroundTaskStatusItem, action: BackgroundTaskActionName, confirm?: boolean) => {
      const token = `${task.id}:${action}`;
      setBusyKey(token);
      setNotice(null);
      try {
        const res = await backgroundTasks.runAction.invoke(
          confirm ? { id: task.id, action, confirm: true } : { id: task.id, action }
        );
        setPendingConfirm(null);
        let nextStatus: BackgroundTasksStatusResponse | undefined = res?.status;
        if (nextStatus) {
          applyStatus(nextStatus);
        } else {
          nextStatus = await refreshNow('manual');
        }
        if (nextStatus?.revision !== undefined) {
          statusRevisionRef.current = nextStatus.revision;
        }
        if (detailVisible && selectedTask?.id === task.id) {
          void fetchTaskDetail(task.id, nextStatus?.revision);
        }
        const actionLabel = t(getActionLabelKey(action));
        const successText = t('backgroundTasks.actions.actionSuccess', {
          task: toSafeDisplayText(task.name, toSafeDisplayText(task.id, '—')),
          action: actionLabel,
        });
        setNotice({ type: 'success', content: successText });
      } catch (error) {
        if (!confirm) {
          const confirmation = extractBackgroundTaskConfirmationError(error);
          if (confirmation) {
            setPendingConfirm({
              taskId: task.id,
              taskName: toSafeDisplayText(task.name, toSafeDisplayText(task.id, '—')),
              action,
              confirmation,
            });
            return;
          }
        }
        const errText = formatActionError(error, 'backgroundTasks.errors.actionFailed');
        setNotice({ type: 'error', content: errText });
      } finally {
        setBusyKey(null);
      }
    },
    [applyStatus, detailVisible, fetchTaskDetail, formatActionError, refreshNow, selectedTask?.id, t]
  );

  const handleConfirmPendingAction = () => {
    if (!pendingConfirm) return;
    const targetTask =
      status?.tasks.find((item) => item.id === pendingConfirm.taskId) ??
      ({
        id: pendingConfirm.taskId,
        name: pendingConfirm.taskName,
        mode: 'scheduled',
        level: 'YELLOW',
        status: '',
        summary: '',
        lastRunAt: null,
        nextRunAt: null,
        alerts: [],
      } as BackgroundTaskStatusItem);
    void executeTaskAction(targetTask, pendingConfirm.action, true);
  };

  const handleOpenDetail = (task: BackgroundTaskStatusItem) => {
    setSelectedTask(task);
    setDetailData(null);
    setDetailRevision(statusRevisionRef.current);
    setDetailVisible(true);
    void fetchTaskDetail(task.id);
  };

  const handleCloseEditor = () => {
    editorSessionSeqRef.current += 1;
    editorReloadingRef.current = false;
    setEditorReloading(false);
    setEditorVisible(false);
    setEditorConflictError(null);
  };

  const handleOpenCreate = () => {
    editorSessionSeqRef.current += 1;
    editorReloadingRef.current = false;
    setEditorReloading(false);
    setEditorMode('create');
    setEditorEditingTaskId(null);
    setEditorInitialSpec(null);
    setEditorBaseRevision(statusRevisionRef.current);
    setEditorConflictError(null);
    setEditorVisible(true);
  };

  const handleOpenEdit = async (
    task: BackgroundTaskStatusItem,
    existingDetail?: BackgroundTaskDetailResponse | null
  ) => {
    editorSessionSeqRef.current += 1;
    editorReloadingRef.current = false;
    setEditorReloading(false);
    setEditorMode('edit');
    setEditorEditingTaskId(task.id);
    setEditorConflictError(null);
    const capturedRevision = existingDetail?.spec
      ? (detailRevision ?? statusRevisionRef.current)
      : statusRevisionRef.current;
    if (existingDetail?.spec) {
      setEditorInitialSpec(existingDetail.spec);
      setEditorBaseRevision(capturedRevision);
      setEditorVisible(true);
      return;
    }
    setBusyKey(`${task.id}:edit`);
    try {
      const detail = await backgroundTasks.getTask.invoke({ id: task.id });
      setEditorInitialSpec(detail.spec);
      setEditorBaseRevision(capturedRevision);
      setEditorVisible(true);
    } catch (error) {
      const errText = formatActionError(error, 'backgroundTasks.detail.loadFailed');
      setNotice({ type: 'error', content: errText });
    } finally {
      setBusyKey(null);
    }
  };

  const handleEditorReloadLatest = async () => {
    const sessionSeq = editorSessionSeqRef.current;
    editorReloadingRef.current = true;
    setEditorReloading(true);
    try {
      const latestStatus = await backgroundTasks.status.invoke();
      if (editorMode === 'edit' && editorEditingTaskId) {
        const latestDetail = await backgroundTasks.getTask.invoke({ id: editorEditingTaskId });
        if (sessionSeq !== editorSessionSeqRef.current) return;
        applyStatus(latestStatus);
        statusRevisionRef.current = latestStatus.revision;
        setEditorInitialSpec(latestDetail.spec);
        setEditorBaseRevision(latestStatus.revision);
        setEditorReloadSeq((seq) => seq + 1);
        if (detailVisible && selectedTask?.id === editorEditingTaskId) {
          setDetailData(latestDetail);
          setDetailRevision(latestStatus.revision);
        }
      } else {
        if (sessionSeq !== editorSessionSeqRef.current) return;
        applyStatus(latestStatus);
        statusRevisionRef.current = latestStatus.revision;
        setEditorBaseRevision(latestStatus.revision);
      }
      setEditorConflictError(null);
    } catch (error) {
      if (sessionSeq !== editorSessionSeqRef.current) return;
      setEditorConflictError(formatActionError(error, 'backgroundTasks.detail.loadFailed'));
    } finally {
      if (sessionSeq === editorSessionSeqRef.current) {
        editorReloadingRef.current = false;
        setEditorReloading(false);
      }
    }
  };

  const handleEditorSubmit = async (spec: BackgroundTaskSpec) => {
    if (editorReloadingRef.current) {
      return;
    }
    setEditorSubmitting(true);
    setNotice(null);
    setEditorConflictError(null);
    try {
      const expectedRevision = editorBaseRevision;
      const result =
        editorMode === 'create'
          ? await backgroundTasks.createTask.invoke(
              expectedRevision !== undefined ? { spec, expectedRevision } : { spec }
            )
          : await backgroundTasks.updateTask.invoke(
              expectedRevision !== undefined ? { id: spec.id, spec, expectedRevision } : { id: spec.id, spec }
            );
      editorSessionSeqRef.current += 1;
      editorReloadingRef.current = false;
      setEditorReloading(false);
      setEditorVisible(false);
      setEditorConflictError(null);

      let nextStatus: BackgroundTasksStatusResponse | undefined = result?.status;
      if (nextStatus) {
        applyStatus(nextStatus);
      } else {
        nextStatus = await refreshNow('manual');
      }

      const nextRevision =
        nextStatus?.revision !== undefined && result?.revision !== undefined
          ? Math.max(nextStatus.revision, result.revision)
          : (result?.revision ?? nextStatus?.revision ?? statusRevisionRef.current);
      if (nextRevision !== undefined) {
        statusRevisionRef.current = nextRevision;
      }

      const updatedTaskFromStatus = nextStatus?.tasks.find((item) => item.id === spec.id);
      const updatedSpec =
        result?.spec ?? (result?.task && 'probes' in result.task ? (result.task as BackgroundTaskSpec) : undefined);

      if (detailVisible && selectedTask?.id === spec.id) {
        if (updatedTaskFromStatus) {
          setSelectedTask(updatedTaskFromStatus);
        }
        if (nextRevision !== undefined) {
          setDetailRevision(nextRevision);
        }
        if (updatedSpec) {
          setDetailData((prev) =>
            prev
              ? {
                  ...prev,
                  ...updatedTaskFromStatus,
                  name: updatedSpec.name,
                  description: updatedSpec.description,
                  mode: updatedSpec.mode ?? prev.mode,
                  enabled: updatedSpec.enabled ?? prev.enabled,
                  spec: updatedSpec,
                }
              : prev
          );
        }
        void fetchTaskDetail(spec.id, nextRevision);
      }
      const successText =
        editorMode === 'create'
          ? t('backgroundTasks.editor.createSuccess', { name: spec.name })
          : t('backgroundTasks.editor.updateSuccess', { name: spec.name });
      setNotice({ type: 'success', content: successText });
    } catch (error) {
      const errText = formatActionError(error, 'backgroundTasks.editor.saveFailed');
      if (isRevisionConflictError(error)) {
        // Keep the modal open with the user's current draft intact and surface a controlled conflict Alert.
        setEditorConflictError(errText);
        return;
      }
      throw new Error(errText, { cause: error });
    } finally {
      setEditorSubmitting(false);
    }
  };

  const handleConfirmDelete = async () => {
    if (!pendingDelete) return;
    setMutationBusy(true);
    setNotice(null);
    try {
      const expectedRevision = status?.revision;
      const result = await backgroundTasks.deleteTask.invoke(
        expectedRevision !== undefined ? { id: pendingDelete.id, expectedRevision } : { id: pendingDelete.id }
      );
      const deletedName = pendingDelete.name;
      if (detailVisible && selectedTask?.id === pendingDelete.id) {
        setDetailVisible(false);
        setSelectedTask(null);
        setDetailData(null);
      }
      setPendingDelete(null);
      if (result?.status) {
        applyStatus(result.status);
      } else {
        await refreshNow('manual');
      }
      const successText = t('backgroundTasks.deleteModal.success', { name: deletedName });
      setNotice({ type: 'success', content: successText });
    } catch (error) {
      const errText = formatActionError(error, 'backgroundTasks.deleteModal.failed');
      setNotice({ type: 'error', content: errText });
    } finally {
      setMutationBusy(false);
    }
  };

  const handleConfirmResetSeed = async () => {
    setMutationBusy(true);
    setNotice(null);
    try {
      const expectedRevision = status?.revision;
      const result = await backgroundTasks.resetSeed.invoke(expectedRevision !== undefined ? { expectedRevision } : {});
      setResetSeedVisible(false);
      if (result?.status) {
        applyStatus(result.status);
      } else {
        await refreshNow('manual');
      }
      const successText = t('backgroundTasks.resetSeedModal.success');
      setNotice({ type: 'success', content: successText });
    } catch (error) {
      const errText = formatActionError(error, 'backgroundTasks.resetSeedModal.failed');
      setNotice({ type: 'error', content: errText });
    } finally {
      setMutationBusy(false);
    }
  };

  const handleTroubleshoot = (prefillPrompt: string) => {
    setDetailVisible(false);
    void navigate('/guid', {
      state: {
        prefillPrompt,
        focusPrefill: true,
      },
    });
  };

  const overallLevel = status?.overallLevel ?? summary?.overallLevel ?? 'INACTIVE';
  const counts = status?.counts ?? summary?.counts ?? { total: 0, green: 0, yellow: 0, red: 0, inactive: 0 };
  const rawGeneratedAt = status?.generatedAt ?? summary?.generatedAt ?? null;
  const generatedAt = typeof rawGeneratedAt === 'string' && rawGeneratedAt.trim() ? rawGeneratedAt.trim() : null;

  const sortedTasks = useMemo(() => {
    const items = Array.isArray(status?.tasks) ? status.tasks : [];
    const filtered = levelFilter === 'ALL' ? items : items.filter((item) => item.level === levelFilter);
    return filtered.toSorted((a, b) => getLevelSeverityOrder(a.level) - getLevelSeverityOrder(b.level));
  }, [status?.tasks, levelFilter]);

  const sortedTaskItems = useMemo(() => {
    const seenKeys = new Set<string>();
    return sortedTasks.map((task, idx) => {
      const taskId = toSafeDisplayText(task.id, `task-${idx}`);
      let cardKey = taskId;
      if (seenKeys.has(cardKey)) {
        cardKey = `${taskId}-${idx}`;
        let suffix = 1;
        while (seenKeys.has(cardKey)) {
          cardKey = `${taskId}-${idx}-${suffix++}`;
        }
      }
      seenKeys.add(cardKey);
      return { task, taskId, cardKey };
    });
  }, [sortedTasks]);

  const filterChips: Array<{ key: LevelFilter; label: string; count: number; accentClass?: string }> = [
    { key: 'ALL', label: t('backgroundTasks.filters.all'), count: counts.total },
    {
      key: 'RED',
      label: t('backgroundTasks.levels.red'),
      count: counts.red,
      accentClass: counts.red > 0 ? 'text-[rgb(var(--danger-6))]' : undefined,
    },
    {
      key: 'YELLOW',
      label: t('backgroundTasks.levels.yellow'),
      count: counts.yellow,
      accentClass: counts.yellow > 0 ? 'text-[rgb(var(--warning-6))]' : undefined,
    },
    {
      key: 'GREEN',
      label: t('backgroundTasks.levels.green'),
      count: counts.green,
      accentClass: 'text-[rgb(var(--success-6))]',
    },
    { key: 'INACTIVE', label: t('backgroundTasks.levels.inactive'), count: counts.inactive },
  ];

  return (
    <div className='w-full h-full min-h-0 box-border bg-1 flex flex-col overflow-hidden'>
      {/* Header */}
      <div
        className={classNames(
          'shrink-0 bg-1',
          isMobile ? 'px-16px pt-14px pb-12px' : 'px-12px pt-14px pb-14px md:px-40px md:pt-32px md:pb-16px'
        )}
      >
        <div className='mx-auto w-full max-w-920px box-border'>
          <SettingsPageHeader
            sticky={false}
            data-testid='background-tasks-header'
            title={t('backgroundTasks.title')}
            description={t('backgroundTasks.description')}
            actions={
              <>
                <Button size='small' data-testid='bg-tasks-reset-seed-btn' onClick={() => setResetSeedVisible(true)}>
                  {t('backgroundTasks.resetSeed')}
                </Button>
                <Button
                  size='small'
                  type='primary'
                  icon={<Plus theme='outline' size='14' />}
                  data-testid='bg-tasks-create-btn'
                  onClick={handleOpenCreate}
                >
                  {t('backgroundTasks.addTask')}
                </Button>
              </>
            }
          />
        </div>
      </div>

      {/* Main scrollable body */}
      <div
        className={classNames(
          'min-h-0 flex-1 overflow-y-auto overscroll-contain',
          isMobile ? 'px-16px pb-16px' : 'px-12px pb-24px md:px-40px md:pb-32px'
        )}
      >
        <div className='mx-auto flex w-full max-w-920px box-border flex-col gap-14px'>
          {/* Overview banner */}
          <div
            data-testid='bg-tasks-overview'
            className='rounded-14px border border-solid border-[var(--color-border-2)] bg-fill-1 p-14px sm:p-16px flex flex-col gap-12px'
          >
            <div className='flex flex-wrap items-center justify-between gap-10px'>
              <div className='flex flex-wrap items-center gap-10px'>
                <span className='text-13px font-600 text-t-secondary'>{t('backgroundTasks.overallStatus')}</span>
                <Tag data-testid='bg-tasks-overall-tag' size='medium' color={getLevelTagColor(overallLevel)}>
                  {t(getLevelLabelKey(overallLevel))}
                </Tag>
                {summary?.stale && (
                  <Tag size='small' color='orange'>
                    {t('backgroundTasks.stale')}
                  </Tag>
                )}
              </div>
              <div className='flex flex-wrap items-center gap-10px text-12px text-t-secondary'>
                {generatedAt && (
                  <time dateTime={generatedAt}>
                    {t('backgroundTasks.lastUpdated', { time: formatIsoDateTime(generatedAt, dateFormat) })}
                  </time>
                )}
                <div className='flex items-center gap-6px'>
                  <span id='bg-tasks-auto-refresh-label'>{t('backgroundTasks.autoRefresh')}</span>
                  <AionSelect
                    aria-labelledby='bg-tasks-auto-refresh-label'
                    size='small'
                    className='w-120px'
                    value={intervalMinutes}
                    onChange={setIntervalMinutes}
                    options={BACKGROUND_TASKS_REFRESH_INTERVALS.map((minutes) => ({
                      value: minutes,
                      label:
                        minutes === 0
                          ? t('backgroundTasks.autoRefreshOff')
                          : t('backgroundTasks.everyMinutes', { minutes }),
                    }))}
                  />
                </div>
                <Button
                  size='small'
                  icon={<Refresh theme='outline' size='14' />}
                  data-testid='bg-tasks-refresh-btn'
                  loading={loading}
                  disabled={loading}
                  onClick={() => {
                    setNotice(null);
                    void refreshNow('manual');
                  }}
                >
                  {loading ? t('backgroundTasks.refreshing') : t('common.refresh')}
                </Button>
              </div>
            </div>

            {/* 4-state counts & filter chips */}
            <div className='flex flex-wrap items-center gap-8px'>
              {filterChips.map((chip) => {
                const active = levelFilter === chip.key;
                return (
                  <button
                    key={chip.key}
                    type='button'
                    data-testid={`bg-tasks-filter-${chip.key.toLowerCase()}`}
                    aria-pressed={active}
                    onClick={() => setLevelFilter(chip.key)}
                    className={classNames(
                      'inline-flex items-center gap-6px px-10px py-5px rounded-8px border border-solid text-12px cursor-pointer transition-colors',
                      active
                        ? 'border-[rgb(var(--primary-6))] bg-[rgba(var(--primary-6),0.1)] text-t-primary font-600'
                        : 'border-[var(--color-border-2)] bg-1 text-t-secondary hover:bg-fill-2'
                    )}
                  >
                    <span>{chip.label}</span>
                    <span className={classNames('font-600', chip.accentClass ?? 'text-t-primary')}>{chip.count}</span>
                  </button>
                );
              })}
            </div>
          </div>

          {failed && (
            <Alert
              type='warning'
              showIcon
              content={
                status ? t('backgroundTasks.errors.refreshFailedCached') : t('backgroundTasks.errors.loadFailed')
              }
            />
          )}

          {notice && (
            <Alert type={notice.type} showIcon closable content={notice.content} onClose={() => setNotice(null)} />
          )}

          {/* Task list */}
          {loading && !status ? (
            <div className='flex min-h-220px items-center justify-center rounded-14px border border-dashed border-[var(--color-border-2)] bg-fill-1'>
              <Spin tip={t('backgroundTasks.loading')} />
            </div>
          ) : sortedTasks.length === 0 ? (
            <div className='flex min-h-220px items-center justify-center rounded-14px border border-dashed border-[var(--color-border-2)] bg-fill-1'>
              <Empty
                description={
                  (status?.tasks.length ?? 0) === 0
                    ? t('backgroundTasks.emptyTasks')
                    : t('backgroundTasks.emptyFiltered')
                }
              />
            </div>
          ) : (
            <div className='flex flex-col gap-12px'>
              {sortedTaskItems.map(({ task, taskId, cardKey }) => {
                const taskName = toSafeDisplayText(task.name, '—');
                const taskStatus = toSafeDisplayText(task.status);
                const taskDescription = toSafeDisplayText(task.description);
                const taskSummary = toSafeDisplayText(task.summary, '—');
                const alerts = (Array.isArray(task.alerts) ? task.alerts : []).map(formatAlertText).filter(Boolean);
                const boundActions = hasAnyBoundAction(task);
                const runNowDesc = task.actions?.runNow;
                const pauseDesc = task.actions?.pause;
                const resumeDesc = task.actions?.resume;
                const canRunNow = isActionAvailable(runNowDesc);
                const canPause = isActionAvailable(pauseDesc);
                const canResume = isActionAvailable(resumeDesc);

                return (
                  <article
                    key={cardKey}
                    data-testid={`bg-task-card-${taskId}`}
                    className={classNames(
                      'rounded-14px border border-solid bg-1 p-14px sm:p-16px flex flex-col gap-10px transition-colors',
                      task.level === 'RED'
                        ? 'border-[rgba(var(--danger-6),0.45)]'
                        : task.level === 'YELLOW'
                          ? 'border-[rgba(var(--warning-6),0.45)]'
                          : 'border-[var(--color-border-2)]'
                    )}
                  >
                    {/* Card top row */}
                    <div className='flex flex-wrap items-start justify-between gap-10px'>
                      <div className='flex items-center gap-8px min-w-0 flex-1'>
                        <span
                          aria-hidden='true'
                          className={classNames('size-10px rounded-999px shrink-0', getLevelDotClass(task.level))}
                        />
                        <h2 className='m-0 text-15px font-600 text-t-primary truncate'>{taskName}</h2>
                        <Tag size='small' color={getLevelTagColor(task.level)}>
                          {t(getLevelLabelKey(task.level))}
                        </Tag>
                        <Tag size='small'>{t(getModeLabelKey(task.mode))}</Tag>
                        {taskStatus && <span className='text-12px text-t-secondary truncate'>{taskStatus}</span>}
                      </div>
                      <code className='text-11px text-t-tertiary shrink-0'>{taskId}</code>
                    </div>

                    {/* Description & summary */}
                    {taskDescription && <p className='m-0 text-12px text-t-secondary'>{taskDescription}</p>}
                    <div className='text-13px text-t-primary leading-20px'>{taskSummary}</div>

                    {/* Run timestamps */}
                    <div className='flex flex-wrap items-center gap-x-20px gap-y-4px text-12px text-t-secondary'>
                      <span>
                        {t('backgroundTasks.lastRun')}:{' '}
                        <strong className='font-500 text-t-primary'>
                          {formatIsoDateTime(task.lastRunAt, dateFormat)}
                        </strong>
                      </span>
                      <span>
                        {t('backgroundTasks.nextRun')}:{' '}
                        <strong className='font-500 text-t-primary'>
                          {formatIsoDateTime(task.nextRunAt, dateFormat)}
                        </strong>
                      </span>
                    </div>

                    {/* Alerts */}
                    {alerts.length > 0 && (
                      <div
                        data-testid={`bg-task-alerts-${taskId}`}
                        className={classNames(
                          'rounded-8px px-10px py-8px flex flex-col gap-4px text-12px leading-18px',
                          task.level === 'RED'
                            ? 'bg-[rgba(var(--danger-6),0.08)] text-[rgb(var(--danger-6))]'
                            : 'bg-[rgba(var(--warning-6),0.1)] text-[rgb(var(--warning-6))]'
                        )}
                      >
                        {alerts.map((alertText, aIdx) => (
                          <div key={`${aIdx}-${alertText.slice(0, 20)}`} className='flex items-start gap-6px'>
                            <Attention theme='outline' size='14' className='shrink-0 mt-2px' />
                            <span className='break-words'>{alertText}</span>
                          </div>
                        ))}
                      </div>
                    )}

                    {/* Action footer */}
                    <div className='flex flex-wrap items-center justify-between gap-8px pt-6px border-t border-solid border-[var(--color-border-2)] border-x-0 border-b-0'>
                      <div className='flex flex-wrap items-center gap-8px'>
                        {boundActions ? (
                          <>
                            {canRunNow && (
                              <Button
                                size='small'
                                type='secondary'
                                data-testid={`bg-task-action-${taskId}-run_now`}
                                loading={busyKey === `${task.id}:run_now`}
                                disabled={Boolean(busyKey)}
                                onClick={() => void executeTaskAction(task, 'run_now')}
                              >
                                {t('backgroundTasks.actions.runNow')}
                              </Button>
                            )}
                            {canPause && (
                              <Button
                                size='small'
                                data-testid={`bg-task-action-${taskId}-pause`}
                                loading={busyKey === `${task.id}:pause`}
                                disabled={Boolean(busyKey)}
                                onClick={() => void executeTaskAction(task, 'pause')}
                              >
                                {t('backgroundTasks.actions.pause')}
                              </Button>
                            )}
                            {canResume && (
                              <Button
                                size='small'
                                data-testid={`bg-task-action-${taskId}-resume`}
                                loading={busyKey === `${task.id}:resume`}
                                disabled={Boolean(busyKey)}
                                onClick={() => void executeTaskAction(task, 'resume')}
                              >
                                {t('backgroundTasks.actions.resume')}
                              </Button>
                            )}
                          </>
                        ) : (
                          <Tooltip content={t('backgroundTasks.readOnlyTooltip')}>
                            <span
                              data-testid={`bg-task-readonly-${taskId}`}
                              className='inline-flex items-center px-8px py-3px rounded-6px bg-fill-2 text-12px text-t-secondary'
                            >
                              {task.mode === 'on_demand'
                                ? t('backgroundTasks.readOnlyOnDemand')
                                : t('backgroundTasks.readOnlyMonitor')}
                            </span>
                          </Tooltip>
                        )}
                      </div>

                      <div className='flex flex-wrap items-center gap-6px'>
                        <Button
                          size='small'
                          type='text'
                          data-testid={`bg-task-detail-btn-${taskId}`}
                          onClick={() => handleOpenDetail(task)}
                        >
                          {t('backgroundTasks.actions.detailAndTroubleshoot')}
                        </Button>
                        <Button
                          size='small'
                          type='text'
                          icon={<Edit theme='outline' size='14' />}
                          data-testid={`bg-task-edit-btn-${taskId}`}
                          loading={busyKey === `${task.id}:edit`}
                          onClick={() => void handleOpenEdit(task)}
                        >
                          {t('backgroundTasks.actions.edit')}
                        </Button>
                        <Button
                          size='small'
                          type='text'
                          status='danger'
                          icon={<Delete theme='outline' size='14' />}
                          data-testid={`bg-task-delete-btn-${taskId}`}
                          onClick={() => setPendingDelete(task)}
                        >
                          {t('common.delete')}
                        </Button>
                      </div>
                    </div>
                  </article>
                );
              })}
            </div>
          )}
        </div>
      </div>

      {/* 428 confirmation modal */}
      <BackgroundTaskConfirmModal
        pending={pendingConfirm}
        loading={Boolean(pendingConfirm && busyKey === `${pendingConfirm.taskId}:${pendingConfirm.action}`)}
        onConfirm={handleConfirmPendingAction}
        onCancel={() => setPendingConfirm(null)}
      />

      {/* Detail & troubleshooting drawer */}
      <BackgroundTaskDetailDrawer
        visible={detailVisible}
        task={selectedTask}
        detail={detailData}
        loading={detailLoading}
        error={detailError}
        dateFormat={dateFormat}
        onClose={() => setDetailVisible(false)}
        onReload={() => {
          if (selectedTask) void fetchTaskDetail(selectedTask.id);
        }}
        onEdit={(task, detail) => void handleOpenEdit(task, detail)}
        onTroubleshoot={handleTroubleshoot}
      />

      {/* Create / edit task modal — mount on demand to keep initial monitor render lightweight */}
      {editorVisible && (
        <BackgroundTaskEditorModal
          visible={editorVisible}
          mode={editorMode}
          initialSpec={editorInitialSpec}
          reloadSeq={editorReloadSeq}
          submitting={editorSubmitting}
          conflictError={editorConflictError}
          reloading={editorReloading}
          onReloadLatest={handleEditorReloadLatest}
          onSubmit={handleEditorSubmit}
          onCancel={handleCloseEditor}
        />
      )}

      {/* Delete task confirmation modal */}
      <Modal
        visible={Boolean(pendingDelete)}
        unmountOnExit
        title={t('backgroundTasks.deleteModal.title')}
        okText={t('common.delete')}
        okButtonProps={{ status: 'danger' }}
        cancelText={t('common.cancel')}
        confirmLoading={mutationBusy}
        onOk={() => void handleConfirmDelete()}
        onCancel={() => setPendingDelete(null)}
      >
        {pendingDelete && (
          <p className='m-0 text-13px text-t-secondary leading-20px'>
            {t('backgroundTasks.deleteModal.content', {
              name: toSafeDisplayText(pendingDelete.name, '—'),
              id: toSafeDisplayText(pendingDelete.id, '—'),
            })}
          </p>
        )}
      </Modal>

      {/* Reset seed confirmation modal */}
      <Modal
        visible={resetSeedVisible}
        unmountOnExit
        title={t('backgroundTasks.resetSeedModal.title')}
        okText={t('backgroundTasks.resetSeed')}
        cancelText={t('common.cancel')}
        confirmLoading={mutationBusy}
        onOk={() => void handleConfirmResetSeed()}
        onCancel={() => setResetSeedVisible(false)}
      >
        <p className='m-0 text-13px text-t-secondary leading-20px'>{t('backgroundTasks.resetSeedModal.content')}</p>
      </Modal>
    </div>
  );
};

export default function BackgroundTasksPage() {
  const shared = useOptionalBackgroundTasksState();
  if (!shared) {
    return (
      <BackgroundTasksStateProvider>
        <BackgroundTasksPageContent />
      </BackgroundTasksStateProvider>
    );
  }
  return <BackgroundTasksPageContent />;
}
