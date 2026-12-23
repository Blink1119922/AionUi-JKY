/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { useCallback, useLayoutEffect, useState } from 'react';
import { useLatestCallback } from '@renderer/hooks/ui/useLatestRef';

export const QUOTA_REFRESH_INTERVALS = [0, 1, 3, 5] as const;
export type QuotaRefreshInterval = (typeof QUOTA_REFRESH_INTERVALS)[number];
type QuotaRefreshReason = 'open' | 'manual' | 'automatic';

type QuotaAutoRefreshOptions = {
  active: boolean;
  refresh: (reason: QuotaRefreshReason) => Promise<void>;
};

const STORAGE_KEY = 'aionui:quota-auto-refresh-minutes';
const MILLISECONDS_PER_MINUTE = 60_000;

// A refresh can outlive its panel. Suppress timer ticks across panel mounts while any refresh is pending.
let pendingRefreshes = 0;

function readInterval(): QuotaRefreshInterval {
  try {
    const saved = localStorage.getItem(STORAGE_KEY);
    return QUOTA_REFRESH_INTERVALS.find((minutes) => String(minutes) === saved) ?? 0;
  } catch {
    return 0;
  }
}

/**
 * Polls the existing quota refresh action while the panel and document are visible.
 * Wire existing open and manual actions to refreshNow so timer ticks wait for those actions too.
 * Each explicit action runs its own callback to receive the result. Quota transport owns request deduplication.
 * The callback must settle after all quota requests finish.
 */
export function useQuotaAutoRefresh({ active, refresh }: QuotaAutoRefreshOptions) {
  const [intervalMinutes, setPreference] = useState(readInterval);

  const setIntervalMinutes = useCallback((minutes: QuotaRefreshInterval) => {
    setPreference(minutes);
    try {
      localStorage.setItem(STORAGE_KEY, String(minutes));
    } catch {
      // The current choice remains usable when browser storage is unavailable.
    }
  }, []);

  const runRefresh = useLatestCallback(async (reason: QuotaRefreshReason) => {
    pendingRefreshes += 1;
    try {
      await refresh(reason);
    } finally {
      pendingRefreshes -= 1;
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
          if (document.visibilityState === 'visible' && pendingRefreshes === 0) {
            void runRefresh('automatic').catch(() => {
              // The panel owns error presentation. The next tick can try again.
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
