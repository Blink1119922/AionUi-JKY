/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { describe, expect, it } from 'vitest';
import type {
  BackgroundTaskDetailResponse,
  BackgroundTaskMode,
  BackgroundTaskStatusItem,
} from '@/common/types/backgroundTasks';
import {
  buildDiagnosticMarkdown,
  buildTroubleshootPrefillPrompt,
  formatAlertText,
  formatIsoDateTime,
  getModeLabelKey,
  resolveSnapshotTimestamp,
  toSafeDisplayText,
  type DiagnosticLabels,
} from '@renderer/pages/backgroundTasks/backgroundTaskUtils';

const sampleLabels: DiagnosticLabels = {
  heading: '后台任务诊断',
  taskId: '任务 ID',
  level: '健康等级',
  status: '运行状态',
  mode: '运行模式',
  summary: '摘要',
  lastRun: '上次运行',
  nextRun: '下次计划',
  alerts: '告警',
  noAlerts: '暂无告警',
  probes: '探针结果',
  scheduledTasks: '计划任务快照',
  recentRuns: '最近动作记录',
  details: '详细数据',
  troubleshootIntro: '请帮我排查以下后台任务异常：',
  troubleshootFooter: '请定位根因并给出修复建议。',
};

describe('backgroundTaskUtils runtime boundary guards', () => {
  const formatter = new Intl.DateTimeFormat('en-US', {
    dateStyle: 'medium',
    timeStyle: 'short',
    timeZone: 'UTC',
  });

  it('formatIsoDateTime returns fallback for {}, non-strings, null/undefined, and blank strings', () => {
    expect(formatIsoDateTime({}, formatter)).toBe('—');
    expect(formatIsoDateTime({ unexpected: true }, formatter)).toBe('—');
    expect(formatIsoDateTime([], formatter)).toBe('—');
    expect(formatIsoDateTime(null, formatter)).toBe('—');
    expect(formatIsoDateTime(undefined, formatter)).toBe('—');
    expect(formatIsoDateTime('', formatter)).toBe('—');
    expect(formatIsoDateTime('   \t\n ', formatter)).toBe('—');
    expect(formatIsoDateTime(1733108400000, formatter)).toBe('—');
    expect(formatIsoDateTime(true, formatter)).toBe('—');
    expect(formatIsoDateTime(Symbol('time'), formatter, 'N/A')).toBe('N/A');

    // Never leaks an object reference back into JSX
    const malformedObj = {};
    const formatted = formatIsoDateTime(malformedObj, formatter);
    expect(typeof formatted).toBe('string');
    expect(formatted).toBe('—');

    // Valid ISO timestamps (including .NET 7-digit fractional seconds & surrounding whitespace) still format cleanly
    expect(formatIsoDateTime('2026-12-02T03:00:00Z', formatter)).toBe(
      formatter.format(Date.parse('2026-12-02T03:00:00Z'))
    );
    expect(formatIsoDateTime('  2026-12-02T03:00:00.0000000Z  ', formatter)).toBe(
      formatter.format(Date.parse('2026-12-02T03:00:00.0000000Z'))
    );

    // Unparseable non-empty string degrades to trimmed plain text
    expect(formatIsoDateTime('  not-an-iso-date  ', formatter)).toBe('not-an-iso-date');
  });

  it('toSafeDisplayText converts dynamic probe values into safe plain text without [object Object] or crashes', () => {
    expect(toSafeDisplayText('Ready')).toBe('Ready');
    expect(toSafeDisplayText('  Ready  ')).toBe('Ready');
    expect(toSafeDisplayText('', '—')).toBe('—');
    expect(toSafeDisplayText('   ', '—')).toBe('—');
    expect(toSafeDisplayText(null, '—')).toBe('—');
    expect(toSafeDisplayText(undefined, '—')).toBe('—');
    expect(toSafeDisplayText(0)).toBe('0');
    expect(toSafeDisplayText(267011)).toBe('267011');
    expect(toSafeDisplayText(Number.NaN, '—')).toBe('—');
    expect(toSafeDisplayText(Number.POSITIVE_INFINITY, '—')).toBe('—');
    expect(toSafeDisplayText(false)).toBe('false');
    expect(toSafeDisplayText(true)).toBe('true');

    // Empty objects/arrays from PowerShell AutomationNull fall back cleanly
    expect(toSafeDisplayText({}, '—')).toBe('—');
    expect(toSafeDisplayText([], '—')).toBe('—');
    expect(toSafeDisplayText({ onlyUndefined: undefined }, '—')).toBe('—');

    // Non-empty objects serialize deterministically and redact sensitive keys
    const objText = toSafeDisplayText({ code: 'E_TIMEOUT', token: 'SECRET_TOKEN_023' });
    expect(objText).toContain('E_TIMEOUT');
    expect(objText).toContain('[REDACTED]');
    expect(objText).not.toContain('SECRET_TOKEN_023');
    expect(objText).not.toContain('[object Object]');

    // Circular objects & symbols/functions never throw
    const circular: Record<string, unknown> = { label: 'loop' };
    circular.self = circular;
    const circularText = toSafeDisplayText(circular, '—');
    expect(typeof circularText).toBe('string');
    expect(circularText).toContain('[truncated]');
    expect(toSafeDisplayText(Symbol('sym'), '—')).toBe('—');
    expect(toSafeDisplayText(() => 'fn', '—')).toBe('—');
  });

  it('resolveSnapshotTimestamp handles camelCase, snake_case, null, and malformed {} objects', () => {
    expect(resolveSnapshotTimestamp('2026-12-09T01:00:00Z', undefined, undefined)).toEqual({
      present: true,
      value: '2026-12-09T01:00:00Z',
    });
    expect(resolveSnapshotTimestamp(undefined, undefined, '2026-12-09T01:00:00+08:00')).toEqual({
      present: true,
      value: '2026-12-09T01:00:00+08:00',
    });
    expect(resolveSnapshotTimestamp({}, undefined, undefined)).toEqual({
      present: true,
      value: null,
    });
    expect(resolveSnapshotTimestamp(null, undefined, undefined)).toEqual({
      present: true,
      value: null,
    });
    expect(resolveSnapshotTimestamp(undefined, undefined, null)).toEqual({
      present: true,
      value: null,
    });
    // Malformed camelCase {} still falls through to valid snake_case timestamp
    expect(resolveSnapshotTimestamp({}, undefined, '2026-12-10T01:00:00+08:00')).toEqual({
      present: true,
      value: '2026-12-10T01:00:00+08:00',
    });
    // Missing everywhere -> present: false
    expect(resolveSnapshotTimestamp(undefined, undefined, undefined)).toEqual({
      present: false,
      value: null,
    });
  });

  it('buildDiagnosticMarkdown and buildTroubleshootPrefillPrompt survive malformed object fields without throwing or leaking [object Object]', () => {
    const malformedTask = {
      id: 'periodic_governance_retro',
      name: '周期治理与回顾',
      mode: {} as unknown as BackgroundTaskMode,
      level: 'YELLOW',
      status: {} as unknown as string,
      summary: {} as unknown as string,
      lastRunAt: {} as unknown as string | null,
      nextRunAt: {} as unknown as string | null,
      alerts: [{} as unknown as string, 'Bearer secretvalue12345678'],
    } as BackgroundTaskStatusItem;

    const malformedDetail = {
      ...malformedTask,
      spec: {
        id: 'periodic_governance_retro',
        name: '周期治理与回顾',
        probes: [],
        actions: {},
      },
      scheduledTasks: [
        {
          uri: '\\AIMaintenance\\WeeklyGovernanceRetro',
          state: 'Ready',
          lastRunAt: {} as unknown as string | null,
          nextRunAt: {} as unknown as string | null,
          lastTaskResult: 267011,
        },
      ],
    } as BackgroundTaskDetailResponse;

    expect(formatAlertText({} as unknown as string)).toBe('');
    expect(getModeLabelKey({} as unknown as BackgroundTaskMode)).toBe('backgroundTasks.modes.scheduled');

    const markdown = buildDiagnosticMarkdown(malformedTask, malformedDetail, sampleLabels);
    expect(markdown).toContain('periodic_governance_retro');
    expect(markdown).toContain('- **运行状态**: `—`');
    expect(markdown).toContain('- **摘要**: —');
    expect(markdown).toContain('- **上次运行**: —');
    expect(markdown).toContain('- **下次计划**: —');
    expect(markdown).toContain('Bearer [REDACTED]');
    expect(markdown).not.toContain('secretvalue12345678');
    expect(markdown).not.toContain('[object Object]');

    const prefill = buildTroubleshootPrefillPrompt(malformedTask, malformedDetail, sampleLabels);
    expect(prefill).toContain(sampleLabels.troubleshootIntro);
    expect(prefill).toContain(sampleLabels.troubleshootFooter);
    expect(prefill).not.toContain('[object Object]');
  });
});
