/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { useCallback, useLayoutEffect, useRef, useState } from 'react';
import { useLatestCallback } from '@renderer/hooks/ui/useLatestRef';

export const BACKGROUND_TASKS_REFRESH_INTERVALS = [0, 1, 3, 5] as const;
export type BackgroundTasksRefreshInterval = (typeof BACKGROUND_TASKS_REFRESH_INTERVALS)[number];
export type BackgroundTasksRefreshReason = 'open' | 'manual' | 'automatic';

type BackgroundTasksAutoRefreshOptions = {
  active: boolean;
  refresh: (reason: BackgroundTasksRefreshReason) => Promise<void>;
};

const STORAGE_KEY = 'aionui:background-tasks-auto-refresh-minutes';
const MILLISECONDS_PER_MINUTE = 60_000;

function readInterval(): BackgroundTasksRefreshInterval {
  try {
    const saved = localStorage.getItem(STORAGE_KEY);
    return BACKGROUND_TASKS_REFRESH_INTERVALS.find((minutes) => String(minutes) === saved) ?? 0;
  } catch {
    return 0;
  }
}

/**
 * Polls background task status while the document is visible, skipping ticks while a refresh is already in flight.
 */
export function useBackgroundTasksAutoRefresh({ active, refresh }: BackgroundTasksAutoRefreshOptions) {
  const [intervalMinutes, setPreference] = useState<BackgroundTasksRefreshInterval>(readInterval);
  const pendingRefreshesRef = useRef(0);

  const setIntervalMinutes = useCallback((minutes: BackgroundTasksRefreshInterval) => {
    setPreference(minutes);
    try {
      localStorage.setItem(STORAGE_KEY, String(minutes));
    } catch {
      // Keep the selected interval in memory when browser storage is unavailable.
    }
  }, []);

  const runRefresh = useLatestCallback(async (reason: BackgroundTasksRefreshReason) => {
    pendingRefreshesRef.current += 1;
    try {
      await refresh(reason);
    } finally {
      pendingRefreshesRef.current = Math.max(0, pendingRefreshesRef.current - 1);
    }
  });

  useLayoutEffect(() => {
    if (!active || intervalMinutes === 0) return;

    let timer: number | undefined;
    const stop = () => {
      window.clearInterval(timer);
      timer = undefined;
    };
    const syncVisibility = () => {
      if (document.visibilityState !== 'visible') {
        stop();
      } else if (timer === undefined) {
        timer = window.setInterval(() => {
          if (document.visibilityState === 'visible' && pendingRefreshesRef.current === 0) {
            void runRefresh('automatic').catch(() => {
              // The context handles error state; the next tick will retry.
            });
          }
        }, intervalMinutes * MILLISECONDS_PER_MINUTE);
      }
    };

    syncVisibility();
    document.addEventListener('visibilitychange', syncVisibility);
    return () => {
      document.removeEventListener('visibilitychange', syncVisibility);
      stop();
    };
  }, [active, intervalMinutes, runRefresh]);

  return { intervalMinutes, setIntervalMinutes, refreshNow: runRefresh };
}
