/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState } from 'react';
import { quota } from '@/common/adapter/ipcBridge';
import type { QuotaSnapshot } from '@/common/types/quota';
import { useQuotaAutoRefresh, type QuotaRefreshInterval } from '@renderer/pages/quota/useQuotaAutoRefresh';

export type QuotaRefreshReason = 'open' | 'manual' | 'automatic';

export type QuotaStateValue = {
  snapshot: QuotaSnapshot | undefined;
  loading: boolean;
  failed: boolean;
  intervalMinutes: QuotaRefreshInterval;
  setIntervalMinutes: (minutes: QuotaRefreshInterval) => void;
  refreshNow: (reason?: QuotaRefreshReason) => Promise<void>;
  applySnapshot: (nextSnapshot: QuotaSnapshot) => void;
};

const QuotaStateContext = createContext<QuotaStateValue | null>(null);

export const QuotaStateProvider: React.FC<{ children: React.ReactNode }> = ({ children }) => {
  const [snapshot, setSnapshot] = useState<QuotaSnapshot>();
  const [loading, setLoading] = useState(true);
  const [failed, setFailed] = useState(false);
  const requestId = useRef(0);

  const {
    intervalMinutes,
    setIntervalMinutes,
    refreshNow: runRefresh,
  } = useQuotaAutoRefresh({
    active: true,
    refresh: async (reason) => {
      const id = ++requestId.current;
      setLoading(true);
      setFailed(false);
      try {
        const result = await (reason === 'open' ? quota.get.invoke() : quota.refresh.invoke());
        if (id === requestId.current) {
          setSnapshot(result);
        }
      } catch {
        if (id === requestId.current) {
          setFailed(true);
        }
      } finally {
        if (id === requestId.current) {
          setLoading(false);
        }
      }
    },
  });

  useEffect(() => {
    void runRefresh('open');
    return () => {
      requestId.current += 1;
    };
  }, [runRefresh]);

  const refreshNow = useCallback((reason: QuotaRefreshReason = 'manual') => runRefresh(reason), [runRefresh]);

  const applySnapshot = useCallback((nextSnapshot: QuotaSnapshot) => {
    requestId.current += 1;
    setLoading(false);
    setSnapshot(nextSnapshot);
    setFailed(false);
  }, []);

  const value = useMemo<QuotaStateValue>(
    () => ({
      snapshot,
      loading,
      failed,
      intervalMinutes,
      setIntervalMinutes,
      refreshNow,
      applySnapshot,
    }),
    [snapshot, loading, failed, intervalMinutes, setIntervalMinutes, refreshNow, applySnapshot]
  );

  return <QuotaStateContext.Provider value={value}>{children}</QuotaStateContext.Provider>;
};

export function useOptionalQuotaState(): QuotaStateValue | null {
  return useContext(QuotaStateContext);
}

export function useQuotaState(): QuotaStateValue {
  const context = useContext(QuotaStateContext);
  if (!context) {
    throw new Error('useQuotaState must be used within a QuotaStateProvider');
  }
  return context;
}
