/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const autoUpdaterMock = vi.hoisted(() => ({
  logger: null as unknown,
  autoDownload: true,
  autoInstallOnAppQuit: true,
  forceDevUpdateConfig: false,
  allowPrerelease: false,
  allowDowngrade: false,
  channel: undefined as string | undefined,
  currentVersion: { version: '2.2.2' },
  setFeedURL: vi.fn(),
  on: vi.fn(),
  removeListener: vi.fn(),
  checkForUpdates: vi.fn(),
  downloadUpdate: vi.fn(),
  getOrCreateDownloadHelper: vi.fn(),
  quitAndInstall: vi.fn(),
  checkForUpdatesAndNotify: vi.fn(),
}));

const nativeAutoUpdaterMock = vi.hoisted(() => ({
  on: vi.fn(),
  removeListener: vi.fn(),
}));

const appMock = vi.hoisted(() => ({
  isPackaged: true,
  getVersion: vi.fn(() => '2.2.2'),
  getPath: vi.fn(() => '/tmp/aionui-test'),
  exit: vi.fn(),
}));

vi.mock('electron-updater', () => ({
  autoUpdater: autoUpdaterMock,
}));

vi.mock('electron', () => ({
  app: appMock,
  autoUpdater: nativeAutoUpdaterMock,
}));

vi.mock('@/process/services/i18n', () => ({
  default: {
    t: (key: string) => key,
  },
  i18nReady: Promise.resolve(),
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

describe('AutoUpdaterService (local safe build inherent update guard)', () => {
  const originalPlatform = process.platform;
  const originalArch = process.arch;

  beforeEach(() => {
    vi.resetModules();
    vi.clearAllMocks();
    Object.defineProperty(process, 'platform', { configurable: true, value: originalPlatform });
    Object.defineProperty(process, 'arch', { configurable: true, value: originalArch });
    autoUpdaterMock.logger = null;
    autoUpdaterMock.autoDownload = true;
    autoUpdaterMock.autoInstallOnAppQuit = true;
    autoUpdaterMock.forceDevUpdateConfig = false;
    autoUpdaterMock.channel = undefined;
    appMock.isPackaged = true;
    delete process.env.AIONUI_FORCE_DEV_AUTO_UPDATE;
    delete process.env.AIONUI_DEBUG_AUTO_UPDATE_CURRENT_VERSION;
  });

  afterEach(() => {
    Object.defineProperty(process, 'platform', { configurable: true, value: originalPlatform });
    Object.defineProperty(process, 'arch', { configurable: true, value: originalArch });
  });

  it('locks autoDownload=false and autoInstallOnAppQuit=false at construction without configuring remote feeds', async () => {
    process.env.AIONUI_FORCE_DEV_AUTO_UPDATE = '1';
    appMock.isPackaged = false;

    const { autoUpdaterService, LOCAL_SAFE_BUILD_UPDATES_DISABLED, LOCAL_SAFE_BUILD_UPDATE_DISABLED_MESSAGE } =
      await import('@/process/services/autoUpdaterService');

    expect(LOCAL_SAFE_BUILD_UPDATES_DISABLED).toBe(true);
    expect(autoUpdaterService.isUpdateDisabledByBuild).toBe(true);
    expect(autoUpdaterService.updateDisabledMessage).toBe('自建版已停用更新');
    expect(LOCAL_SAFE_BUILD_UPDATE_DISABLED_MESSAGE).toBe('自建版已停用更新');
    expect(autoUpdaterMock.autoDownload).toBe(false);
    expect(autoUpdaterMock.autoInstallOnAppQuit).toBe(false);
    expect(autoUpdaterMock.forceDevUpdateConfig).toBe(false);
    expect(autoUpdaterMock.setFeedURL).not.toHaveBeenCalled();
  });

  it('silently blocks startup checkForUpdatesAndNotify with zero network calls', async () => {
    const { autoUpdaterService } = await import('@/process/services/autoUpdaterService');
    autoUpdaterService.initialize();

    await expect(autoUpdaterService.checkForUpdatesAndNotify()).resolves.toBeUndefined();
    expect(autoUpdaterMock.checkForUpdatesAndNotify).not.toHaveBeenCalled();
    expect(autoUpdaterMock.checkForUpdates).not.toHaveBeenCalled();
  });

  it('blocks manual checkForUpdates in both stable and prerelease modes with explicit disabled message', async () => {
    const { autoUpdaterService } = await import('@/process/services/autoUpdaterService');
    autoUpdaterService.initialize();

    const stableResult = await autoUpdaterService.checkForUpdates();
    expect(stableResult).toEqual({
      success: false,
      error: '自建版已停用更新',
    });

    autoUpdaterService.setAllowPrerelease(true);
    const prereleaseResult = await autoUpdaterService.checkForUpdates();
    expect(prereleaseResult).toEqual({
      success: false,
      error: '自建版已停用更新',
    });
    expect(autoUpdaterMock.checkForUpdates).not.toHaveBeenCalled();
  });

  it('blocks restoreDownloadedUpdateIfAvailable and downloadUpdate without touching cache or network', async () => {
    const { autoUpdaterService } = await import('@/process/services/autoUpdaterService');
    autoUpdaterService.initialize();

    await expect(autoUpdaterService.restoreDownloadedUpdateIfAvailable()).resolves.toEqual({
      success: false,
      data: { ready: false },
      error: '自建版已停用更新',
    });

    await expect(autoUpdaterService.downloadUpdate()).resolves.toEqual({
      success: false,
      error: '自建版已停用更新',
    });

    expect(autoUpdaterMock.getOrCreateDownloadHelper).not.toHaveBeenCalled();
    expect(autoUpdaterMock.downloadUpdate).not.toHaveBeenCalled();
  });

  it('blocks quitAndInstall without running cleanup, spawning installers, or exiting app', async () => {
    const cleanup = vi.fn();
    const { autoUpdaterService } = await import('@/process/services/autoUpdaterService');
    autoUpdaterService.initialize();
    autoUpdaterService.setBeforeQuitAndInstall(cleanup);

    await expect(autoUpdaterService.quitAndInstall()).rejects.toThrow('自建版已停用更新');
    expect(cleanup).not.toHaveBeenCalled();
    expect(autoUpdaterMock.quitAndInstall).not.toHaveBeenCalled();
    expect(appMock.exit).not.toHaveBeenCalled();
  });

  it('resolves platform update channels deterministically', async () => {
    const { getUpdateChannel } = await import('@/process/services/autoUpdaterService');

    Object.defineProperty(process, 'platform', { configurable: true, value: 'win32' });
    Object.defineProperty(process, 'arch', { configurable: true, value: 'x64' });
    expect(getUpdateChannel()).toBeUndefined();

    Object.defineProperty(process, 'platform', { configurable: true, value: 'win32' });
    Object.defineProperty(process, 'arch', { configurable: true, value: 'arm64' });
    expect(getUpdateChannel()).toBe('latest-win-arm64');
  });

  it('returns explicit disabled message even before initialize() is called (Y3)', async () => {
    const { autoUpdaterService } = await import('@/process/services/autoUpdaterService');
    expect(autoUpdaterService.isInitialized).toBe(false);

    await expect(autoUpdaterService.checkForUpdates()).resolves.toEqual({
      success: false,
      error: '自建版已停用更新',
    });
    await expect(autoUpdaterService.restoreDownloadedUpdateIfAvailable()).resolves.toEqual({
      success: false,
      data: { ready: false },
      error: '自建版已停用更新',
    });
    await expect(autoUpdaterService.downloadUpdate()).resolves.toEqual({
      success: false,
      error: '自建版已停用更新',
    });
  });
});
