/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { useEffect, useState } from 'react';
import { Alert, Button, Input, InputNumber, Modal, Radio, Select, Switch } from '@arco-design/web-react';
import { useTranslation } from 'react-i18next';
import type {
  BackgroundTaskActionSpec,
  BackgroundTaskHealthLevel,
  BackgroundTaskMode,
  BackgroundTaskProbeSpec,
  BackgroundTaskSpec,
  BackgroundTaskSpecActions,
} from '@/common/types/backgroundTasks';
import { getDefaultTaskSpecTemplate, parseAndValidateTaskSpecJson } from './backgroundTaskUtils';

type EditorMode = 'form' | 'json';
type ProbeKind = BackgroundTaskProbeSpec['kind'];
type ActionBindKind = 'none' | BackgroundTaskActionSpec['kind'];
type ActionKey = 'runNow' | 'pause' | 'resume';

type ActionFormItem = {
  kind: ActionBindKind;
  tasksText: string;
  folder: string;
  namePrefix: string;
  missingLevel?: BackgroundTaskHealthLevel;
  jobId: string;
  nameContains: string;
  program: string;
  argsText: string;
  cwd: string;
  timeoutMs?: number;
  confirmWarning: string;
  originalSpec?: BackgroundTaskActionSpec;
  dirty: boolean;
};

type FormDraft = {
  id: string;
  name: string;
  description: string;
  mode: BackgroundTaskMode;
  enabled: boolean;
  probeKind: ProbeKind;
  // report_select
  reportSource: string;
  reportSelectId: string;
  // scheduled_task
  scheduledTasksText: string;
  scheduledFolder: string;
  scheduledNamePrefix: string;
  scheduledMissingLevel?: BackgroundTaskHealthLevel;
  // aionui_cron
  cronJobId: string;
  cronNameContains: string;
  // command
  commandProgram: string;
  commandArgsText: string;
  commandCwd: string;
  commandTimeoutMs?: number;
  // file_freshness
  filePath: string;
  fileMaxAgeMinutes: number;
  fileMissingLevel?: BackgroundTaskHealthLevel;
  // preserved original probe/actions so metadata-only edits stay byte-identical
  originalPrimaryProbe?: BackgroundTaskProbeSpec;
  primaryProbeDirty: boolean;
  // preserved additional probes when editing multi-probe specs in form mode
  extraProbes: BackgroundTaskProbeSpec[];
  actions: Record<ActionKey, ActionFormItem>;
};

function cloneSpecValue<T>(value: T): T {
  return JSON.parse(JSON.stringify(value)) as T;
}

function emptyActionForm(): ActionFormItem {
  return {
    kind: 'none',
    tasksText: '',
    folder: '',
    namePrefix: '',
    missingLevel: undefined,
    jobId: '',
    nameContains: '',
    program: '',
    argsText: '',
    cwd: '',
    timeoutMs: undefined,
    confirmWarning: '',
    originalSpec: undefined,
    dirty: false,
  };
}

function actionSpecToForm(spec: BackgroundTaskActionSpec | null | undefined): ActionFormItem {
  if (!spec) return emptyActionForm();
  const originalSpec = cloneSpecValue(spec);
  if (spec.kind === 'scheduled_task') {
    const tasks = spec.tasks ?? (spec.task ? [spec.task] : []);
    return {
      ...emptyActionForm(),
      kind: 'scheduled_task',
      tasksText: tasks.join('\n'),
      folder: spec.folder ?? '',
      namePrefix: spec.namePrefix ?? '',
      missingLevel: spec.missingLevel,
      confirmWarning: spec.confirmWarning ?? '',
      originalSpec,
      dirty: false,
    };
  }
  if (spec.kind === 'aionui_cron') {
    return {
      ...emptyActionForm(),
      kind: 'aionui_cron',
      jobId: spec.jobId ?? '',
      nameContains: spec.nameContains ?? '',
      confirmWarning: spec.confirmWarning ?? '',
      originalSpec,
      dirty: false,
    };
  }
  return {
    ...emptyActionForm(),
    kind: 'command',
    program: spec.program ?? '',
    argsText: (spec.args ?? []).join('\n'),
    cwd: spec.cwd ?? '',
    timeoutMs: typeof spec.timeoutMs === 'number' && Number.isFinite(spec.timeoutMs) ? spec.timeoutMs : undefined,
    confirmWarning: spec.confirmWarning ?? '',
    originalSpec,
    dirty: false,
  };
}

function formToActionSpec(item: ActionFormItem): BackgroundTaskActionSpec | undefined {
  if (!item.dirty) {
    return item.originalSpec ? cloneSpecValue(item.originalSpec) : undefined;
  }
  const confirmWarning = item.confirmWarning.trim() || undefined;
  if (item.kind === 'none') return undefined;
  if (item.kind === 'scheduled_task') {
    const tasks = splitLines(item.tasksText);
    return {
      kind: 'scheduled_task',
      ...(tasks.length > 0 ? { tasks } : {}),
      ...(item.folder.trim() ? { folder: item.folder.trim() } : {}),
      ...(item.namePrefix.trim() ? { namePrefix: item.namePrefix.trim() } : {}),
      ...(item.missingLevel ? { missingLevel: item.missingLevel } : {}),
      ...(confirmWarning ? { confirmWarning } : {}),
    };
  }
  if (item.kind === 'aionui_cron') {
    return {
      kind: 'aionui_cron',
      ...(item.jobId.trim() ? { jobId: item.jobId.trim() } : {}),
      ...(item.nameContains.trim() ? { nameContains: item.nameContains.trim() } : {}),
      ...(confirmWarning ? { confirmWarning } : {}),
    };
  }
  return {
    kind: 'command',
    program: item.program.trim(),
    args: splitLines(item.argsText),
    ...(item.cwd.trim() ? { cwd: item.cwd.trim() } : {}),
    ...(typeof item.timeoutMs === 'number' && Number.isFinite(item.timeoutMs) && item.timeoutMs > 0
      ? { timeoutMs: item.timeoutMs }
      : {}),
    ...(confirmWarning ? { confirmWarning } : {}),
  };
}

function splitLines(text: string): string[] {
  return text
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);
}

export function specToFormDraft(spec: BackgroundTaskSpec): FormDraft {
  const firstProbe = spec.probes[0];
  const base: FormDraft = {
    id: spec.id,
    name: spec.name,
    description: spec.description ?? '',
    mode: spec.mode ?? 'scheduled',
    enabled: spec.enabled ?? true,
    probeKind: firstProbe?.kind ?? 'scheduled_task',
    reportSource: '',
    reportSelectId: '',
    scheduledTasksText: '',
    scheduledFolder: '',
    scheduledNamePrefix: '',
    scheduledMissingLevel: undefined,
    cronJobId: '',
    cronNameContains: '',
    commandProgram: '',
    commandArgsText: '',
    commandCwd: '',
    commandTimeoutMs: undefined,
    filePath: '',
    fileMaxAgeMinutes: 60,
    fileMissingLevel: undefined,
    originalPrimaryProbe: firstProbe ? cloneSpecValue(firstProbe) : undefined,
    primaryProbeDirty: false,
    extraProbes: cloneSpecValue(spec.probes.slice(1)),
    actions: {
      runNow: actionSpecToForm(spec.actions?.runNow),
      pause: actionSpecToForm(spec.actions?.pause),
      resume: actionSpecToForm(spec.actions?.resume),
    },
  };

  if (firstProbe) {
    switch (firstProbe.kind) {
      case 'report_select':
        base.reportSource = firstProbe.source;
        base.reportSelectId = firstProbe.selectId;
        break;
      case 'scheduled_task':
        base.scheduledTasksText = (firstProbe.tasks ?? []).join('\n');
        base.scheduledFolder = firstProbe.folder ?? '';
        base.scheduledNamePrefix = firstProbe.namePrefix ?? '';
        base.scheduledMissingLevel = firstProbe.missingLevel;
        break;
      case 'aionui_cron':
        base.cronJobId = firstProbe.jobId ?? '';
        base.cronNameContains = firstProbe.nameContains ?? '';
        break;
      case 'command':
        base.commandProgram = firstProbe.program;
        base.commandArgsText = (firstProbe.args ?? []).join('\n');
        base.commandCwd = firstProbe.cwd ?? '';
        base.commandTimeoutMs =
          typeof firstProbe.timeoutMs === 'number' && Number.isFinite(firstProbe.timeoutMs)
            ? firstProbe.timeoutMs
            : undefined;
        break;
      case 'file_freshness':
        base.filePath = firstProbe.path;
        base.fileMaxAgeMinutes = firstProbe.maxAgeMinutes;
        base.fileMissingLevel = firstProbe.missingLevel;
        break;
    }
  }
  return base;
}

export function formDraftToSpec(draft: FormDraft): BackgroundTaskSpec {
  let primaryProbe: BackgroundTaskProbeSpec;
  if (!draft.primaryProbeDirty && draft.originalPrimaryProbe) {
    primaryProbe = cloneSpecValue(draft.originalPrimaryProbe);
  } else {
    switch (draft.probeKind) {
      case 'report_select':
        primaryProbe = {
          kind: 'report_select',
          source: draft.reportSource.trim(),
          selectId: draft.reportSelectId.trim(),
        };
        break;
      case 'scheduled_task': {
        const tasks = splitLines(draft.scheduledTasksText);
        primaryProbe = {
          kind: 'scheduled_task',
          ...(tasks.length > 0 ? { tasks } : {}),
          ...(draft.scheduledFolder.trim() ? { folder: draft.scheduledFolder.trim() } : {}),
          ...(draft.scheduledNamePrefix.trim() ? { namePrefix: draft.scheduledNamePrefix.trim() } : {}),
          ...(draft.scheduledMissingLevel ? { missingLevel: draft.scheduledMissingLevel } : {}),
        };
        break;
      }
      case 'aionui_cron':
        primaryProbe = {
          kind: 'aionui_cron',
          ...(draft.cronJobId.trim() ? { jobId: draft.cronJobId.trim() } : {}),
          ...(draft.cronNameContains.trim() ? { nameContains: draft.cronNameContains.trim() } : {}),
        };
        break;
      case 'file_freshness':
        primaryProbe = {
          kind: 'file_freshness',
          path: draft.filePath.trim(),
          maxAgeMinutes: Number.isFinite(draft.fileMaxAgeMinutes) ? Math.max(1, draft.fileMaxAgeMinutes) : 60,
          ...(draft.fileMissingLevel ? { missingLevel: draft.fileMissingLevel } : {}),
        };
        break;
      case 'command':
      default:
        primaryProbe = {
          kind: 'command',
          program: draft.commandProgram.trim(),
          args: splitLines(draft.commandArgsText),
          ...(draft.commandCwd.trim() ? { cwd: draft.commandCwd.trim() } : {}),
          ...(typeof draft.commandTimeoutMs === 'number' &&
          Number.isFinite(draft.commandTimeoutMs) &&
          draft.commandTimeoutMs > 0
            ? { timeoutMs: draft.commandTimeoutMs }
            : {}),
        };
        break;
    }
  }

  const actions: BackgroundTaskSpecActions = {};
  const runNow = formToActionSpec(draft.actions.runNow);
  const pause = formToActionSpec(draft.actions.pause);
  const resume = formToActionSpec(draft.actions.resume);
  if (runNow) actions.runNow = runNow;
  if (pause) actions.pause = pause;
  if (resume) actions.resume = resume;

  return {
    id: draft.id.trim(),
    name: draft.name.trim(),
    ...(draft.description.trim() ? { description: draft.description.trim() } : {}),
    enabled: draft.enabled,
    mode: draft.mode,
    probes: [primaryProbe, ...cloneSpecValue(draft.extraProbes)],
    actions,
  };
}

type BackgroundTaskEditorModalProps = {
  visible: boolean;
  mode: 'create' | 'edit';
  initialSpec: BackgroundTaskSpec | null;
  reloadSeq?: number;
  submitting: boolean;
  conflictError?: string | null;
  reloading?: boolean;
  onReloadLatest?: () => Promise<void> | void;
  onSubmit: (spec: BackgroundTaskSpec) => Promise<void>;
  onCancel: () => void;
};

const BackgroundTaskEditorModal: React.FC<BackgroundTaskEditorModalProps> = ({
  visible,
  mode,
  initialSpec,
  reloadSeq = 0,
  submitting,
  conflictError = null,
  reloading = false,
  onReloadLatest,
  onSubmit,
  onCancel,
}) => {
  const { t } = useTranslation();
  const [editorMode, setEditorMode] = useState<EditorMode>('form');
  const [draft, setDraft] = useState<FormDraft>(() => specToFormDraft(getDefaultTaskSpecTemplate()));
  const [jsonText, setJsonText] = useState('');
  const [validationError, setValidationError] = useState<string | null>(null);

  useEffect(() => {
    if (!visible) return;
    const baseSpec = initialSpec ?? getDefaultTaskSpecTemplate();
    setDraft(specToFormDraft(baseSpec));
    setJsonText(JSON.stringify(baseSpec, null, 2));
    setEditorMode('form');
    setValidationError(null);
  }, [visible, initialSpec, reloadSeq]);

  const mapValidationError = (code: string): string => {
    switch (code) {
      case 'INVALID_JSON':
        return t('backgroundTasks.editor.errors.invalidJson');
      case 'INVALID_OBJECT':
        return t('backgroundTasks.editor.errors.invalidObject');
      case 'MISSING_ID':
        return t('backgroundTasks.editor.errors.missingId');
      case 'MISSING_NAME':
        return t('backgroundTasks.editor.errors.missingName');
      case 'MISSING_PROBES':
        return t('backgroundTasks.editor.errors.missingProbes');
      default:
        return t('backgroundTasks.editor.errors.invalidJson');
    }
  };

  const handleModeSwitch = (nextMode: EditorMode) => {
    setValidationError(null);
    if (nextMode === 'json') {
      const nextSpec = formDraftToSpec(draft);
      setJsonText(JSON.stringify(nextSpec, null, 2));
      setEditorMode('json');
      return;
    }
    const parsed = parseAndValidateTaskSpecJson(jsonText);
    if (!parsed.spec) {
      setValidationError(mapValidationError(parsed.errorCode ?? 'INVALID_JSON'));
      return;
    }
    setDraft(specToFormDraft(parsed.spec));
    setEditorMode('form');
  };

  const updatePrimaryProbeDraft = (patch: Partial<FormDraft>) => {
    setDraft((prev) => ({
      ...prev,
      ...patch,
      primaryProbeDirty: true,
    }));
  };

  const updateActionDraft = (key: ActionKey, patch: Partial<ActionFormItem>) => {
    setDraft((prev) => ({
      ...prev,
      actions: {
        ...prev.actions,
        [key]: {
          ...prev.actions[key],
          ...patch,
          dirty: true,
        },
      },
    }));
  };

  const validateFormSpec = (spec: BackgroundTaskSpec): string | null => {
    if (!spec.id) return t('backgroundTasks.editor.errors.missingId');
    if (!spec.name) return t('backgroundTasks.editor.errors.missingName');
    const first = spec.probes[0];
    if (!first) return t('backgroundTasks.editor.errors.missingProbes');
    if (first.kind === 'command' && !first.program) {
      return t('backgroundTasks.editor.errors.missingProgram');
    }
    if (first.kind === 'file_freshness' && !first.path) {
      return t('backgroundTasks.editor.errors.missingFilePath');
    }
    if (first.kind === 'report_select' && (!first.source || !first.selectId)) {
      return t('backgroundTasks.editor.errors.missingReportSelect');
    }
    if (first.kind === 'scheduled_task' && !first.tasks?.length && !first.folder && !first.namePrefix) {
      return t('backgroundTasks.editor.errors.missingScheduledTarget');
    }
    if (first.kind === 'aionui_cron' && !first.jobId && !first.nameContains) {
      return t('backgroundTasks.editor.errors.missingCronTarget');
    }
    for (const key of ['runNow', 'pause', 'resume'] as const) {
      const action = spec.actions[key];
      if (action?.kind === 'command' && !action.program) {
        return t('backgroundTasks.editor.errors.missingActionProgram');
      }
    }
    return null;
  };

  const handleConfirm = async () => {
    if (submitting || reloading) return;
    setValidationError(null);
    let finalSpec: BackgroundTaskSpec;
    if (editorMode === 'json') {
      const parsed = parseAndValidateTaskSpecJson(jsonText);
      if (!parsed.spec) {
        setValidationError(mapValidationError(parsed.errorCode ?? 'INVALID_JSON'));
        return;
      }
      if (mode === 'edit' && initialSpec) {
        parsed.spec.id = initialSpec.id;
      }
      finalSpec = parsed.spec;
    } else {
      finalSpec = formDraftToSpec(draft);
      if (mode === 'edit' && initialSpec) {
        finalSpec.id = initialSpec.id;
      }
      const err = validateFormSpec(finalSpec);
      if (err) {
        setValidationError(err);
        return;
      }
    }

    try {
      await onSubmit(finalSpec);
    } catch (error) {
      setValidationError(error instanceof Error ? error.message : String(error));
    }
  };

  const handleFormatJson = () => {
    try {
      const parsed = JSON.parse(jsonText);
      setJsonText(JSON.stringify(parsed, null, 2));
      setValidationError(null);
    } catch {
      setValidationError(t('backgroundTasks.editor.errors.invalidJson'));
    }
  };

  const hasExistingCommandProbe = mode === 'edit' && initialSpec?.probes[0]?.kind === 'command';
  const existingCommandActions = {
    runNow: mode === 'edit' && initialSpec?.actions?.runNow?.kind === 'command',
    pause: mode === 'edit' && initialSpec?.actions?.pause?.kind === 'command',
    resume: mode === 'edit' && initialSpec?.actions?.resume?.kind === 'command',
  };

  const actionRows: Array<{ key: ActionKey; label: string }> = [
    { key: 'runNow', label: t('backgroundTasks.actions.runNow') },
    { key: 'pause', label: t('backgroundTasks.actions.pause') },
    { key: 'resume', label: t('backgroundTasks.actions.resume') },
  ];

  return (
    <Modal
      visible={visible}
      unmountOnExit
      style={{ width: 640, maxWidth: '94vw' }}
      title={mode === 'create' ? t('backgroundTasks.editor.createTitle') : t('backgroundTasks.editor.editTitle')}
      okText={t('common.save')}
      cancelText={t('common.cancel')}
      confirmLoading={submitting}
      okButtonProps={{ disabled: reloading }}
      onOk={() => void handleConfirm()}
      onCancel={onCancel}
    >
      <div data-testid='bg-task-editor-modal' className='flex flex-col gap-14px max-h-68vh overflow-y-auto pe-4px'>
        <div className='flex items-center justify-between gap-12px'>
          <Radio.Group
            type='button'
            size='small'
            value={editorMode}
            onChange={(value) => handleModeSwitch(value as EditorMode)}
          >
            <Radio value='form'>{t('backgroundTasks.editor.formMode')}</Radio>
            <Radio value='json'>{t('backgroundTasks.editor.jsonMode')}</Radio>
          </Radio.Group>
          {editorMode === 'json' && (
            <Button size='mini' onClick={handleFormatJson}>
              {t('backgroundTasks.editor.formatJson')}
            </Button>
          )}
        </div>

        {conflictError && (
          <Alert
            data-testid='bg-task-editor-conflict-alert'
            type='warning'
            showIcon
            content={conflictError}
            action={
              onReloadLatest ? (
                <Button
                  size='mini'
                  type='primary'
                  data-testid='bg-task-editor-reload-btn'
                  loading={reloading}
                  disabled={submitting}
                  onClick={() => void onReloadLatest()}
                >
                  {t('backgroundTasks.editor.reloadLatest')}
                </Button>
              ) : undefined
            }
          />
        )}

        {validationError && <Alert type='error' showIcon content={validationError} />}

        <div
          data-testid='bg-task-editor-cli-hint'
          className='rounded-8px border border-solid border-[var(--color-border-2)] bg-fill-1 px-10px py-8px text-12px text-t-secondary leading-18px'
        >
          <span>{t('backgroundTasks.editor.commandCliHint')}</span>{' '}
          <code className='text-11px text-t-primary bg-fill-2 px-5px py-1px rounded-4px'>
            aioncore config background-tasks add --spec task.json
          </code>
        </div>

        {editorMode === 'json' ? (
          <div className='flex flex-col gap-6px'>
            <span className='text-12px text-t-secondary'>{t('backgroundTasks.editor.jsonHint')}</span>
            <Input.TextArea
              data-testid='bg-task-editor-json-input'
              aria-label={t('backgroundTasks.editor.jsonMode')}
              value={jsonText}
              onChange={setJsonText}
              autoSize={{ minRows: 14, maxRows: 22 }}
              className='font-mono text-12px'
            />
          </div>
        ) : (
          <div className='flex flex-col gap-14px text-13px'>
            {/* Basic info */}
            <div className='grid grid-cols-1 sm:grid-cols-2 gap-10px'>
              <label className='flex flex-col gap-4px'>
                <span className='text-12px font-500 text-t-primary'>{t('backgroundTasks.editor.fields.id')}</span>
                <Input
                  data-testid='bg-task-editor-id'
                  disabled={mode === 'edit'}
                  placeholder='custom_health_check'
                  value={draft.id}
                  onChange={(value) => setDraft((prev) => ({ ...prev, id: value }))}
                />
              </label>
              <label className='flex flex-col gap-4px'>
                <span className='text-12px font-500 text-t-primary'>{t('backgroundTasks.editor.fields.name')}</span>
                <Input
                  data-testid='bg-task-editor-name'
                  placeholder={t('backgroundTasks.editor.placeholders.name')}
                  value={draft.name}
                  onChange={(value) => setDraft((prev) => ({ ...prev, name: value }))}
                />
              </label>
            </div>

            <label className='flex flex-col gap-4px'>
              <span className='text-12px font-500 text-t-primary'>
                {t('backgroundTasks.editor.fields.description')}
              </span>
              <Input
                data-testid='bg-task-editor-description'
                placeholder={t('backgroundTasks.editor.placeholders.description')}
                value={draft.description}
                onChange={(value) => setDraft((prev) => ({ ...prev, description: value }))}
              />
            </label>

            <div className='flex flex-wrap items-center gap-16px'>
              <label className='flex items-center gap-8px'>
                <span className='text-12px font-500 text-t-primary'>{t('backgroundTasks.editor.fields.mode')}</span>
                <Select
                  size='small'
                  style={{ width: 150 }}
                  value={draft.mode}
                  onChange={(value) => setDraft((prev) => ({ ...prev, mode: value as BackgroundTaskMode }))}
                >
                  <Select.Option value='scheduled'>{t('backgroundTasks.modes.scheduled')}</Select.Option>
                  <Select.Option value='resident'>{t('backgroundTasks.modes.resident')}</Select.Option>
                  <Select.Option value='on_demand'>{t('backgroundTasks.modes.onDemand')}</Select.Option>
                </Select>
              </label>
              <label className='flex items-center gap-8px'>
                <span className='text-12px font-500 text-t-primary'>{t('backgroundTasks.editor.fields.enabled')}</span>
                <Switch
                  size='small'
                  checked={draft.enabled}
                  onChange={(checked) => setDraft((prev) => ({ ...prev, enabled: checked }))}
                />
              </label>
            </div>

            {/* Primary probe */}
            <div className='rounded-10px border border-solid border-[var(--color-border-2)] bg-fill-1 p-12px flex flex-col gap-10px'>
              <div className='flex items-center justify-between gap-8px'>
                <span className='text-12px font-600 text-t-primary'>{t('backgroundTasks.editor.probeSection')}</span>
                <Select
                  size='small'
                  style={{ width: 200 }}
                  value={draft.probeKind}
                  onChange={(value) => updatePrimaryProbeDraft({ probeKind: value as ProbeKind })}
                >
                  <Select.Option value='scheduled_task'>
                    {t('backgroundTasks.editor.probeKinds.scheduledTask')}
                  </Select.Option>
                  <Select.Option value='aionui_cron'>{t('backgroundTasks.editor.probeKinds.aionuiCron')}</Select.Option>
                  <Select.Option value='file_freshness'>
                    {t('backgroundTasks.editor.probeKinds.fileFreshness')}
                  </Select.Option>
                  <Select.Option value='report_select'>
                    {t('backgroundTasks.editor.probeKinds.reportSelect')}
                  </Select.Option>
                  {hasExistingCommandProbe && (
                    <Select.Option value='command'>{t('backgroundTasks.editor.probeKinds.command')}</Select.Option>
                  )}
                </Select>
              </div>

              {draft.extraProbes.length > 0 && (
                <div className='text-11px text-t-secondary'>
                  {t('backgroundTasks.editor.extraProbesNotice', { count: draft.extraProbes.length })}
                </div>
              )}

              {draft.probeKind === 'command' && (
                <div className='flex flex-col gap-8px'>
                  <div className='text-12px text-t-secondary'>
                    {t('backgroundTasks.editor.existingCommandReadOnly')}
                  </div>
                  <div className='grid grid-cols-1 sm:grid-cols-2 gap-8px'>
                    <label className='flex flex-col gap-4px'>
                      <span className='text-12px text-t-secondary'>{t('backgroundTasks.editor.fields.program')}</span>
                      <Input
                        data-testid='bg-task-editor-probe-program'
                        disabled={hasExistingCommandProbe}
                        placeholder='python'
                        value={draft.commandProgram}
                        onChange={(value) => updatePrimaryProbeDraft({ commandProgram: value })}
                      />
                    </label>
                    <label className='flex flex-col gap-4px'>
                      <span className='text-12px text-t-secondary'>{t('backgroundTasks.editor.fields.timeoutMs')}</span>
                      <InputNumber
                        disabled={hasExistingCommandProbe}
                        min={1000}
                        max={300000}
                        value={draft.commandTimeoutMs}
                        onChange={(value) =>
                          updatePrimaryProbeDraft({
                            commandTimeoutMs:
                              typeof value === 'number' && Number.isFinite(value) && value > 0 ? value : undefined,
                          })
                        }
                      />
                    </label>
                  </div>
                  <label className='flex flex-col gap-4px'>
                    <span className='text-12px text-t-secondary'>{t('backgroundTasks.editor.fields.args')}</span>
                    <Input.TextArea
                      disabled={hasExistingCommandProbe}
                      autoSize={{ minRows: 2, maxRows: 5 }}
                      placeholder={'-I\n-B\nscript.py'}
                      value={draft.commandArgsText}
                      onChange={(value) => updatePrimaryProbeDraft({ commandArgsText: value })}
                    />
                  </label>
                  <label className='flex flex-col gap-4px'>
                    <span className='text-12px text-t-secondary'>{t('backgroundTasks.editor.fields.cwd')}</span>
                    <Input
                      disabled={hasExistingCommandProbe}
                      placeholder='L:\ExampleProject'
                      value={draft.commandCwd}
                      onChange={(value) => updatePrimaryProbeDraft({ commandCwd: value })}
                    />
                  </label>
                </div>
              )}

              {draft.probeKind === 'scheduled_task' && (
                <div className='flex flex-col gap-8px'>
                  <label className='flex flex-col gap-4px'>
                    <span className='text-12px text-t-secondary'>
                      {t('backgroundTasks.editor.fields.scheduledTasks')}
                    </span>
                    <Input.TextArea
                      data-testid='bg-task-editor-scheduled-tasks'
                      autoSize={{ minRows: 2, maxRows: 4 }}
                      placeholder={'\\AIMaintenance\\MyTask'}
                      value={draft.scheduledTasksText}
                      onChange={(value) => updatePrimaryProbeDraft({ scheduledTasksText: value })}
                    />
                  </label>
                  <div className='grid grid-cols-1 sm:grid-cols-2 gap-8px'>
                    <label className='flex flex-col gap-4px'>
                      <span className='text-12px text-t-secondary'>{t('backgroundTasks.editor.fields.folder')}</span>
                      <Input
                        placeholder='\AIMaintenance\'
                        value={draft.scheduledFolder}
                        onChange={(value) => updatePrimaryProbeDraft({ scheduledFolder: value })}
                      />
                    </label>
                    <label className='flex flex-col gap-4px'>
                      <span className='text-12px text-t-secondary'>
                        {t('backgroundTasks.editor.fields.namePrefix')}
                      </span>
                      <Input
                        placeholder='MyTask-'
                        value={draft.scheduledNamePrefix}
                        onChange={(value) => updatePrimaryProbeDraft({ scheduledNamePrefix: value })}
                      />
                    </label>
                  </div>
                </div>
              )}

              {draft.probeKind === 'aionui_cron' && (
                <div className='grid grid-cols-1 sm:grid-cols-2 gap-8px'>
                  <label className='flex flex-col gap-4px'>
                    <span className='text-12px text-t-secondary'>{t('backgroundTasks.editor.fields.cronJobId')}</span>
                    <Input
                      value={draft.cronJobId}
                      onChange={(value) => updatePrimaryProbeDraft({ cronJobId: value })}
                    />
                  </label>
                  <label className='flex flex-col gap-4px'>
                    <span className='text-12px text-t-secondary'>
                      {t('backgroundTasks.editor.fields.cronNameContains')}
                    </span>
                    <Input
                      value={draft.cronNameContains}
                      onChange={(value) => updatePrimaryProbeDraft({ cronNameContains: value })}
                    />
                  </label>
                </div>
              )}

              {draft.probeKind === 'file_freshness' && (
                <div className='grid grid-cols-1 sm:grid-cols-2 gap-8px'>
                  <label className='flex flex-col gap-4px'>
                    <span className='text-12px text-t-secondary'>{t('backgroundTasks.editor.fields.filePath')}</span>
                    <Input
                      placeholder='L:\logs\heartbeat.json'
                      value={draft.filePath}
                      onChange={(value) => updatePrimaryProbeDraft({ filePath: value })}
                    />
                  </label>
                  <label className='flex flex-col gap-4px'>
                    <span className='text-12px text-t-secondary'>
                      {t('backgroundTasks.editor.fields.maxAgeMinutes')}
                    </span>
                    <InputNumber
                      min={1}
                      max={10080}
                      value={draft.fileMaxAgeMinutes}
                      onChange={(value) =>
                        updatePrimaryProbeDraft({
                          fileMaxAgeMinutes: typeof value === 'number' ? value : 60,
                        })
                      }
                    />
                  </label>
                </div>
              )}

              {draft.probeKind === 'report_select' && (
                <div className='grid grid-cols-1 sm:grid-cols-2 gap-8px'>
                  <label className='flex flex-col gap-4px'>
                    <span className='text-12px text-t-secondary'>
                      {t('backgroundTasks.editor.fields.reportSource')}
                    </span>
                    <Input
                      placeholder='jky_bg_status'
                      value={draft.reportSource}
                      onChange={(value) => updatePrimaryProbeDraft({ reportSource: value })}
                    />
                  </label>
                  <label className='flex flex-col gap-4px'>
                    <span className='text-12px text-t-secondary'>
                      {t('backgroundTasks.editor.fields.reportSelectId')}
                    </span>
                    <Input
                      placeholder='dream_consolidation'
                      value={draft.reportSelectId}
                      onChange={(value) => updatePrimaryProbeDraft({ reportSelectId: value })}
                    />
                  </label>
                </div>
              )}
            </div>

            {/* Optional actions */}
            <div className='rounded-10px border border-solid border-[var(--color-border-2)] bg-fill-1 p-12px flex flex-col gap-10px'>
              <span className='text-12px font-600 text-t-primary'>{t('backgroundTasks.editor.actionsSection')}</span>
              {actionRows.map(({ key, label }) => {
                const item = draft.actions[key];
                return (
                  <div
                    key={key}
                    className='rounded-8px border border-solid border-[var(--color-border-2)] bg-1 p-8px flex flex-col gap-8px'
                  >
                    <div className='flex items-center justify-between gap-8px'>
                      <span className='text-12px font-500 text-t-primary'>{label}</span>
                      <Select
                        size='mini'
                        style={{ width: 170 }}
                        value={item.kind}
                        onChange={(value) => updateActionDraft(key, { kind: value as ActionBindKind })}
                      >
                        <Select.Option value='none'>{t('backgroundTasks.editor.actionKinds.none')}</Select.Option>
                        <Select.Option value='scheduled_task'>
                          {t('backgroundTasks.editor.actionKinds.scheduledTask')}
                        </Select.Option>
                        <Select.Option value='aionui_cron'>
                          {t('backgroundTasks.editor.actionKinds.aionuiCron')}
                        </Select.Option>
                        {existingCommandActions[key] && (
                          <Select.Option value='command'>
                            {t('backgroundTasks.editor.actionKinds.command')}
                          </Select.Option>
                        )}
                      </Select>
                    </div>
                    {item.kind === 'scheduled_task' && (
                      <Input.TextArea
                        autoSize={{ minRows: 1, maxRows: 3 }}
                        placeholder={'\\AIMaintenance\\MyTask'}
                        value={item.tasksText}
                        onChange={(value) => updateActionDraft(key, { tasksText: value })}
                      />
                    )}
                    {item.kind === 'aionui_cron' && (
                      <div className='grid grid-cols-1 sm:grid-cols-2 gap-6px'>
                        <Input
                          size='small'
                          placeholder={t('backgroundTasks.editor.fields.cronJobId')}
                          value={item.jobId}
                          onChange={(value) => updateActionDraft(key, { jobId: value })}
                        />
                        <Input
                          size='small'
                          placeholder={t('backgroundTasks.editor.fields.cronNameContains')}
                          value={item.nameContains}
                          onChange={(value) => updateActionDraft(key, { nameContains: value })}
                        />
                      </div>
                    )}
                    {item.kind === 'command' && (
                      <div className='flex flex-col gap-6px'>
                        <div className='grid grid-cols-1 sm:grid-cols-2 gap-6px'>
                          <Input
                            size='small'
                            disabled={existingCommandActions[key]}
                            placeholder={t('backgroundTasks.editor.fields.program')}
                            value={item.program}
                            onChange={(value) => updateActionDraft(key, { program: value })}
                          />
                          <InputNumber
                            size='small'
                            disabled={existingCommandActions[key]}
                            min={1000}
                            max={300000}
                            placeholder={t('backgroundTasks.editor.fields.timeoutMs')}
                            value={item.timeoutMs}
                            onChange={(value) =>
                              updateActionDraft(key, {
                                timeoutMs:
                                  typeof value === 'number' && Number.isFinite(value) && value > 0 ? value : undefined,
                              })
                            }
                          />
                        </div>
                        <Input.TextArea
                          disabled={existingCommandActions[key]}
                          autoSize={{ minRows: 1, maxRows: 3 }}
                          placeholder={t('backgroundTasks.editor.fields.args')}
                          value={item.argsText}
                          onChange={(value) => updateActionDraft(key, { argsText: value })}
                        />
                        <Input
                          size='small'
                          disabled={existingCommandActions[key]}
                          placeholder={t('backgroundTasks.editor.fields.cwd')}
                          value={item.cwd}
                          onChange={(value) => updateActionDraft(key, { cwd: value })}
                        />
                      </div>
                    )}
                    {item.kind !== 'none' && (
                      <Input
                        size='small'
                        disabled={existingCommandActions[key]}
                        placeholder={t('backgroundTasks.editor.placeholders.confirmWarning')}
                        value={item.confirmWarning}
                        onChange={(value) => updateActionDraft(key, { confirmWarning: value })}
                      />
                    )}
                  </div>
                );
              })}
            </div>
          </div>
        )}
      </div>
    </Modal>
  );
};

export default BackgroundTaskEditorModal;
