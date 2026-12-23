/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { isBackendHttpError } from '@/common/adapter/httpBridge';
import {
  BACKGROUND_TASK_CONFIRMATION_REQUIRED_CODE,
  type BackgroundTaskActionDescriptor,
  type BackgroundTaskActionName,
  type BackgroundTaskAlert,
  type BackgroundTaskConfirmationRequiredError,
  type BackgroundTaskDetailResponse,
  type BackgroundTaskHealthLevel,
  type BackgroundTaskMode,
  type BackgroundTaskSpec,
  type BackgroundTaskStatusItem,
} from '@/common/types/backgroundTasks';

const SENSITIVE_KEY_PATTERN =
  /api[_-]?key|authorization|bearer|token|secret|password|passwd|cookie|private[_-]?key|credential/i;

const MAX_SANITIZE_DEPTH = 8;

const SENSITIVE_INLINE_PATTERNS: Array<[RegExp, string]> = [
  [/\b(Bearer\s+)[A-Za-z0-9._~+/=-]{8,}/gi, '$1[REDACTED]'],
  [/\b(sk-[A-Za-z0-9_-]{12,})\b/g, '[REDACTED_KEY]'],
  [
    /((?:api[_-]?key|token|secret|password|passwd|cookie|authorization)["']?\s*[:=]\s*)(["']?)[^\s"',;}]{4,}\2/gi,
    '$1$2[REDACTED]$2',
  ],
];

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : undefined;
}

/**
 * Supports both `{ available: boolean }` descriptors and legacy object-presence semantics.
 */
export function isActionAvailable(descriptor: BackgroundTaskActionDescriptor | null | undefined): boolean {
  if (!descriptor || typeof descriptor !== 'object') return false;
  return descriptor.available !== false;
}

export function hasAnyBoundAction(task: Pick<BackgroundTaskStatusItem, 'actions'>): boolean {
  const actions = task.actions;
  if (!actions) return false;
  return isActionAvailable(actions.runNow) || isActionAvailable(actions.pause) || isActionAvailable(actions.resume);
}

export function formatAlertText(alert: BackgroundTaskAlert): string {
  if (typeof alert === 'string') return alert;
  if (!alert || typeof alert !== 'object') return '';
  const parts: string[] = [];
  if (typeof alert.code === 'string' && alert.code.trim()) {
    parts.push(`[${alert.code.trim()}]`);
  }
  if (typeof alert.message === 'string' && alert.message.trim()) {
    parts.push(alert.message.trim());
  } else if (typeof alert.detail === 'string' && alert.detail.trim()) {
    parts.push(alert.detail.trim());
  }
  if (parts.length > 0) return parts.join(' ');
  return toSafeDisplayText(alert);
}

export function extractBackgroundTaskConfirmationError(
  error: unknown
): BackgroundTaskConfirmationRequiredError | undefined {
  const errObj = asRecord(error);
  const isBackend428 =
    isBackendHttpError(error) && (error.status === 428 || error.code === BACKGROUND_TASK_CONFIRMATION_REQUIRED_CODE);
  const isPlain428 = errObj?.code === BACKGROUND_TASK_CONFIRMATION_REQUIRED_CODE || errObj?.status === 428;
  if (!isBackend428 && !isPlain428) {
    return undefined;
  }

  const body = isBackendHttpError(error) ? asRecord(error.body) : undefined;
  const details = isBackendHttpError(error) ? asRecord(error.details) : asRecord(errObj?.details);
  const sources = [details, body, errObj].filter((s): s is Record<string, unknown> => Boolean(s));

  let warning = '';
  for (const src of sources) {
    if (typeof src.warning === 'string' && src.warning.trim()) {
      warning = src.warning.trim();
      break;
    }
  }
  if (!warning) {
    if (isBackendHttpError(error) && error.backendMessage.trim()) {
      warning = error.backendMessage.trim();
    } else if (error instanceof Error && error.message.trim()) {
      warning = error.message.trim();
    }
  }

  let currentState: unknown;
  for (const src of sources) {
    if ('currentState' in src && src.currentState !== undefined) {
      currentState = src.currentState;
      break;
    }
    if ('current_state' in src && src.current_state !== undefined) {
      currentState = src.current_state;
      break;
    }
  }

  return {
    code: BACKGROUND_TASK_CONFIRMATION_REQUIRED_CODE,
    warning,
    currentState,
  };
}

export function getBackendErrorCode(error: unknown): string {
  if (isBackendHttpError(error)) return error.code;
  const obj = asRecord(error);
  return typeof obj?.code === 'string' ? obj.code : '';
}

export function getBackendErrorMessage(error: unknown): string {
  if (isBackendHttpError(error)) {
    return error.backendMessage || error.message;
  }
  if (error instanceof Error) return error.message;
  return String(error ?? '');
}

export function isRevisionConflictError(error: unknown): boolean {
  const code = getBackendErrorCode(error);
  if (code === 'BACKGROUND_TASK_REVISION_CONFLICT' || code === 'REVISION_CONFLICT') {
    return true;
  }
  if (isBackendHttpError(error) && error.status === 409 && !code) {
    return true;
  }
  return false;
}

export function sanitizeDiagnosticText(input: string): string {
  if (typeof input !== 'string') return '';
  let result = input;
  for (const [pattern, replacement] of SENSITIVE_INLINE_PATTERNS) {
    result = result.replace(pattern, replacement);
  }
  return result;
}

export function sanitizeDiagnosticValue(value: unknown, depth = 0): unknown {
  if (value === null || value === undefined) return value;
  if (typeof value === 'string') return sanitizeDiagnosticText(value);
  if (typeof value !== 'object') return value;
  if (depth >= MAX_SANITIZE_DEPTH) {
    return '[truncated]';
  }
  if (Array.isArray(value)) {
    return value.map((item) => sanitizeDiagnosticValue(item, depth + 1));
  }
  const output: Record<string, unknown> = {};
  for (const [key, entry] of Object.entries(value as Record<string, unknown>)) {
    output[key] = SENSITIVE_KEY_PATTERN.test(key) ? '[REDACTED]' : sanitizeDiagnosticValue(entry, depth + 1);
  }
  return output;
}

export function formatDiagnosticBlock(value: unknown): string | null {
  if (value === null || value === undefined) return null;
  const sanitized = sanitizeDiagnosticValue(value);
  if (typeof sanitized === 'string') {
    return sanitized.trim() ? sanitized : null;
  }
  if (typeof sanitized === 'object') {
    const rec = asRecord(sanitized);
    if (
      rec &&
      typeof rec.message === 'string' &&
      Object.keys(rec).every((key) => key === 'code' || key === 'message')
    ) {
      const code = typeof rec.code === 'string' && rec.code.trim() ? `[${rec.code.trim()}] ` : '';
      const msg = rec.message.trim();
      if (code || msg) return `${code}${msg}`.trim();
    }
    try {
      return JSON.stringify(sanitized, null, 2);
    } catch {
      return String(sanitized);
    }
  }
  return String(sanitized);
}

/**
 * Converts a dynamic runtime value into plain text safe to render as a React child.
 * Prevents unexpected non-primitive values (e.g. `{}` from PowerShell AutomationNull JSON)
 * from triggering `Objects are not valid as a React child` or leaking `[object Object]`.
 */
export function toSafeDisplayText(value: unknown, fallback = ''): string {
  if (value === null || value === undefined) return fallback;
  if (typeof value === 'string') {
    const trimmed = value.trim();
    return trimmed ? trimmed : fallback;
  }
  if (typeof value === 'number') {
    return Number.isFinite(value) ? String(value) : fallback;
  }
  if (typeof value === 'boolean' || typeof value === 'bigint') {
    return String(value);
  }
  if (typeof value === 'object') {
    if (Array.isArray(value) && value.length === 0) {
      return fallback;
    }
    if (!Array.isArray(value) && Object.keys(value).length === 0) {
      return fallback;
    }
    try {
      const serialized = JSON.stringify(sanitizeDiagnosticValue(value));
      if (!serialized || serialized === '{}' || serialized === '[]') {
        return fallback;
      }
      return serialized;
    } catch {
      return fallback;
    }
  }
  return fallback;
}

export type ResolvedTimestampField = {
  present: boolean;
  value: string | null;
};

/**
 * Resolves the first valid non-empty string timestamp across camelCase / snake_case candidates.
 * Records whether any candidate property existed (including `null` or malformed objects like `{}`),
 * while guaranteeing `value` is strictly a trimmed non-empty string or `null`.
 */
export function resolveSnapshotTimestamp(...candidates: unknown[]): ResolvedTimestampField {
  let present = false;
  for (const candidate of candidates) {
    if (candidate === undefined) continue;
    present = true;
    if (typeof candidate === 'string') {
      const trimmed = candidate.trim();
      if (trimmed) {
        return { present: true, value: trimmed };
      }
    }
  }
  return { present, value: null };
}

export function safePrettyJson(value: unknown): string | null {
  if (value === null || value === undefined) return null;
  try {
    return JSON.stringify(sanitizeDiagnosticValue(value), null, 2) ?? null;
  } catch {
    return null;
  }
}

export function formatIsoDateTime(iso: unknown, formatter: Intl.DateTimeFormat, fallback = '—'): string {
  if (typeof iso !== 'string') return fallback;
  const trimmed = iso.trim();
  if (!trimmed) return fallback;
  const parsed = Date.parse(trimmed);
  if (!Number.isFinite(parsed)) return trimmed;
  return formatter.format(parsed);
}

function formatDiagnosticTimestamp(value: unknown, fallback = '—'): string {
  if (typeof value !== 'string') return fallback;
  const trimmed = value.trim();
  return trimmed ? sanitizeDiagnosticText(trimmed) : fallback;
}

export type DiagnosticLabels = {
  heading: string;
  taskId: string;
  level: string;
  status: string;
  mode: string;
  summary: string;
  lastRun: string;
  nextRun: string;
  alerts: string;
  noAlerts: string;
  probes: string;
  scheduledTasks: string;
  recentRuns: string;
  details: string;
  troubleshootIntro: string;
  troubleshootFooter: string;
};

export function buildDiagnosticMarkdown(
  task: BackgroundTaskStatusItem,
  detail: BackgroundTaskDetailResponse | null | undefined,
  labels: DiagnosticLabels
): string {
  const effective = detail ?? task;
  const alerts = (Array.isArray(effective.alerts) ? effective.alerts : [])
    .map(formatAlertText)
    .filter(Boolean)
    .map(sanitizeDiagnosticText);
  const lines: string[] = [
    `## ${labels.heading}: ${sanitizeDiagnosticText(toSafeDisplayText(effective.name, '—'))}`,
    '',
    `- **${labels.taskId}**: \`${sanitizeDiagnosticText(toSafeDisplayText(effective.id, '—'))}\``,
    `- **${labels.level}**: \`${sanitizeDiagnosticText(toSafeDisplayText(effective.level, 'INACTIVE'))}\``,
    `- **${labels.status}**: \`${sanitizeDiagnosticText(toSafeDisplayText(effective.status, '—'))}\``,
    `- **${labels.mode}**: \`${sanitizeDiagnosticText(toSafeDisplayText(effective.mode, 'scheduled'))}\``,
    `- **${labels.summary}**: ${sanitizeDiagnosticText(toSafeDisplayText(effective.summary, '—'))}`,
    `- **${labels.lastRun}**: ${formatDiagnosticTimestamp(effective.lastRunAt)}`,
    `- **${labels.nextRun}**: ${formatDiagnosticTimestamp(effective.nextRunAt)}`,
    '',
    `### ${labels.alerts}`,
  ];

  if (alerts.length > 0) {
    for (const alert of alerts) {
      lines.push(`- ${alert}`);
    }
  } else {
    lines.push(`- ${labels.noAlerts}`);
  }

  if (Array.isArray(detail?.probeResults) && detail.probeResults.length > 0) {
    const serializedProbes = safePrettyJson(detail.probeResults);
    if (serializedProbes) {
      lines.push('', `### ${labels.probes}`, '```json', serializedProbes, '```');
    }
  }

  if (Array.isArray(detail?.scheduledTasks) && detail.scheduledTasks.length > 0) {
    const serializedSnapshots = safePrettyJson(detail.scheduledTasks);
    if (serializedSnapshots) {
      lines.push('', `### ${labels.scheduledTasks}`, '```json', serializedSnapshots, '```');
    }
  }

  if (Array.isArray(detail?.recentRuns) && detail.recentRuns.length > 0) {
    const serializedRuns = safePrettyJson(detail.recentRuns.slice(0, 5));
    if (serializedRuns) {
      lines.push('', `### ${labels.recentRuns}`, '```json', serializedRuns, '```');
    }
  }

  if (effective.details !== undefined && effective.details !== null) {
    const serialized = safePrettyJson(effective.details);
    if (serialized && serialized !== '{}' && serialized !== '[]') {
      lines.push('', `### ${labels.details}`, '```json', serialized.slice(0, 3000), '```');
    }
  }

  return lines.join('\n');
}

export function buildTroubleshootPrefillPrompt(
  task: BackgroundTaskStatusItem,
  detail: BackgroundTaskDetailResponse | null | undefined,
  labels: DiagnosticLabels
): string {
  const diagnostic = buildDiagnosticMarkdown(task, detail, labels);
  return `${labels.troubleshootIntro}\n\n${diagnostic}\n\n${labels.troubleshootFooter}`;
}

export function getLevelSeverityOrder(level: BackgroundTaskHealthLevel): number {
  switch (level) {
    case 'RED':
      return 0;
    case 'YELLOW':
      return 1;
    case 'GREEN':
      return 2;
    case 'INACTIVE':
      return 3;
    default:
      return 4;
  }
}

export function getActionLabelKey(action: BackgroundTaskActionName): string {
  switch (action) {
    case 'run_now':
      return 'backgroundTasks.actions.runNow';
    case 'pause':
      return 'backgroundTasks.actions.pause';
    case 'resume':
      return 'backgroundTasks.actions.resume';
  }
}

export function getModeLabelKey(mode: BackgroundTaskMode): string {
  switch (mode) {
    case 'scheduled':
      return 'backgroundTasks.modes.scheduled';
    case 'resident':
      return 'backgroundTasks.modes.resident';
    case 'on_demand':
      return 'backgroundTasks.modes.onDemand';
    default:
      return 'backgroundTasks.modes.scheduled';
  }
}

export function getDefaultTaskSpecTemplate(): BackgroundTaskSpec {
  return {
    id: '',
    name: '',
    description: '',
    enabled: true,
    mode: 'scheduled',
    probes: [
      {
        kind: 'scheduled_task',
        tasks: [],
        missingLevel: 'YELLOW',
      },
    ],
    actions: {},
  };
}

export function parseAndValidateTaskSpecJson(rawJson: string): { spec?: BackgroundTaskSpec; errorCode?: string } {
  let parsed: unknown;
  try {
    parsed = JSON.parse(rawJson);
  } catch {
    return { errorCode: 'INVALID_JSON' };
  }
  const obj = asRecord(parsed);
  if (!obj) {
    return { errorCode: 'INVALID_OBJECT' };
  }
  if (typeof obj.id !== 'string' || !obj.id.trim()) {
    return { errorCode: 'MISSING_ID' };
  }
  if (typeof obj.name !== 'string' || !obj.name.trim()) {
    return { errorCode: 'MISSING_NAME' };
  }
  if (!Array.isArray(obj.probes) || obj.probes.length === 0) {
    return { errorCode: 'MISSING_PROBES' };
  }
  const actions = asRecord(obj.actions) ?? {};
  const description = typeof obj.description === 'string' ? obj.description.trim() || undefined : undefined;
  const spec: BackgroundTaskSpec = {
    id: obj.id.trim(),
    name: obj.name.trim(),
    ...(description ? { description } : {}),
    enabled: typeof obj.enabled === 'boolean' ? obj.enabled : true,
    mode: obj.mode === 'scheduled' || obj.mode === 'resident' || obj.mode === 'on_demand' ? obj.mode : 'scheduled',
    probes: obj.probes as BackgroundTaskSpec['probes'],
    actions: actions as BackgroundTaskSpec['actions'],
  };
  return { spec };
}
