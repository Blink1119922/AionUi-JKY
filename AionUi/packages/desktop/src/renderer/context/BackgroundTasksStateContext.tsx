/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState } from 'react';
import { backgroundTasks } from '@/common/adapter/ipcBridge';
import type { BackgroundTasksStatusResponse, BackgroundTaskSummaryResponse } from '@/common/types/backgroundTasks';
import {
  useBackgroundTasksAutoRefresh,
  type BackgroundTasksRefreshInterval,
  type BackgroundTasksRefreshReason,
} from '@renderer/pages/backgroundTasks/useBackgroundTasksAutoRefresh';

export type { BackgroundTasksRefreshInterval, BackgroundTasksRefreshReason };

export type BackgroundTasksStateValue = {
  summary: BackgroundTaskSummaryResponse | undefined;
  status: BackgroundTasksStatusResponse | undefined;
  loading: boolean;
  failed: boolean;
  errorMessage: string | null;
  intervalMinutes: BackgroundTasksRefreshInterval;
  setIntervalMinutes: (minutes: BackgroundTasksRefreshInterval) => void;
  refreshNow: (
    reason?: BackgroundTasksRefreshReason,
    taskId?: string
  ) => Promise<BackgroundTasksStatusResponse | undefined>;
  loadStatus: (options?: {
    forceRefresh?: boolean;
    taskId?: string;
  }) => Promise<BackgroundTasksStatusResponse | undefined>;
  applyStatus: (nextStatus: BackgroundTasksStatusResponse) => void;
};

const BackgroundTasksStateContext = createContext<BackgroundTasksStateValue | null>(null);

function summaryFromStatus(status: BackgroundTasksStatusResponse): BackgroundTaskSummaryResponse {
  return {
    overallLevel: status.overallLevel,
    counts: status.counts,
    generatedAt: status.generatedAt ?? null,
    stale: false,
  };
}

function getErrorText(error: unknown): string {
  if (error instanceof Error && error.message) return error.message;
  return String(error ?? '');
}

function getBackgroundTasksBridge() {
  try {
    return backgroundTasks;
  } catch {
    return undefined;
  }
}

export const BackgroundTasksStateProvider: React.FC<{ children: React.ReactNode }> = ({ children }) => {
  const [summary, setSummary] = useState<BackgroundTaskSummaryResponse>();
  const [status, setStatus] = useState<BackgroundTasksStatusResponse>();
  const [loading, setLoading] = useState(false);
  const [failed, setFailed] = useState(false);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);

  const globalSeqRef = useRef(0);
  const statusSeqRef = useRef(0);
  const appliedSummarySeqRef = useRef(0);
  const statusInFlightRef = useRef(false);
  const statusLoadedRef = useRef(false);
  const coldStartWakeAttemptedRef = useRef(false);
  const pendingTaskIdRef = useRef<string | undefined>(undefined);
  const lastManualRefreshResultRef = useRef<BackgroundTasksStatusResponse | undefined>(undefined);

  const fetchStatus = useCallback(
    async (forceRefresh: boolean, taskId?: string): Promise<BackgroundTasksStatusResponse | undefined> => {
      const bridgeApi = getBackgroundTasksBridge();
      const invoke = forceRefresh ? bridgeApi?.refresh?.invoke : bridgeApi?.status?.invoke;
      if (typeof invoke !== 'function') {
        return undefined;
      }
      const seq = ++globalSeqRef.current;
      const statusSeq = ++statusSeqRef.current;
      statusInFlightRef.current = true;
      setLoading(true);
      setFailed(false);
      setErrorMessage(null);
      try {
        const result = forceRefresh
          ? await bridgeApi!.refresh.invoke(taskId ? { id: taskId } : {})
          : await bridgeApi!.status.invoke();
        if (statusSeq === statusSeqRef.current && result) {
          statusLoadedRef.current = true;
          if (result.generatedAt) {
            coldStartWakeAttemptedRef.current = false;
          }
          setStatus(result);
          if (seq >= appliedSummarySeqRef.current) {
            appliedSummarySeqRef.current = seq;
            setSummary(summaryFromStatus(result));
          }
          return result;
        }
        return undefined;
      } catch (error) {
        if (statusSeq === statusSeqRef.current) {
          setFailed(true);
          setErrorMessage(getErrorText(error));
        }
        return undefined;
      } finally {
        if (statusSeq === statusSeqRef.current) {
          statusInFlightRef.current = false;
        }
        if (seq === globalSeqRef.current) {
          setLoading(false);
        }
      }
    },
    []
  );

  const fetchSummary = useCallback(async (reason: BackgroundTasksRefreshReason) => {
    const bridgeApi = getBackgroundTasksBridge();
    const invokeSummary = bridgeApi?.summary?.invoke;
    if (typeof invokeSummary !== 'function') {
      return;
    }
    // If a child page already kicked off a full status load during mount, skip the redundant lightweight summary.
    if (reason === 'open' && (statusInFlightRef.current || statusLoadedRef.current)) {
      return;
    }
    const seq = ++globalSeqRef.current;
    let activeSeq = seq;
    setLoading(true);
    setFailed(false);
    setErrorMessage(null);
    try {
      const result = await invokeSummary();
      if (seq >= appliedSummarySeqRef.current && result) {
        appliedSummarySeqRef.current = seq;
        setSummary(result);
        if (result.generatedAt !== null) {
          coldStartWakeAttemptedRef.current = false;
        } else if (
          result.stale === true &&
          seq === globalSeqRef.current &&
          !statusInFlightRef.current &&
          !statusLoadedRef.current &&
          !coldStartWakeAttemptedRef.current &&
          typeof bridgeApi?.status?.invoke === 'function'
        ) {
          // Core cold start spawns an async first sample and immediately returns a stale placeholder with
          // generatedAt=null. Perform a single summary-only read-only status read (guarded by sequence refs)
          // so expanded and collapsed sider indicators converge to the real RED/YELLOW state even when polling
          // is off, without marking the full /background-tasks page status as loaded.
          coldStartWakeAttemptedRef.current = true;
          const wakeSeq = ++globalSeqRef.current;
          activeSeq = wakeSeq;
          const wakeStatus = await bridgeApi.status.invoke();
          if (wakeStatus && wakeSeq >= appliedSummarySeqRef.current) {
            appliedSummarySeqRef.current = wakeSeq;
            if (wakeStatus.generatedAt) {
              coldStartWakeAttemptedRef.current = false;
            }
            setSummary(summaryFromStatus(wakeStatus));
          }
        }
      }
    } catch (error) {
      if (activeSeq >= appliedSummarySeqRef.current) {
        setFailed(true);
        setErrorMessage(getErrorText(error));
      }
    } finally {
      if (activeSeq === globalSeqRef.current) {
        setLoading(false);
      }
    }
  }, []);

  const {
    intervalMinutes,
    setIntervalMinutes,
    refreshNow: runAutoRefresh,
  } = useBackgroundTasksAutoRefresh({
    active: true,
    refresh: async (reason) => {
      const taskId = pendingTaskIdRef.current;
      pendingTaskIdRef.current = undefined;
      if (reason === 'open') {
        await fetchSummary('open');
        return;
      }
      if (reason === 'manual') {
        lastManualRefreshResultRef.current = await fetchStatus(true, taskId);
        return;
      }
      // Automatic polling: refresh full status if the monitor page has been loaded, otherwise stay lightweight with summary.
      if (statusLoadedRef.current) {
        await fetchStatus(true);
      } else {
        await fetchSummary('automatic');
      }
    },
  });

  useEffect(() => {
    void runAutoRefresh('open');
    return () => {
      globalSeqRef.current += 1;
      statusSeqRef.current += 1;
      appliedSummarySeqRef.current = globalSeqRef.current;
      statusInFlightRef.current = false;
      coldStartWakeAttemptedRef.current = false;
    };
  }, [runAutoRefresh]);

  const refreshNow = useCallback(
    async (
      reason: BackgroundTasksRefreshReason = 'manual',
      taskId?: string
    ): Promise<BackgroundTasksStatusResponse | undefined> => {
      pendingTaskIdRef.current = taskId;
      lastManualRefreshResultRef.current = undefined;
      await runAutoRefresh(reason);
      return lastManualRefreshResultRef.current;
    },
    [runAutoRefresh]
  );

  const loadStatus = useCallback(
    async (options?: {
      forceRefresh?: boolean;
      taskId?: string;
    }): Promise<BackgroundTasksStatusResponse | undefined> => {
      return fetchStatus(Boolean(options?.forceRefresh), options?.taskId);
    },
    [fetchStatus]
  );

  const applyStatus = useCallback((nextStatus: BackgroundTasksStatusResponse) => {
    const seq = ++globalSeqRef.current;
    statusSeqRef.current += 1;
    appliedSummarySeqRef.current = seq;
    statusInFlightRef.current = false;
    statusLoadedRef.current = true;
    setLoading(false);
    setFailed(false);
    setErrorMessage(null);
    setStatus(nextStatus);
    setSummary(summaryFromStatus(nextStatus));
  }, []);

  const value = useMemo<BackgroundTasksStateValue>(
    () => ({
      summary,
      status,
      loading,
      failed,
      errorMessage,
      intervalMinutes,
      setIntervalMinutes,
      refreshNow,
      loadStatus,
      applyStatus,
    }),
    [
      summary,
      status,
      loading,
      failed,
      errorMessage,
      intervalMinutes,
      setIntervalMinutes,
      refreshNow,
      loadStatus,
      applyStatus,
    ]
  );

  return <BackgroundTasksStateContext.Provider value={value}>{children}</BackgroundTasksStateContext.Provider>;
};

export function useOptionalBackgroundTasksState(): BackgroundTasksStateValue | null {
  return useContext(BackgroundTasksStateContext);
}

export function useBackgroundTasksState(): BackgroundTasksStateValue {
  const context = useContext(BackgroundTasksStateContext);
  if (!context) {
    throw new Error('useBackgroundTasksState must be used within a BackgroundTasksStateProvider');
  }
  return context;
}
