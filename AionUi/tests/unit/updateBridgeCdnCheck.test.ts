/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';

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
    getPath: vi.fn(() => '/test/path'),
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

vi.mock('@process/services/i18n', () => ({
  default: { t: (key: string) => key },
}));

const realPlatform = process.platform;
const realArch = process.arch;
beforeAll(() => {
  Object.defineProperty(process, 'platform', { value: 'darwin', configurable: true });
  Object.defineProperty(process, 'arch', { value: 'arm64', configurable: true });
});
afterAll(() => {
  Object.defineProperty(process, 'platform', { value: realPlatform, configurable: true });
  Object.defineProperty(process, 'arch', { value: realArch, configurable: true });
});

const CDN_YML = `version: 2.2.3
files:
  - url: AionUi-2.2.3-mac-arm64.zip
    size: 100
  - url: AionUi-2.2.3-mac-arm64.dmg
    size: 200
path: AionUi-2.2.3-mac-arm64.zip
releaseDate: '2026-07-31T14:45:19.381Z'
`;

describe('update.check local safe build guard & manifest helpers', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('blocks ipcBridge.update.check with explicit disabled message and zero network requests', async () => {
    const fetchMock = vi.fn(() => {
      throw new Error('network should not be called');
    });
    vi.stubGlobal('fetch', fetchMock);

    vi.resetModules();
    const { initUpdateBridge } = await import('@process/bridge/updateBridge');
    const { ipcBridge } = await import('@/common');
    initUpdateBridge();

    const checkProvider = vi.mocked(ipcBridge.update.check.provider);
    const checkHandler = checkProvider.mock.calls.at(-1)?.[0];
    expect(checkHandler).toBeTypeOf('function');

    const res = await checkHandler!({ includePrerelease: false });
    expect(res).toEqual({
      success: false,
      msg: '自建版已停用更新',
    });
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('keeps pure CDN manifest parsing helpers functional', async () => {
    const { parseCdnManifest, mapCdnManifestToRelease } = await import('@process/bridge/updateBridge');
    const parsed = parseCdnManifest(CDN_YML);
    expect(parsed?.version).toBe('2.2.3');
    const release = mapCdnManifestToRelease(parsed!, 'iOfficeAI/AionUi');
    expect(release?.recommendedAsset?.url).toBe('https://static.aionui.com/releases/2.2.3/AionUi-2.2.3-mac-arm64.dmg');
  });
});
