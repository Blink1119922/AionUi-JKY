/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

export type BackgroundTaskHealthLevel = 'GREEN' | 'YELLOW' | 'RED' | 'INACTIVE';

export type BackgroundTaskMode = 'scheduled' | 'resident' | 'on_demand';

export type BackgroundTaskActionName = 'run_now' | 'pause' | 'resume';

export type BackgroundTaskCounts = {
  total: number;
  green: number;
  yellow: number;
  red: number;
  inactive: number;
};

export type BackgroundTaskSummaryResponse = {
  overallLevel: BackgroundTaskHealthLevel;
  counts: BackgroundTaskCounts;
  generatedAt: string | null;
  stale: boolean;
};

export type BackgroundTaskActionDescriptor = {
  available?: boolean;
  requiresConfirm?: boolean;
  confirmWarning?: string | null;
  reason?: string | null;
};

export type BackgroundTaskStatusActions = {
  runNow?: BackgroundTaskActionDescriptor | null;
  pause?: BackgroundTaskActionDescriptor | null;
  resume?: BackgroundTaskActionDescriptor | null;
};

export type BackgroundTaskAlert =
  | string
  | {
      level?: string;
      code?: string;
      message?: string;
      detail?: string;
      [key: string]: unknown;
    };

export type BackgroundTaskStatusItem = {
  id: string;
  name: string;
  description?: string | null;
  mode: BackgroundTaskMode;
  enabled?: boolean;
  level: BackgroundTaskHealthLevel;
  status: string;
  summary: string;
  lastRunAt: string | null;
  nextRunAt: string | null;
  alerts: BackgroundTaskAlert[];
  details?: unknown;
  actions?: BackgroundTaskStatusActions | null;
};

export type BackgroundTasksStatusResponse = {
  schemaVersion: number;
  revision: number;
  generatedAt: string;
  overallLevel: BackgroundTaskHealthLevel;
  counts: BackgroundTaskCounts;
  tasks: BackgroundTaskStatusItem[];
};

export type ReportSelectProbeSpec = {
  kind: 'report_select';
  source: string;
  selectId: string;
};

export type ScheduledTaskProbeSpec = {
  kind: 'scheduled_task';
  tasks?: string[];
  folder?: string;
  namePrefix?: string;
  missingLevel?: BackgroundTaskHealthLevel;
};

export type AionuiCronProbeSpec = {
  kind: 'aionui_cron';
  jobId?: string;
  nameContains?: string;
};

export type CommandProbeSpec = {
  kind: 'command';
  program: string;
  args: string[];
  cwd?: string;
  timeoutMs?: number;
};

export type FileFreshnessProbeSpec = {
  kind: 'file_freshness';
  path: string;
  maxAgeMinutes: number;
  missingLevel?: BackgroundTaskHealthLevel;
};

export type BackgroundTaskProbeSpec =
  | ReportSelectProbeSpec
  | ScheduledTaskProbeSpec
  | AionuiCronProbeSpec
  | CommandProbeSpec
  | FileFreshnessProbeSpec;

export type ScheduledTaskActionSpec = {
  kind: 'scheduled_task';
  tasks?: string[];
  task?: string;
  folder?: string;
  namePrefix?: string;
  missingLevel?: BackgroundTaskHealthLevel;
  confirmWarning?: string | null;
};

export type AionuiCronActionSpec = {
  kind: 'aionui_cron';
  jobId?: string;
  nameContains?: string;
  confirmWarning?: string | null;
};

export type CommandActionSpec = {
  kind: 'command';
  program: string;
  args: string[];
  cwd?: string;
  timeoutMs?: number;
  confirmWarning?: string | null;
};

export type BackgroundTaskActionSpec = ScheduledTaskActionSpec | AionuiCronActionSpec | CommandActionSpec;

export type BackgroundTaskSpecActions = {
  runNow?: BackgroundTaskActionSpec | null;
  pause?: BackgroundTaskActionSpec | null;
  resume?: BackgroundTaskActionSpec | null;
};

export type BackgroundTaskSpec = {
  id: string;
  name: string;
  description?: string | null;
  enabled?: boolean;
  mode?: BackgroundTaskMode;
  probes: BackgroundTaskProbeSpec[];
  actions: BackgroundTaskSpecActions;
};

export type BackgroundTaskProbeResultPayload = {
  level?: BackgroundTaskHealthLevel;
  status?: string;
  summary?: string;
  alerts?: BackgroundTaskAlert[];
  details?: unknown;
  [key: string]: unknown;
};

export type BackgroundTaskProbeResult = {
  probe?: BackgroundTaskProbeSpec | { kind?: string; [key: string]: unknown };
  result?: BackgroundTaskProbeResultPayload;
  kind?: string;
  level?: BackgroundTaskHealthLevel;
  status?: string;
  summary?: string;
  alerts?: BackgroundTaskAlert[];
  details?: unknown;
  raw?: unknown;
  [key: string]: unknown;
};

export type BackgroundTaskScheduledSnapshot = {
  uri?: string;
  taskPath?: string;
  taskName?: string;
  task_path?: string;
  task_name?: string;
  state?: string;
  enabled?: boolean;
  lastRunAt?: string | null;
  nextRunAt?: string | null;
  lastRunTime?: string | null;
  nextRunTime?: string | null;
  last_run_at?: string | null;
  next_run_at?: string | null;
  last_run_time?: string | null;
  next_run_time?: string | null;
  lastTaskResult?: number | string | null;
  last_task_result?: number | string | null;
  [key: string]: unknown;
};

export type BackgroundTaskRunError =
  | string
  | {
      code?: string;
      message?: string;
      [key: string]: unknown;
    };

export type BackgroundTaskRunRecord = {
  id?: string;
  runId?: string;
  taskId?: string;
  action?: string;
  at?: string | null;
  state?: 'started' | 'finished' | string;
  success?: boolean;
  output?: unknown;
  error?: BackgroundTaskRunError | null;
  status?: string;
  startedAt?: string | null;
  finishedAt?: string | null;
  durationMs?: number | null;
  exitCode?: number | null;
  message?: string | null;
  stdout?: string | null;
  stderr?: string | null;
  [key: string]: unknown;
};

export type BackgroundTaskDetailResponse = BackgroundTaskStatusItem & {
  spec: BackgroundTaskSpec;
  probeResults?: BackgroundTaskProbeResult[];
  scheduledTasks?: BackgroundTaskScheduledSnapshot[];
  recentRuns?: BackgroundTaskRunRecord[];
};

export type RefreshBackgroundTasksRequest = {
  id?: string;
};

export type GetBackgroundTaskDetailRequest = {
  id: string;
};

export type CreateBackgroundTaskRequest = {
  spec: BackgroundTaskSpec;
  expectedRevision?: number;
};

export type UpdateBackgroundTaskRequest = {
  id: string;
  spec: BackgroundTaskSpec;
  expectedRevision?: number;
};

export type DeleteBackgroundTaskRequest = {
  id: string;
  expectedRevision?: number;
};

export type ResetSeedBackgroundTasksRequest = {
  expectedRevision?: number;
};

export type RunBackgroundTaskActionRequest = {
  id: string;
  action: BackgroundTaskActionName;
  confirm?: boolean;
};

export type BackgroundTaskMutationResponse = {
  revision?: number;
  deleted?: boolean;
  added?: string[];
  spec?: BackgroundTaskSpec;
  task?: BackgroundTaskSpec | BackgroundTaskStatusItem;
  status?: BackgroundTasksStatusResponse;
  [key: string]: unknown;
};

export type BackgroundTaskActionResponse = {
  ok?: boolean;
  action?: BackgroundTaskActionName;
  message?: string;
  run?: BackgroundTaskRunRecord;
  task?: BackgroundTaskStatusItem;
  status?: BackgroundTasksStatusResponse;
  [key: string]: unknown;
};

export const BACKGROUND_TASK_CONFIRMATION_REQUIRED_CODE = 'BACKGROUND_TASK_CONFIRMATION_REQUIRED' as const;

export type BackgroundTaskConfirmationRequiredError = {
  code: typeof BACKGROUND_TASK_CONFIRMATION_REQUIRED_CODE;
  warning: string;
  currentState?: unknown;
};
