/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React from 'react';
import { act, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import StepTimingBadge from '@/renderer/pages/conversation/Messages/components/StepTimingBadge';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: { defaultValue?: string }) => {
      if (key === 'common.unit.second_short') return 's';
      if (key === 'common.unit.minute_short') return 'm';
      return options?.defaultValue ?? key;
    },
  }),
}));

const localTime = (hour: number, minute: number, second: number, ms = 0) =>
  new Date(2026, 11, 22, hour, minute, second, ms).getTime();

describe('StepTimingBadge', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
  });

  it('ticks every second while running and freezes + clears its timer upon completion', () => {
    const startedAt = localTime(22, 18, 1);
    vi.setSystemTime(startedAt + 200);

    const { rerender } = render(<StepTimingBadge startedAt={startedAt} isRunning mode='point' />);

    const badge = screen.getByTestId('step-timing-badge');
    expect(badge).toHaveTextContent('22:18:01 · <1s');
    expect(badge.className).not.toContain('opacity-0');
    expect(badge.className).not.toContain('group-hover:opacity-100');
    expect(vi.getTimerCount()).toBe(1);

    act(() => {
      vi.advanceTimersByTime(3_000);
    });
    expect(badge).toHaveTextContent('22:18:01 · 3s');

    // Freeze at terminal state (completedAt = +7s)
    rerender(<StepTimingBadge startedAt={startedAt} completedAt={startedAt + 7_000} isRunning={false} mode='range' />);
    expect(badge).toHaveTextContent('22:18:01 – 22:18:08 · 7s');
    expect(vi.getTimerCount()).toBe(0);

    // Further clock advancement must not mutate frozen text
    act(() => {
      vi.advanceTimersByTime(10_000);
    });
    expect(badge).toHaveTextContent('22:18:01 – 22:18:08 · 7s');
  });

  it('clears the local interval immediately when unmounted while running', () => {
    const startedAt = localTime(22, 18, 1);
    vi.setSystemTime(startedAt + 1_000);

    const { unmount } = render(<StepTimingBadge startedAt={startedAt} isRunning />);
    expect(vi.getTimerCount()).toBe(1);

    unmount();
    expect(vi.getTimerCount()).toBe(0);
  });

  it('renders start timestamp only without fabricating 0s or starting timers for historical messages missing completedAt', () => {
    const startedAt = localTime(22, 18, 1);
    vi.setSystemTime(localTime(22, 25, 0));

    render(<StepTimingBadge startedAt={startedAt} isRunning={false} mode='range' />);

    const badge = screen.getByTestId('step-timing-badge');
    expect(badge).toHaveTextContent(/^22:18:01$/);
    expect(badge.textContent).not.toContain('0s');
    expect(badge.textContent).not.toContain('<1s');
    expect(vi.getTimerCount()).toBe(0);
  });
});
