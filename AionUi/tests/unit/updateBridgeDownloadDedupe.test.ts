/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('@/common/platform/bridge', () => ({
  bridge: {
    buildProvider: vi.fn(() => {
      const handlerMap = new Map<string, Function>();
      return {
        provider: vi.fn((handler: Function) => {
          handlerMap.set('handler', handler);
          return vi.fn();
        }),
        invoke: vi.fn(),
        _getHandler: () => handlerMap.get('handler'),
      };
    }),
    buildEmitter: vi.fn(() => ({
      emit: vi.fn(),
      on: vi.fn(),
    })),
  },
}));

vi.mock('electron', () => ({
  app: {
    getVersion: vi.fn(() => '2.2.2'),
    getPath: vi.fn(() => '/tmp/aionui-update-dedupe-test'),
    exit: vi.fn(),
    isPackaged: true,
  },
  autoUpdater: {
    on: vi.fn(),
    removeListener: vi.fn(),
  },
}));

vi.mock('electron-updater', () => ({
  autoUpdater: {
    logger: null,
    autoDownload: false,
    autoInstallOnAppQuit: false,
    allowPrerelease: false,
    allowDowngrade: false,
    setFeedURL: vi.fn(),
    on: vi.fn(),
    removeListener: vi.fn(),
    checkForUpdates: vi.fn(),
    downloadUpdate: vi.fn(),
    quitAndInstall: vi.fn(),
    checkForUpdatesAndNotify: vi.fn(),
  },
}));

vi.mock('electron-log', () => ({
  default: {
    transports: { file: { level: 'info' } },
    debug: vi.fn(),
    info: vi.fn(),
    error: vi.fn(),
    warn: vi.fn(),
  },
}));

describe('updateBridge manual download guard in local safe build', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('blocks ipcBridge.update.download immediately with disabled message and zero network calls', async () => {
    const fetchMock = vi.fn(() => {
      throw new Error('network should not be called');
    });
    vi.stubGlobal('fetch', fetchMock);

    vi.resetModules();
    const { initUpdateBridge } = await import('@process/bridge/updateBridge');
    const { ipcBridge } = await import('@/common');
    initUpdateBridge();

    const downloadProvider = vi.mocked(ipcBridge.update.download.provider);
    const handler = downloadProvider.mock.calls.at(-1)?.[0];
    expect(handler).toBeTypeOf('function');

    const res = await handler!({
      url: 'https://static.aionui.com/releases/2.2.3/AionUi-2.2.3-win-x64.exe',
      fallbackUrl: 'https://github.com/iOfficeAI/AionUi/releases/download/v2.2.3/AionUi-2.2.3-win-x64.exe',
      file_name: 'AionUi-2.2.3-win-x64.exe',
      downloadId: 'blocked-download',
    });

    expect(res).toEqual({
      success: false,
      msg: '自建版已停用更新',
    });
    expect(fetchMock).not.toHaveBeenCalled();
  });
});
