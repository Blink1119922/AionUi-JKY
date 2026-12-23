/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { isBackendHttpError } from '@/common/adapter/httpBridge';
import { backgroundTasks } from '@/common/adapter/ipcBridge';
import type {
  BackgroundTaskDetailResponse,
  BackgroundTasksStatusResponse,
  BackgroundTaskSpec,
  BackgroundTaskSummaryResponse,
} from '@/common/types/backgroundTasks';
import { extractBackgroundTaskConfirmationError } from '@renderer/pages/backgroundTasks/backgroundTaskUtils';

const electron = vi.hoisted(() => ({
  exposeInMainWorld: vi.fn(),
  invoke: vi.fn(),
  sendSync: vi.fn(),
  on: vi.fn(),
  off: vi.fn(),
}));

vi.mock('electron', () => ({
  ipcRenderer: {
    invoke: electron.invoke,
    sendSync: electron.sendSync,
    on: electron.on,
    off: electron.off,
  },
  contextBridge: { exposeInMainWorld: electron.exposeInMainWorld },
  webUtils: { getPathForFile: vi.fn() },
}));
vi.mock('@sentry/electron/preload', () => ({}));

const sampleSummary: BackgroundTaskSummaryResponse = {
  overallLevel: 'YELLOW',
  counts: { total: 6, green: 4, yellow: 1, red: 0, inactive: 1 },
  generatedAt: '2026-12-02T10:00:00Z',
  stale: false,
};

const sampleSpec: BackgroundTaskSpec = {
  id: 'custom/task 1',
  name: 'Custom Monitor',
  description: 'Check local service health',
  enabled: true,
  mode: 'scheduled',
  probes: [{ kind: 'command', program: 'python', args: ['-V'], timeoutMs: 5000 }],
  actions: {},
};

const sampleStatus: BackgroundTasksStatusResponse = {
  schemaVersion: 1,
  revision: 3,
  generatedAt: '2026-12-02T10:00:00Z',
  overallLevel: 'YELLOW',
  counts: { total: 1, green: 0, yellow: 1, red: 0, inactive: 0 },
  tasks: [
    {
      id: sampleSpec.id,
      name: sampleSpec.name,
      mode: 'scheduled',
      level: 'YELLOW',
      status: 'degraded',
      summary: 'Last check delayed',
      lastRunAt: '2026-12-02T09:00:00Z',
      nextRunAt: '2026-12-02T11:00:00Z',
      alerts: ['Delay exceeded threshold'],
      actions: {
        runNow: { available: true, requiresConfirm: true, confirmWarning: 'Will trigger immediate run' },
      },
    },
  ],
};

const sampleDetail: BackgroundTaskDetailResponse = {
  ...sampleStatus.tasks[0],
  spec: sampleSpec,
  probeResults: [{ kind: 'command', level: 'YELLOW', summary: 'Slow response' }],
  scheduledTasks: [],
  recentRuns: [],
};

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
}

describe('backgroundTasks HTTP bridge across Desktop and WebUI', () => {
  const fetchMock = vi.fn<typeof fetch>();

  beforeEach(() => {
    fetchMock.mockReset();
    electron.exposeInMainWorld.mockReset();
    vi.stubGlobal('fetch', fetchMock);
  });

  afterEach(() => {
    vi.unstubAllEnvs();
    vi.unstubAllGlobals();
  });

  it('routes all background-tasks endpoints to AionCore /api/background-tasks/* in Desktop mode', async () => {
    vi.stubGlobal('window', { __backendPort: 18923 });
    fetchMock
      .mockResolvedValueOnce(jsonResponse({ success: true, data: sampleSummary }))
      .mockResolvedValueOnce(jsonResponse({ success: true, data: sampleStatus }))
      .mockResolvedValueOnce(jsonResponse({ success: true, data: sampleStatus }))
      .mockResolvedValueOnce(jsonResponse({ success: true, data: sampleStatus }))
      .mockResolvedValueOnce(jsonResponse({ success: true, data: sampleDetail }))
      .mockResolvedValueOnce(jsonResponse({ success: true, data: { revision: 4 } }))
      .mockResolvedValueOnce(jsonResponse({ success: true, data: { revision: 5 } }))
      .mockResolvedValueOnce(jsonResponse({ success: true, data: { deleted: true } }))
      .mockResolvedValueOnce(jsonResponse({ success: true, data: { added: ['jky_backup'] } }))
      .mockResolvedValueOnce(jsonResponse({ success: true, data: { ok: true } }));

    expect(await backgroundTasks.summary.invoke()).toEqual(sampleSummary);
    expect(await backgroundTasks.status.invoke()).toEqual(sampleStatus);
    expect(await backgroundTasks.refresh.invoke()).toEqual(sampleStatus);
    expect(await backgroundTasks.refresh.invoke({ id: 'jky_backup' })).toEqual(sampleStatus);
    expect(await backgroundTasks.getTask.invoke({ id: 'custom/task 1' })).toEqual(sampleDetail);
    expect(await backgroundTasks.createTask.invoke({ spec: sampleSpec, expectedRevision: 3 })).toEqual({ revision: 4 });
    expect(
      await backgroundTasks.updateTask.invoke({ id: 'custom/task 1', spec: sampleSpec, expectedRevision: 4 })
    ).toEqual({
      revision: 5,
    });
    expect(await backgroundTasks.deleteTask.invoke({ id: 'custom/task 1', expectedRevision: 5 })).toEqual({
      deleted: true,
    });
    expect(await backgroundTasks.resetSeed.invoke({ expectedRevision: 6 })).toEqual({ added: ['jky_backup'] });
    expect(await backgroundTasks.runAction.invoke({ id: 'hot_state_mirror', action: 'pause', confirm: true })).toEqual({
      ok: true,
    });

    expect(fetchMock.mock.calls.map(([url, init]) => [url, init?.method, init?.body])).toEqual([
      ['http://127.0.0.1:18923/api/background-tasks/summary', 'GET', undefined],
      ['http://127.0.0.1:18923/api/background-tasks/status', 'GET', undefined],
      ['http://127.0.0.1:18923/api/background-tasks/refresh', 'POST', '{}'],
      ['http://127.0.0.1:18923/api/background-tasks/refresh', 'POST', '{"id":"jky_backup"}'],
      ['http://127.0.0.1:18923/api/background-tasks/tasks/custom%2Ftask%201', 'GET', undefined],
      [
        'http://127.0.0.1:18923/api/background-tasks/tasks',
        'POST',
        JSON.stringify({ spec: sampleSpec, expectedRevision: 3 }),
      ],
      [
        'http://127.0.0.1:18923/api/background-tasks/tasks/custom%2Ftask%201',
        'PUT',
        JSON.stringify({ spec: sampleSpec, expectedRevision: 4 }),
      ],
      [
        'http://127.0.0.1:18923/api/background-tasks/tasks/custom%2Ftask%201',
        'DELETE',
        JSON.stringify({ expectedRevision: 5 }),
      ],
      [
        'http://127.0.0.1:18923/api/background-tasks/registry/reset-seed',
        'POST',
        JSON.stringify({ expectedRevision: 6 }),
      ],
      [
        'http://127.0.0.1:18923/api/background-tasks/tasks/hot_state_mirror/actions/pause',
        'POST',
        JSON.stringify({ confirm: true }),
      ],
    ]);
  });

  it('fetches /api/background-tasks/tasks/periodic_governance_retro even when snapshots carry malformed {} timestamps', async () => {
    vi.stubGlobal('window', { __backendPort: 18923 });
    const periodicCrashDetail = {
      ...sampleDetail,
      id: 'periodic_governance_retro',
      name: '周期治理与回顾',
      scheduledTasks: [
        {
          uri: '\\AIMaintenance\\WeeklyGovernanceRetro',
          state: 'Ready',
          last_run_time: null,
          next_run_time: '2026-12-13T10:00:00+08:00',
          last_task_result: 267011,
        },
        {
          uri: '\\AIMaintenance\\WeeklyGovernanceRetro',
          state: 'Ready',
          lastRunAt: {},
          nextRunAt: {},
          lastTaskResult: 267011,
        },
      ],
    };
    fetchMock.mockResolvedValueOnce(jsonResponse({ success: true, data: periodicCrashDetail }));

    const result = await backgroundTasks.getTask.invoke({ id: 'periodic_governance_retro' });
    expect(fetchMock).toHaveBeenCalledWith(
      'http://127.0.0.1:18923/api/background-tasks/tasks/periodic_governance_retro',
      expect.objectContaining({ method: 'GET' })
    );
    expect(result).toEqual(periodicCrashDetail);
  });

  it('uses same-origin URLs in WebUI mode and parses 428 confirmation payload cleanly', async () => {
    vi.stubGlobal('window', { location: { protocol: 'http:', host: '127.0.0.1:25808' } });
    vi.stubGlobal('document', {});

    fetchMock.mockResolvedValueOnce(jsonResponse(sampleSummary)).mockResolvedValueOnce(
      jsonResponse(
        {
          code: 'BACKGROUND_TASK_CONFIRMATION_REQUIRED',
          error: 'Confirmation required before pausing resident task',
          details: {
            warning: '暂停计划任务仅停用开机自启与保活，不会强行终止当前正在运行的常驻镜像守护进程',
            currentState: { taskState: 'Ready', daemonRunning: true },
          },
        },
        428
      )
    );

    expect(await backgroundTasks.summary.invoke()).toEqual(sampleSummary);
    expect(fetchMock).toHaveBeenNthCalledWith(
      1,
      '/api/background-tasks/summary',
      expect.objectContaining({ method: 'GET' })
    );

    let caught: unknown;
    try {
      await backgroundTasks.runAction.invoke({ id: 'hot_state_mirror', action: 'pause' });
    } catch (error) {
      caught = error;
    }

    expect(isBackendHttpError(caught)).toBe(true);
    const confirmation = extractBackgroundTaskConfirmationError(caught);
    expect(confirmation).toEqual({
      code: 'BACKGROUND_TASK_CONFIRMATION_REQUIRED',
      warning: '暂停计划任务仅停用开机自启与保活，不会强行终止当前正在运行的常驻镜像守护进程',
      currentState: { taskState: 'Ready', daemonRunning: true },
    });
  });

  it('does not expose any legacy electronAPI.backgroundTasks IPC shim in preload', async () => {
    electron.sendSync.mockReturnValue(18923);
    await import('@/preload/main');
    const exposed = electron.exposeInMainWorld.mock.calls.find(([key]) => key === 'electronAPI')?.[1] as
      | Record<string, unknown>
      | undefined;
    expect(exposed).toBeDefined();
    expect(exposed?.backgroundTasks).toBeUndefined();
  });
});
