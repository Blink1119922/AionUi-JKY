/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { describe, expect, it } from 'vitest';
import type { IMessageText, IMessageToolGroup } from '@/common/chat/chatLib';
import {
  aggregateStepTimings,
  aggregateWriteFileToolGroupTiming,
  formatMessageTimestamp,
  formatStepDuration,
  formatStepTimeRange,
  getTextMessageTiming,
} from '@/renderer/utils/chat/messageTime';

const makeLocalMs = (year: number, month: number, day: number, hour: number, minute: number, second: number, ms = 0) =>
  new Date(year, month - 1, day, hour, minute, second, ms).getTime();

const enT = (key: string, options?: { defaultValue?: string }) => {
  if (key === 'common.unit.second_short') return 's';
  if (key === 'common.unit.minute_short') return 'm';
  return options?.defaultValue ?? key;
};

const zhT = (key: string, options?: { defaultValue?: string }) => {
  if (key === 'common.unit.second_short') return '秒';
  if (key === 'common.unit.minute_short') return '分';
  return options?.defaultValue ?? key;
};

describe('formatMessageTimestamp', () => {
  it('formats same-day timestamps as local HH:mm:ss with zero padding', () => {
    const now = makeLocalMs(2026, 12, 22, 23, 0, 0);
    expect(formatMessageTimestamp(makeLocalMs(2026, 12, 22, 9, 5, 3), now)).toBe('09:05:03');
    expect(formatMessageTimestamp(makeLocalMs(2026, 12, 22, 22, 18, 1), now)).toBe('22:18:01');
  });

  it('formats cross-day and cross-year timestamps as local MM-DD HH:mm:ss', () => {
    const now = makeLocalMs(2026, 12, 22, 10, 0, 0);
    expect(formatMessageTimestamp(makeLocalMs(2026, 12, 21, 22, 18, 1), now)).toBe('12-21 22:18:01');
    expect(formatMessageTimestamp(makeLocalMs(2025, 12, 22, 8, 9, 10), now)).toBe('12-22 08:09:10');
  });

  it('returns empty string for missing or non-positive timestamps', () => {
    const now = makeLocalMs(2026, 12, 22, 10, 0, 0);
    expect(formatMessageTimestamp(0, now)).toBe('');
    expect(formatMessageTimestamp(-100, now)).toBe('');
    expect(formatMessageTimestamp(Number.NaN, now)).toBe('');
  });
});

describe('formatStepDuration', () => {
  it('formats sub-second, second, and minute-second durations across locales', () => {
    expect(formatStepDuration(0, enT)).toBe('<1s');
    expect(formatStepDuration(450, enT)).toBe('<1s');
    expect(formatStepDuration(999, zhT)).toBe('<1秒');
    expect(formatStepDuration(1000, enT)).toBe('1s');
    expect(formatStepDuration(4800, zhT)).toBe('4秒');
    expect(formatStepDuration(72_000, enT)).toBe('1m 12s');
    expect(formatStepDuration(72_000, zhT)).toBe('1分 12秒');
    expect(formatStepDuration(60_000, enT)).toBe('1m 0s');
  });

  it('clamps negative durations to <1s and rejects non-finite values', () => {
    expect(formatStepDuration(-50, enT)).toBe('<1s');
    expect(formatStepDuration(Number.NaN, enT)).toBe('');
  });
});

describe('formatStepTimeRange', () => {
  it('formats same-day ranges, same-second ranges, historical same-day, and cross-midnight ranges', () => {
    const now = makeLocalMs(2026, 12, 22, 23, 0, 0);
    expect(formatStepTimeRange(makeLocalMs(2026, 12, 22, 22, 18, 1), makeLocalMs(2026, 12, 22, 22, 18, 8), now)).toBe(
      '22:18:01 – 22:18:08'
    );

    expect(
      formatStepTimeRange(makeLocalMs(2026, 12, 22, 22, 18, 1, 100), makeLocalMs(2026, 12, 22, 22, 18, 1, 600), now)
    ).toBe('22:18:01');

    expect(formatStepTimeRange(makeLocalMs(2026, 12, 21, 22, 18, 1), makeLocalMs(2026, 12, 21, 22, 18, 8), now)).toBe(
      '12-21 22:18:01 – 22:18:08'
    );

    expect(formatStepTimeRange(makeLocalMs(2026, 12, 21, 23, 59, 55), makeLocalMs(2026, 12, 22, 0, 0, 5), now)).toBe(
      '12-21 23:59:55 – 12-22 00:00:05'
    );

    expect(formatStepTimeRange(makeLocalMs(2026, 12, 22, 22, 18, 1), undefined, now)).toBe('22:18:01');
  });
});

describe('aggregateStepTimings & aggregateWriteFileToolGroupTiming', () => {
  it('computes earliest start and latest finish across concurrent completed steps', () => {
    const agg = aggregateStepTimings([
      { startedAt: 10_000, completedAt: 16_000, isRunning: false },
      { startedAt: 12_000, completedAt: 15_000, isRunning: false },
      { startedAt: 11_000, completedAt: 18_500, isRunning: false },
    ]);

    expect(agg).toEqual({
      startedAt: 10_000,
      completedAt: 18_500,
      durationMs: 8_500,
      isRunning: false,
    });
  });

  it('keeps completedAt and durationMs undefined when any step is running or all historical steps lack end times', () => {
    expect(
      aggregateStepTimings([
        { startedAt: 10_000, completedAt: 13_000, isRunning: false },
        { startedAt: 13_500, completedAt: undefined, isRunning: true },
      ])
    ).toEqual({
      startedAt: 10_000,
      completedAt: undefined,
      durationMs: undefined,
      isRunning: true,
    });

    expect(
      aggregateStepTimings([
        { startedAt: 10_000, completedAt: undefined, isRunning: false },
        { startedAt: 12_000, completedAt: undefined, isRunning: false },
      ])
    ).toEqual({
      startedAt: 10_000,
      completedAt: undefined,
      durationMs: undefined,
      isRunning: false,
    });
  });

  it('aggregates only WriteFile entries across multiple tool_group messages while deduplicating message IDs', () => {
    const g1: IMessageToolGroup = {
      id: 'g1',
      conversation_id: 'c1',
      type: 'tool_group',
      created_at: 20_000,
      content: [
        {
          call_id: 'non-write-earlier',
          name: 'Shell',
          description: 'echo hi',
          render_output_as_markdown: false,
          status: 'Success',
          started_at: 10_000,
          completed_at: 40_000,
          result_display: 'hi',
        },
        {
          call_id: 'w1',
          name: 'WriteFile',
          description: 'a.ts',
          render_output_as_markdown: false,
          status: 'Success',
          started_at: 20_000,
          completed_at: 22_000,
          result_display: { file_name: 'a.ts', file_diff: '+a' },
        },
        {
          call_id: 'w2',
          name: 'WriteFile',
          description: 'b.ts',
          render_output_as_markdown: false,
          status: 'Success',
          started_at: 21_000,
          completed_at: 24_500,
          result_display: { file_name: 'b.ts', file_diff: '+b' },
        },
      ],
    };
    const g2: IMessageToolGroup = {
      id: 'g2',
      conversation_id: 'c1',
      type: 'tool_group',
      created_at: 25_000,
      content: [
        {
          call_id: 'w3',
          name: 'WriteFile',
          description: 'c.ts',
          render_output_as_markdown: false,
          status: 'Success',
          started_at: 25_000,
          completed_at: 29_000,
          result_display: { file_name: 'c.ts', file_diff: '+c' },
        },
      ],
    };

    expect(aggregateWriteFileToolGroupTiming([g1, g1, g2])).toEqual({
      startedAt: 20_000,
      completedAt: 29_000,
      durationMs: 9_000,
      isRunning: false,
    });
  });
});

describe('getTextMessageTiming (B3)', () => {
  it('treats real Core streaming content frames (started_at without status="work") as running only in an active turn', () => {
    const liveFrame: IMessageText = {
      id: 'txt-live',
      msg_id: 'seg-1',
      conversation_id: 'c1',
      type: 'text',
      position: 'left',
      created_at: 10_000,
      content: { content: 'Checking...', started_at: 10_000 },
    };

    expect(getTextMessageTiming(liveFrame, { isActiveTurnText: true })).toEqual({
      startedAt: 10_000,
      completedAt: undefined,
      durationMs: undefined,
      isRunning: true,
    });

    // Without active turn (e.g. historical row lacking completed_at), never starts ticking.
    expect(getTextMessageTiming(liveFrame)).toEqual({
      startedAt: 10_000,
      completedAt: undefined,
      durationMs: undefined,
      isRunning: false,
    });

    // Without authoritative content.started_at, even active turn does not fabricate a timer.
    const noAuthoritativeStart: IMessageText = {
      id: 'txt-legacy',
      msg_id: 'seg-legacy',
      conversation_id: 'c1',
      type: 'text',
      position: 'left',
      created_at: 10_000,
      content: { content: 'Legacy' },
    };
    expect(getTextMessageTiming(noAuthoritativeStart, { isActiveTurnText: true })).toEqual({
      startedAt: 10_000,
      completedAt: undefined,
      durationMs: undefined,
      isRunning: false,
    });

    // Closed frame stops running and computes exact duration.
    const closedFrame: IMessageText = {
      ...liveFrame,
      status: 'finish',
      content: { content: 'Checking...', started_at: 10_000, completed_at: 14_000 },
    };
    expect(getTextMessageTiming(closedFrame, { isActiveTurnText: true })).toEqual({
      startedAt: 10_000,
      completedAt: 14_000,
      durationMs: 4_000,
      isRunning: false,
    });
  });
});
