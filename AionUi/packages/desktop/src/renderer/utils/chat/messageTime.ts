/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type {
  IMessageAcpToolCall,
  IMessageText,
  IMessageThinking,
  IMessageToolCall,
  IMessageToolGroup,
  TMessage,
} from '@/common/chat/chatLib';
import {
  normalizeAcpToolCall,
  normalizeToolCall,
  normalizeToolGroup,
  type NormalizedToolCall,
} from '@/common/chat/normalizeToolCall';

export interface StepTimingInfo {
  startedAt?: number;
  completedAt?: number;
  durationMs?: number;
  isRunning: boolean;
}

export type DurationTranslator = (key: string, options?: { defaultValue?: string }) => string;

export const isValidTimestampMs = (value: unknown): value is number =>
  typeof value === 'number' && Number.isFinite(value) && value > 0;

export const resolveValidTimestampMs = (value: unknown): number | undefined =>
  isValidTimestampMs(value) ? value : undefined;

const resolveNonNegativeNumber = (value: unknown): number | undefined =>
  typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : undefined;

const pad2 = (value: number): string => value.toString().padStart(2, '0');

const isSameLocalDay = (a: Date, b: Date): boolean =>
  a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();

const formatClockHms = (date: Date): string =>
  `${pad2(date.getHours())}:${pad2(date.getMinutes())}:${pad2(date.getSeconds())}`;

const formatMonthDayHms = (date: Date): string =>
  `${pad2(date.getMonth() + 1)}-${pad2(date.getDate())} ${formatClockHms(date)}`;

/**
 * Format a Unix millisecond timestamp to second-level precision in local time.
 * Today: "HH:mm:ss", cross-day: "MM-DD HH:mm:ss".
 */
export const formatMessageTimestamp = (ms: number, nowMs = Date.now()): string => {
  if (!isValidTimestampMs(ms)) {
    return '';
  }
  const date = new Date(ms);
  const now = new Date(nowMs);
  return isSameLocalDay(date, now) ? formatClockHms(date) : formatMonthDayHms(date);
};

/**
 * Format a duration in milliseconds using existing 13-locale unit keys.
 * Sub-second (< 1000ms) renders as "<1s" / "<1秒".
 */
export const formatStepDuration = (durationMs: number, t: DurationTranslator): string => {
  if (typeof durationMs !== 'number' || !Number.isFinite(durationMs)) {
    return '';
  }
  const clamped = Math.max(0, durationMs);
  const sUnit = t('common.unit.second_short', { defaultValue: 's' });
  const mUnit = t('common.unit.minute_short', { defaultValue: 'm' });

  if (clamped < 1000) {
    return `<1${sUnit}`;
  }

  const totalSeconds = Math.floor(clamped / 1000);
  if (totalSeconds < 60) {
    return `${totalSeconds}${sUnit}`;
  }

  const minutes = Math.floor(totalSeconds / 60);
  const remainingSeconds = totalSeconds % 60;
  return `${minutes}${mUnit} ${remainingSeconds}${sUnit}`;
};

/**
 * Format a start-to-end time range in local time.
 * Falls back to start-only when endMs is absent or falls in the same formatted second.
 */
export const formatStepTimeRange = (startMs: number, endMs?: number, nowMs = Date.now()): string => {
  if (!isValidTimestampMs(startMs)) {
    return '';
  }
  const startText = formatMessageTimestamp(startMs, nowMs);
  if (!isValidTimestampMs(endMs)) {
    return startText;
  }

  const effectiveEndMs = Math.max(startMs, endMs);
  const startDate = new Date(startMs);
  const endDate = new Date(effectiveEndMs);
  const sameDay = isSameLocalDay(startDate, endDate);

  if (sameDay && formatClockHms(startDate) === formatClockHms(endDate)) {
    return startText;
  }

  const endText = sameDay ? formatClockHms(endDate) : formatMonthDayHms(endDate);
  return `${startText} – ${endText}`;
};

/**
 * Aggregate earliest valid start and latest valid completion across steps.
 * Returns undefined completedAt/durationMs when any step is running or all steps lack end times.
 */
export const aggregateStepTimings = (timings: StepTimingInfo[]): StepTimingInfo => {
  let startedAt: number | undefined;
  let completedAt: number | undefined;
  let isRunning = false;

  for (const timing of timings) {
    if (isValidTimestampMs(timing.startedAt)) {
      startedAt = startedAt === undefined ? timing.startedAt : Math.min(startedAt, timing.startedAt);
    }
    if (timing.isRunning) {
      isRunning = true;
    }
    if (isValidTimestampMs(timing.completedAt)) {
      completedAt = completedAt === undefined ? timing.completedAt : Math.max(completedAt, timing.completedAt);
    } else if (isValidTimestampMs(timing.startedAt) && resolveNonNegativeNumber(timing.durationMs) !== undefined) {
      const derivedEnd = timing.startedAt + timing.durationMs!;
      completedAt = completedAt === undefined ? derivedEnd : Math.max(completedAt, derivedEnd);
    }
  }

  if (isRunning) {
    return {
      startedAt,
      completedAt: undefined,
      durationMs: undefined,
      isRunning: true,
    };
  }

  const durationMs =
    startedAt !== undefined && completedAt !== undefined ? Math.max(0, completedAt - startedAt) : undefined;

  return {
    startedAt,
    completedAt,
    durationMs,
    isRunning: false,
  };
};

export const getNormalizedToolTiming = (item: NormalizedToolCall): StepTimingInfo => {
  const startedAt = resolveValidTimestampMs(item.startedAt);
  const completedAt = resolveValidTimestampMs(item.completedAt);
  const durationMs =
    resolveNonNegativeNumber(item.durationMs) ??
    (startedAt !== undefined && completedAt !== undefined ? Math.max(0, completedAt - startedAt) : undefined);

  return {
    startedAt,
    completedAt,
    durationMs,
    isRunning: item.status === 'running' && completedAt === undefined,
  };
};

export const getToolGroupEntryTiming = (
  entry: IMessageToolGroup['content'][number],
  fallbackCreatedAt?: number
): StepTimingInfo => {
  const startedAt =
    resolveValidTimestampMs((entry as { started_at?: unknown }).started_at) ??
    resolveValidTimestampMs(fallbackCreatedAt);
  const completedAt = resolveValidTimestampMs((entry as { completed_at?: unknown }).completed_at);
  const durationMs =
    startedAt !== undefined && completedAt !== undefined ? Math.max(0, completedAt - startedAt) : undefined;
  const isRunning = (entry.status === 'Executing' || entry.status === 'Confirming') && completedAt === undefined;

  return {
    startedAt,
    completedAt,
    durationMs,
    isRunning,
  };
};

export interface TextMessageTimingOptions {
  /** True when this message is the actively streaming assistant text of a live turn. */
  isActiveTurnText?: boolean;
}

export const getTextMessageTiming = (message: IMessageText, options?: TextMessageTimingOptions): StepTimingInfo => {
  const content = message.content as { started_at?: unknown; completed_at?: unknown };
  const authoritativeStartedAt = resolveValidTimestampMs(content?.started_at);
  const startedAt = authoritativeStartedAt ?? resolveValidTimestampMs(message.created_at);
  const completedAt = resolveValidTimestampMs(content?.completed_at);
  const durationMs =
    startedAt !== undefined && completedAt !== undefined ? Math.max(0, completedAt - startedAt) : undefined;
  const isTerminalStatus = message.status === 'finish' || message.status === 'error';
  const isRunning =
    completedAt === undefined &&
    !isTerminalStatus &&
    (message.status === 'work' || (Boolean(options?.isActiveTurnText) && authoritativeStartedAt !== undefined));

  return {
    startedAt,
    completedAt,
    durationMs,
    isRunning,
  };
};

export const getThinkingMessageTiming = (message: IMessageThinking): StepTimingInfo => {
  const content = message.content as {
    started_at?: unknown;
    completed_at?: unknown;
    duration?: unknown;
    duration_ms?: unknown;
    status?: string;
  };
  const startedAt = resolveValidTimestampMs(content?.started_at) ?? resolveValidTimestampMs(message.created_at);
  const explicitDuration = resolveNonNegativeNumber(content?.duration ?? content?.duration_ms);
  const explicitCompletedAt = resolveValidTimestampMs(content?.completed_at);
  const completedAt =
    explicitCompletedAt ??
    (startedAt !== undefined && explicitDuration !== undefined ? startedAt + explicitDuration : undefined);
  const durationMs =
    explicitDuration ??
    (startedAt !== undefined && completedAt !== undefined ? Math.max(0, completedAt - startedAt) : undefined);

  return {
    startedAt,
    completedAt,
    durationMs,
    isRunning: content?.status !== 'done',
  };
};

export const getToolCallMessageTiming = (message: IMessageToolCall): StepTimingInfo => {
  const normalized = normalizeToolCall(message);
  if (normalized) {
    return getNormalizedToolTiming(normalized);
  }
  const content = message.content as { started_at?: unknown; completed_at?: unknown; status?: string };
  const startedAt = resolveValidTimestampMs(content?.started_at) ?? resolveValidTimestampMs(message.created_at);
  const completedAt = resolveValidTimestampMs(content?.completed_at);
  return {
    startedAt,
    completedAt,
    durationMs: startedAt !== undefined && completedAt !== undefined ? Math.max(0, completedAt - startedAt) : undefined,
    isRunning: content?.status === 'running' && completedAt === undefined,
  };
};

export const getAcpToolCallMessageTiming = (message: IMessageAcpToolCall): StepTimingInfo => {
  const normalized = normalizeAcpToolCall(message);
  if (normalized) {
    return getNormalizedToolTiming(normalized);
  }
  const update = message.content?.update as
    | { started_at?: unknown; completed_at?: unknown; status?: string }
    | undefined;
  const startedAt = resolveValidTimestampMs(update?.started_at) ?? resolveValidTimestampMs(message.created_at);
  const completedAt = resolveValidTimestampMs(update?.completed_at);
  return {
    startedAt,
    completedAt,
    durationMs: startedAt !== undefined && completedAt !== undefined ? Math.max(0, completedAt - startedAt) : undefined,
    isRunning: update?.status === 'in_progress' && completedAt === undefined,
  };
};

export const getMessageTiming = (message: TMessage): StepTimingInfo => {
  switch (message.type) {
    case 'text':
      return getTextMessageTiming(message);
    case 'thinking':
      return getThinkingMessageTiming(message);
    case 'tool_call':
      return getToolCallMessageTiming(message);
    case 'acp_tool_call':
      return getAcpToolCallMessageTiming(message);
    case 'tool_group': {
      const entries = Array.isArray(message.content) ? normalizeToolGroup(message) : [];
      if (entries.length > 0) {
        return aggregateStepTimings(entries.map(getNormalizedToolTiming));
      }
      return {
        startedAt: resolveValidTimestampMs(message.created_at),
        completedAt: undefined,
        durationMs: undefined,
        isRunning: false,
      };
    }
    default:
      return {
        startedAt: resolveValidTimestampMs(message.created_at),
        completedAt: undefined,
        durationMs: undefined,
        isRunning: false,
      };
  }
};

export const isWriteFileToolGroupEntry = (
  entry: IMessageToolGroup['content'][number]
): entry is Omit<IMessageToolGroup['content'][number], 'result_display'> & {
  result_display: { file_diff: string; file_name: string };
} =>
  entry.name === 'WriteFile' &&
  typeof entry.result_display === 'object' &&
  entry.result_display !== null &&
  'file_diff' in entry.result_display &&
  typeof entry.result_display.file_diff === 'string' &&
  entry.result_display.file_diff.length > 0 &&
  'file_name' in entry.result_display &&
  typeof entry.result_display.file_name === 'string';

/**
 * Single-pass timing aggregator for WriteFile tool_group entries across one or more
 * source messages (deduplicating repeated message IDs and filtering to WriteFile entries).
 */
export const aggregateWriteFileToolGroupTiming = (messages: readonly IMessageToolGroup[]): StepTimingInfo => {
  const seenIds = new Set<string>();
  const timings: StepTimingInfo[] = [];

  for (const message of messages) {
    if (message.id) {
      if (seenIds.has(message.id)) {
        continue;
      }
      seenIds.add(message.id);
    }
    if (!Array.isArray(message.content)) {
      continue;
    }
    for (const entry of message.content) {
      if (isWriteFileToolGroupEntry(entry)) {
        timings.push(getToolGroupEntryTiming(entry, message.created_at));
      }
    }
  }

  return aggregateStepTimings(timings);
};
