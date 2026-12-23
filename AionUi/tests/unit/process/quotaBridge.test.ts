/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { isBackendHttpError } from '@/common/adapter/httpBridge';
import { quota } from '@/common/adapter/ipcBridge';
import type { QuotaSnapshot } from '@/common/types/quota';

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

const sampleSnapshot: QuotaSnapshot = {
  accounts: [
    {
      provider: 'antigravity',
      serviceName: 'ANTIGRAVITY',
      status: 'ok',
      accountKey: 'acc-1',
      email: 'bl***k@gmail.com',
      plan: 'Google AI Pro',
      fetchedAt: 1_764_500_000_000,
      windows: [
        {
          key: 'ag_pool_gemini_5h',
          label: 'Gemini 5h',
          longLabel: 'Gemini Models',
          usedPercent: 20,
          windowSeconds: 18_000,
          resetsAt: '2026-12-01T00:00:00Z',
        },
      ],
      savedAccounts: [
        {
          accountKey: 'acc-1',
          provider: 'antigravity',
          displayAccount: 'bl***k@gmail.com',
          plan: 'Google AI Pro',
          isActive: true,
          lastActiveAt: 1_764_500_000_000,
        },
      ],
    },
  ],
  history: {},
  updatedAt: 1_764_500_000_000,
};

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
}

describe('quota HTTP bridge across Desktop and WebUI', () => {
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

  it('routes get, refresh, switchAccount, and removeAccount to AionCore /api/quota* in Desktop mode', async () => {
    vi.stubGlobal('window', { __backendPort: 18923 });
    fetchMock
      .mockResolvedValueOnce(jsonResponse({ success: true, data: sampleSnapshot }))
      .mockResolvedValueOnce(jsonResponse({ success: true, data: sampleSnapshot }))
      .mockResolvedValueOnce(jsonResponse({ success: true, data: sampleSnapshot }))
      .mockResolvedValueOnce(jsonResponse({ success: true, data: sampleSnapshot }))
      .mockResolvedValueOnce(jsonResponse({ success: true, data: sampleSnapshot }));

    expect(await quota.get.invoke()).toEqual(sampleSnapshot);
    expect(await quota.refresh.invoke()).toEqual(sampleSnapshot);
    expect(await quota.refresh.invoke({ provider: 'codex' })).toEqual(sampleSnapshot);
    expect(await quota.switchAccount.invoke({ provider: 'antigravity', accountKey: 'acc-2', force: true })).toEqual(
      sampleSnapshot
    );
    expect(await quota.removeAccount.invoke({ provider: 'antigravity', accountKey: 'acc/with space' })).toEqual(
      sampleSnapshot
    );

    expect(fetchMock.mock.calls.map(([url, init]) => [url, init?.method, init?.body])).toEqual([
      ['http://127.0.0.1:18923/api/quota', 'GET', undefined],
      ['http://127.0.0.1:18923/api/quota/refresh', 'POST', '{}'],
      ['http://127.0.0.1:18923/api/quota/refresh', 'POST', '{"provider":"codex"}'],
      [
        'http://127.0.0.1:18923/api/quota/accounts/switch',
        'POST',
        '{"provider":"antigravity","accountKey":"acc-2","force":true}',
      ],
      ['http://127.0.0.1:18923/api/quota/accounts/antigravity/acc%2Fwith%20space', 'DELETE', undefined],
    ]);
  });

  it('uses same-origin /api/quota* in WebUI browser mode when window.electronAPI is absent and surfaces 409 precondition details', async () => {
    vi.stubGlobal('window', { location: { protocol: 'http:', host: '127.0.0.1:25808' } });
    vi.stubGlobal('document', {});

    fetchMock.mockResolvedValueOnce(jsonResponse(sampleSnapshot)).mockResolvedValueOnce(
      jsonResponse(
        {
          code: 'ACCOUNT_SWITCH_PRECONDITION',
          error: 'External processes or active turns detected',
          inFlightConversations: [{ id: 'conv-1', title: 'Build task', isTeam: false }],
          externalProcesses: [{ pid: 4321, name: 'Antigravity.exe' }],
        },
        409
      )
    );

    expect(await quota.get.invoke()).toEqual(sampleSnapshot);
    expect(fetchMock).toHaveBeenNthCalledWith(1, '/api/quota', expect.objectContaining({ method: 'GET' }));

    let caught: unknown;
    try {
      await quota.switchAccount.invoke({ provider: 'antigravity', accountKey: 'acc-2' });
    } catch (error) {
      caught = error;
    }
    expect(isBackendHttpError(caught)).toBe(true);
    if (isBackendHttpError(caught)) {
      expect(caught.status).toBe(409);
      expect(caught.code).toBe('ACCOUNT_SWITCH_PRECONDITION');
    }
    expect(fetchMock).toHaveBeenNthCalledWith(
      2,
      '/api/quota/accounts/switch',
      expect.objectContaining({
        method: 'POST',
        body: '{"provider":"antigravity","accountKey":"acc-2"}',
      })
    );
  });

  it('does not expose legacy electronAPI.quota from preload', async () => {
    electron.sendSync.mockReturnValue(18923);
    await import('@/preload/main');
    const exposed = electron.exposeInMainWorld.mock.calls.find(([key]) => key === 'electronAPI')?.[1] as
      | Record<string, unknown>
      | undefined;
    expect(exposed).toBeDefined();
    expect(exposed?.quota).toBeUndefined();
  });
});
