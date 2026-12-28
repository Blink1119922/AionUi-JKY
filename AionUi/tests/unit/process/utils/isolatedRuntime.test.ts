/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import fs, {
  constants,
  existsSync,
  linkSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  renameSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import fsPromises from 'node:fs/promises';
import { syncBuiltinESMExports } from 'node:module';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { TMessage } from '@/common/chat/chatLib';

const rendererTestTime = () => 1_700_000_000_000;

const httpRequestMock = vi.hoisted(() => vi.fn());
const startWebHostMock = vi.hoisted(() => vi.fn());
const webuiStartProviders = vi.hoisted(
  () => [] as Array<(params?: { port?: number; allowRemote?: boolean }) => Promise<unknown>>
);

vi.mock('@/common/adapter/httpBridge', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/common/adapter/httpBridge')>();
  return {
    ...actual,
    httpRequest: httpRequestMock,
  };
});

vi.mock('@aionui/web-host', () => ({
  startWebHost: startWebHostMock,
}));

vi.mock('@sentry/electron/main', () => ({
  setTag: vi.fn(),
  setUser: vi.fn(),
  withScope: vi.fn(),
  captureMessage: vi.fn(),
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    webui: {
      getStatus: { provider: vi.fn() },
      start: {
        provider: vi.fn((fn: (params?: { port?: number; allowRemote?: boolean }) => Promise<unknown>) => {
          webuiStartProviders.push(fn);
        }),
      },
      stop: { provider: vi.fn() },
      statusChanged: { emit: vi.fn() },
    },
  },
}));

vi.mock('@/common/platform', () => ({
  getDevAppName: () => 'AionUi-dev',
  getPlatformServices: () => ({
    paths: {
      getTempDir: () => process.env.TEMP || tmpdir(),
      getHomeDir: () => process.env.USERPROFILE || process.env.HOME || tmpdir(),
      getDataDir: () => process.env._TEST_ACTIVE_USER_DATA_DIR || tmpdir(),
      getLogsDir: () => path.join(process.env._TEST_ACTIVE_USER_DATA_DIR || tmpdir(), 'logs'),
      needsCliSafeSymlinks: () => false,
      isPackaged: () => true,
    },
  }),
}));

vi.mock('@process/services/database/runLegacyDatabaseMigrations', () => ({
  runLegacyDatabaseMigrations: vi.fn(async () => ({
    skipped: true,
    migrated: false,
    fromVersion: 26,
    toVersion: 26,
    handoffRepair: { repairedColumns: [] },
  })),
}));

const mockElectronPathState = vi.hoisted(() => ({
  appData: 'D:\\MockHostUsers\\ExampleWorkspace\\AppData\\Roaming',
  home: 'D:\\MockHostUsers\\ExampleWorkspace',
  temp: 'D:\\MockHostUsers\\ExampleWorkspace\\AppData\\Local\\Temp',
  userData: 'D:\\MockHostUsers\\ExampleWorkspace\\AppData\\Roaming\\AionUi',
  sessionData: 'D:\\MockHostUsers\\ExampleWorkspace\\AppData\\Roaming\\AionUi',
  logs: 'D:\\MockHostUsers\\ExampleWorkspace\\AppData\\Roaming\\AionUi\\logs',
}));

vi.mock('electron', () => ({
  app: {
    isPackaged: true,
    getVersion: () => '2.2.2',
    getAppPath: () => '/tmp/app',
    getPath: vi.fn((name: string) => {
      if (name in mockElectronPathState) {
        return mockElectronPathState[name as keyof typeof mockElectronPathState];
      }
      return `${mockElectronPathState.userData}\\${name}`;
    }),
    setPath: vi.fn((name: string, value: string) => {
      (mockElectronPathState as Record<string, string>)[name] = value;
    }),
    setAppLogsPath: vi.fn((value?: string) => {
      if (value) {
        mockElectronPathState.logs = value;
      }
    }),
    setName: vi.fn(),
    exit: vi.fn(),
    disableHardwareAcceleration: vi.fn(),
    commandLine: {
      appendSwitch: vi.fn(),
    },
  },
}));

describe('isolatedRuntime protections (B1, B2, B3, #1, #2, #4 / R4, R9)', () => {
  const tempDirs: string[] = [];
  const originalEnv = { ...process.env };
  const originalArgv = [...process.argv];
  const originalResourcesPath = (process as NodeJS.Process & { resourcesPath?: string }).resourcesPath;

  const makeTempDir = (prefix: string) => {
    const dir = mkdtempSync(path.join(tmpdir(), prefix));
    tempDirs.push(dir);
    return dir;
  };

  const startIsolated = (prefix: string) => {
    const root = makeTempDir(prefix);
    vi.resetModules();
    process.env.AIONUI_E2E_USER_DATA_DIR = root;
    process.env._TEST_ACTIVE_USER_DATA_DIR = root;
    mockElectronPathState.userData = root;
    mockElectronPathState.logs = path.join(root, 'logs');
    return root;
  };

  const afterNextFileClose = (changePath: () => void) => {
    const open = fsPromises.open;
    vi.spyOn(fsPromises, 'open').mockImplementationOnce(async (...args) => {
      const handle = await open(...args);
      const close = handle.close.bind(handle);
      vi.spyOn(handle, 'close').mockImplementationOnce(async () => {
        await close();
        changePath();
      });
      return handle;
    });
  };

  beforeEach(() => {
    vi.clearAllMocks();
    mockElectronPathState.appData = 'D:\\MockHostUsers\\ExampleWorkspace\\AppData\\Roaming';
    mockElectronPathState.home = 'D:\\MockHostUsers\\ExampleWorkspace';
    mockElectronPathState.temp = 'D:\\MockHostUsers\\ExampleWorkspace\\AppData\\Local\\Temp';
    mockElectronPathState.userData = 'D:\\MockHostUsers\\ExampleWorkspace\\AppData\\Roaming\\AionUi';
    mockElectronPathState.sessionData = 'D:\\MockHostUsers\\ExampleWorkspace\\AppData\\Roaming\\AionUi';
    mockElectronPathState.logs = 'D:\\MockHostUsers\\ExampleWorkspace\\AppData\\Roaming\\AionUi\\logs';
    webuiStartProviders.length = 0;
    process.env = { ...originalEnv };
    delete process.env.AIONUI_E2E_TEST;
    delete process.env.AIONUI_E2E_USER_DATA_DIR;
    delete process.env.AIONUI_AUTH_STORAGE_NAMESPACE;
    delete process.env.AIONUI_ISOLATED_ALLOW_WEBUI_RESTORE;
    delete process.env.AIONUI_ALLOW_REMOTE;
    delete process.env.AIONUI_REMOTE;
    delete process.env.AIONUI_HOST;
    delete process.env.AIONUI_BACKEND_BIN;
    delete process.env._TEST_ACTIVE_USER_DATA_DIR;
    process.argv = ['AionUi.exe'];
  });

  afterEach(() => {
    vi.restoreAllMocks();
    syncBuiltinESMExports();
    vi.useRealTimers();
    process.env = { ...originalEnv };
    process.argv = [...originalArgv];
    if (originalResourcesPath === undefined) {
      delete (process as NodeJS.Process & { resourcesPath?: string }).resourcesPath;
    } else {
      (process as NodeJS.Process & { resourcesPath?: string }).resourcesPath = originalResourcesPath;
    }
    vi.unstubAllGlobals();
    for (const dir of tempDirs.splice(0)) {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it('rejects missing explicit path, conflicting paths, and official/AppData directories in resolveVerifiedIsolatedUserDataDir (B1)', async () => {
    const { resolveCanonicalTargetPath, resolveVerifiedIsolatedUserDataDir } =
      await import('@/process/utils/isolatedRuntime');
    const safeDir = makeTempDir('aionui-b1-safe-');
    const canonicalSafeDir = resolveCanonicalTargetPath(safeDir).canonical;

    expect(() =>
      resolveVerifiedIsolatedUserDataDir({
        env: { AIONUI_E2E_TEST: '1' },
        argv: ['AionUi.exe'],
        realAppDataDir: 'D:\\Users\\ExampleWorkspace\\AppData\\Roaming',
        platform: 'win32',
      })
    ).toThrow(/requires an explicit --user-data-dir or AIONUI_E2E_USER_DATA_DIR/);

    expect(() =>
      resolveVerifiedIsolatedUserDataDir({
        env: { AIONUI_AUTH_STORAGE_NAMESPACE: 'isolated-only' },
        argv: ['AionUi.exe'],
        realAppDataDir: 'D:\\Users\\ExampleWorkspace\\AppData\\Roaming',
        platform: 'win32',
      })
    ).toThrow(/requires an explicit --user-data-dir or AIONUI_E2E_USER_DATA_DIR/);

    expect(() =>
      resolveVerifiedIsolatedUserDataDir({
        env: { AIONUI_AUTH_STORAGE_NAMESPACE: 'isolated-bad' },
        argv: ['AionUi.exe', '--user-data-dir=D:\\Users\\ExampleWorkspace\\AppData\\Roaming\\AionUi'],
        realAppDataDir: 'D:\\Users\\ExampleWorkspace\\AppData\\Roaming',
        platform: 'win32',
      })
    ).toThrow(/Refusing isolated userData path/);

    expect(() =>
      resolveVerifiedIsolatedUserDataDir({
        env: { AIONUI_AUTH_STORAGE_NAMESPACE: 'isolated-bad-home' },
        argv: ['AionUi.exe', '--user-data-dir=D:\\Users\\ExampleWorkspace'],
        realAppDataDir: 'D:\\Users\\ExampleWorkspace\\AppData\\Roaming',
        platform: 'win32',
      })
    ).toThrow(/Refusing isolated userData path/);

    // Round-3 #2: Broad ancestor candidates (the Users directory, Program Files, or parent of custom host profile root)
    // must NOT swallow host production roots.
    expect(() =>
      resolveVerifiedIsolatedUserDataDir({
        env: { AIONUI_AUTH_STORAGE_NAMESPACE: 'isolated-bad-users-parent' },
        argv: ['AionUi.exe', `--user-data-dir=${path.win32.dirname('D:\\Users\\ExampleWorkspace')}`],
        realAppDataDir: 'D:\\Users\\ExampleWorkspace\\AppData\\Roaming',
        trustedHostHomeDir: 'D:\\Users\\ExampleWorkspace',
        platform: 'win32',
      })
    ).toThrow(/Refusing isolated userData path/);

    expect(() =>
      resolveVerifiedIsolatedUserDataDir({
        env: { AIONUI_AUTH_STORAGE_NAMESPACE: 'isolated-bad-progfiles' },
        argv: ['AionUi.exe', `--user-data-dir=${path.win32.join('C:', 'Program Files')}`],
        platform: 'win32',
      })
    ).toThrow(/Refusing isolated userData path/);

    expect(() =>
      resolveVerifiedIsolatedUserDataDir({
        env: {
          AIONUI_AUTH_STORAGE_NAMESPACE: 'isolated-bad-custom-ancestor',
          APPDATA: 'D:\\ExampleWorkspace\\CorpProfiles\\RoamingAppData',
        },
        argv: ['AionUi.exe', '--user-data-dir=D:\\ExampleWorkspace\\CorpProfiles'],
        realAppDataDir: 'D:\\ExampleWorkspace\\CorpProfiles\\alice\\AppData\\Roaming',
        trustedHostHomeDir: 'D:\\ExampleWorkspace\\CorpProfiles\\alice',
        platform: 'win32',
      })
    ).toThrow(/Refusing isolated userData path/);

    expect(() =>
      resolveVerifiedIsolatedUserDataDir({
        env: {},
        argv: ['AionUi.exe', `--user-data-dir=${path.win32.join('C:', 'Program Files', 'AionUi', 'ExampleProject')}`],
        platform: 'win32',
      })
    ).toThrow(/Refusing isolated userData path/);

    expect(() =>
      resolveVerifiedIsolatedUserDataDir({
        env: { AIONUI_E2E_TEST: '1', AIONUI_E2E_USER_DATA_DIR: `"${safeDir}"` },
        argv: ['AionUi.exe', `--user-data-dir="${makeTempDir('aionui-b1-other-')}"`],
      })
    ).toThrow(/Conflicting isolated userData directories/);

    const fromQuotedEnv = resolveVerifiedIsolatedUserDataDir({
      env: { AIONUI_E2E_TEST: '1', AIONUI_E2E_USER_DATA_DIR: `"${safeDir}"` },
      argv: ['AionUi.exe'],
    });
    const fromQuotedCli = resolveVerifiedIsolatedUserDataDir({
      env: { AIONUI_AUTH_STORAGE_NAMESPACE: 'isolated-ok' },
      argv: ['AionUi.exe', `--user-data-dir="${safeDir}"`],
    });
    expect(fromQuotedEnv).toBe(canonicalSafeDir);
    expect(fromQuotedCli).toBe(canonicalSafeDir);
  });

  it('accepts 04 exact nested UserProfile/RoamingAppData/LocalAppData layout in both DesktopE2E and NormalStartupUpdateCheck (#1)', async () => {
    const isoInstanceRoot = makeTempDir('aionui-04-layout-');
    const dataDir = path.join(isoInstanceRoot, 'user-data');
    const userProfileIso = path.join(dataDir, 'UserProfile');
    const roamingIso = path.join(dataDir, 'RoamingAppData');
    const localIso = path.join(dataDir, 'LocalAppData');
    const tempIso = path.join(dataDir, 'Temp');
    for (const d of [dataDir, userProfileIso, roamingIso, localIso, tempIso]) {
      mkdirSync(d, { recursive: true });
    }

    const { resolveCanonicalTargetPath } = await import('@/process/utils/isolatedRuntime');
    const canonicalData = resolveCanonicalTargetPath(dataDir).canonical;

    // 1) 04 DesktopE2E exact environment & argv
    vi.resetModules();
    process.env.AIONUI_AUTH_STORAGE_NAMESPACE = 'isolated-需求2-样例';
    process.env.TEMP = tempIso;
    process.env.TMP = tempIso;
    process.env.LOCALAPPDATA = localIso;
    process.env.APPDATA = roamingIso;
    process.env.USERPROFILE = userProfileIso;
    process.env.HOME = userProfileIso;
    process.env.AIONUI_E2E_TEST = '1';
    process.env.AIONUI_E2E_USER_DATA_DIR = dataDir;
    process.env.AIONUI_DISABLE_AUTO_UPDATE = '1';
    process.env.AIONUI_CDP_PORT = '0';
    process.argv = ['AionUi.exe'];

    const electronE2E = await import('electron');
    await import('@/process/utils/configureChromium');
    expect(electronE2E.app.exit).not.toHaveBeenCalled();
    expect(electronE2E.app.setPath).toHaveBeenCalledWith('userData', canonicalData);

    // 2) 04 NormalStartupUpdateCheck exact environment & argv
    vi.clearAllMocks();
    vi.resetModules();
    delete process.env.AIONUI_E2E_TEST;
    delete process.env.AIONUI_E2E_USER_DATA_DIR;
    delete process.env.AIONUI_DISABLE_AUTO_UPDATE;
    process.env.AIONUI_MULTI_INSTANCE = '1';
    process.env.AIONUI_CDP_PORT = '0';
    process.argv = ['AionUi.exe', `--user-data-dir="${dataDir}"`];

    const electronNormal = await import('electron');
    await import('@/process/utils/configureChromium');
    expect(electronNormal.app.exit).not.toHaveBeenCalled();
    expect(electronNormal.app.setPath).toHaveBeenCalledWith('userData', canonicalData);
  });

  it('aborts configureChromium before any file operation when isolated flag lacks a verified directory (B1)', async () => {
    const fakeHome = makeTempDir('aionui-b1-home-');
    const homeRegistry = path.join(fakeHome, '.aionui-cdp-registry.json');
    writeFileSync(homeRegistry, '{"keep":true}', 'utf8');

    const osMod = await import('os');
    const homedirSpy = vi.spyOn(osMod.default, 'homedir').mockReturnValue(fakeHome);
    try {
      vi.resetModules();
      process.env.AIONUI_AUTH_STORAGE_NAMESPACE = 'isolated-missing-dir';
      process.argv = ['AionUi.exe'];

      const { app } = await import('electron');
      await expect(import('@/process/utils/configureChromium')).rejects.toThrow(
        /requires an explicit --user-data-dir or AIONUI_E2E_USER_DATA_DIR/
      );
      expect(app.exit).toHaveBeenCalledWith(1);
      expect(app.setPath).not.toHaveBeenCalled();
      expect(existsSync(homeRegistry)).toBe(true);
    } finally {
      homedirSpy.mockRestore();
    }
  });

  it('skips migrateLegacyData and rejects ancestor junction/symlink escape even when leaf directory does not exist yet (B2 + #2)', async () => {
    const fakeTempRoot = makeTempDir('aionui-b2-temp-');
    const legacyTempAionui = path.join(fakeTempRoot, 'aionui');
    mkdirSync(legacyTempAionui, { recursive: true });
    writeFileSync(path.join(legacyTempAionui, 'keep-legacy.txt'), 'must-not-be-deleted', 'utf8');

    const validIsolatedUd = makeTempDir('aionui-b2-ud-');
    process.env.TEMP = fakeTempRoot;
    process.env.TMP = fakeTempRoot;
    process.env._TEST_ACTIVE_USER_DATA_DIR = validIsolatedUd;
    process.env.AIONUI_AUTH_STORAGE_NAMESPACE = 'isolated-b2';
    process.argv = ['AionUi.exe', `--user-data-dir=${validIsolatedUd}`];

    vi.resetModules();
    const initStorageMod = await import('@/process/utils/initStorage');
    await initStorageMod.default();
    expect(existsSync(path.join(legacyTempAionui, 'keep-legacy.txt'))).toBe(true);

    // Ancestor junction/symlink inside isolated userData pointing to external directory, with non-existent child (#2)
    const outsideEscapeDir = makeTempDir('aionui-b2-outside-');
    const junctionUd = makeTempDir('aionui-b2-junction-ud-');
    const linkedSub = path.join(junctionUd, 'linked-escape');
    symlinkSync(outsideEscapeDir, linkedSub, process.platform === 'win32' ? 'junction' : 'dir');
    const nonExistentLeafViaJunction = path.join(linkedSub, 'brand-new-cache-subdir');

    const { sanitizeIsolatedDirConfigWithinRoot } = await import('@/process/utils/isolatedRuntime');
    expect(() =>
      sanitizeIsolatedDirConfigWithinRoot(
        {
          cacheDir: nonExistentLeafViaJunction,
          workDir: path.join(junctionUd, 'aionui'),
          logDir: path.join(junctionUd, 'logs'),
        },
        junctionUd
      )
    ).toThrow(/Refusing symlink or junction|escapes verified isolated userData root/);
    expect(existsSync(nonExistentLeafViaJunction)).toBe(false);

    // Round-3 #3: Default logs dir in configureChromium and default config/.aionui-env in initStorage
    // must reject pre-existing symlinks/junctions BEFORE mkdir or first file read.
    const logsOutside = makeTempDir('aionui-r3-logs-out-');
    const logsUd = makeTempDir('aionui-r3-logs-ud-');
    symlinkSync(logsOutside, path.join(logsUd, 'logs'), process.platform === 'win32' ? 'junction' : 'dir');
    vi.resetModules();
    process.env.AIONUI_AUTH_STORAGE_NAMESPACE = 'isolated-logs-link';
    process.argv = ['AionUi.exe', `--user-data-dir=${logsUd}`];
    await expect(import('@/process/utils/configureChromium')).rejects.toThrow(
      /Refusing symlink or junction|escapes verified isolated userData root/
    );

    const configOutside = makeTempDir('aionui-r3-cfg-out-');
    writeFileSync(path.join(configOutside, '.aionui-env'), 'should-never-be-read', 'utf8');
    const cfgUd = makeTempDir('aionui-r3-cfg-ud-');
    symlinkSync(configOutside, path.join(cfgUd, 'config'), process.platform === 'win32' ? 'junction' : 'dir');
    vi.resetModules();
    process.env._TEST_ACTIVE_USER_DATA_DIR = cfgUd;
    process.env.AIONUI_AUTH_STORAGE_NAMESPACE = 'isolated-cfg-link';
    process.argv = ['AionUi.exe', `--user-data-dir=${cfgUd}`];
    await expect(import('@/process/utils/initStorage')).rejects.toThrow(
      /Refusing symlink or junction|escapes verified isolated userData root/
    );
  });

  it('refuses launching bundled aioncore or falling back to PATH when .fastswap-pending.json is present (#4 + Y1)', async () => {
    const fakeResources = makeTempDir('aionui-fastswap-res-');
    const bundledRoot = path.join(fakeResources, 'bundled-aioncore');
    const runtimeDir = path.join(bundledRoot, `${process.platform}-${process.arch}`);
    mkdirSync(runtimeDir, { recursive: true });
    const binName = process.platform === 'win32' ? 'aioncore.exe' : 'aioncore';
    const overrideBin = path.join(makeTempDir('aionui-override-bin-'), binName);
    writeFileSync(overrideBin, 'override-dummy', 'utf8');
    writeFileSync(path.join(runtimeDir, binName), 'dummy', 'utf8');
    writeFileSync(path.join(bundledRoot, '.fastswap-pending.json'), '{"swapId":"pending"}', 'utf8');

    (process as NodeJS.Process & { resourcesPath?: string }).resourcesPath = fakeResources;
    process.env.AIONUI_AUTH_STORAGE_NAMESPACE = 'isolated-fastswap-guard';
    const validUd = makeTempDir('aionui-fastswap-ud-');
    process.argv = ['AionUi.exe', `--user-data-dir=${validUd}`];

    vi.resetModules();
    const { resolveBinaryPath } = await import('@/process/backend/binaryResolver');
    expect(() => resolveBinaryPath()).toThrow(/interrupted fast-swap journal exists/);

    // Round-3 Y1: Even if AIONUI_BACKEND_BIN points to an existing file, isolated runtime still blocks on pending fast-swap!
    process.env.AIONUI_BACKEND_BIN = overrideBin;
    expect(() => resolveBinaryPath()).toThrow(/interrupted fast-swap journal exists/);
    delete process.env.AIONUI_BACKEND_BIN;

    // Also when journal is removed and bundled binary is absent, isolated mode refuses PATH fallback
    rmSync(path.join(bundledRoot, '.fastswap-pending.json'), { force: true });
    rmSync(path.join(runtimeDir, binName), { force: true });
    expect(() => resolveBinaryPath()).toThrow(/Refusing to fall back to system PATH/);
  });

  it('enforces allowRemote=false across auto-restore, Settings IPC, and --webui CLI even when all remote flags are true (B3)', async () => {
    const isolatedUd = makeTempDir('aionui-b3-ud-');
    process.env._TEST_ACTIVE_USER_DATA_DIR = isolatedUd;
    process.env.AIONUI_AUTH_STORAGE_NAMESPACE = 'isolated-b3';
    process.env.AIONUI_ALLOW_REMOTE = '1';
    process.env.AIONUI_REMOTE = 'true';
    process.env.AIONUI_HOST = '0.0.0.0';
    process.argv = ['AionUi.exe', `--user-data-dir=${isolatedUd}`, '--remote'];
    (globalThis as { __backendPort?: number }).__backendPort = 43123;

    httpRequestMock.mockResolvedValue({
      'webui.desktop.enabled': true,
      'webui.desktop.allowRemote': true,
      'webui.desktop.port': 25990,
    });
    startWebHostMock.mockResolvedValue({
      port: 25990,
      localUrl: 'http://127.0.0.1:25990',
      stop: vi.fn(),
    });

    vi.resetModules();
    const {
      resolveRemoteAccess,
      restoreDesktopWebUIFromPreferences,
      shouldSkipIsolatedWebUIAutoRestore,
      stopDesktopWebUI,
    } = await import('@/process/utils/webuiConfig');

    expect(shouldSkipIsolatedWebUIAutoRestore()).toBe(true);
    await restoreDesktopWebUIFromPreferences();
    expect(startWebHostMock).not.toHaveBeenCalled();

    process.env.AIONUI_ISOLATED_ALLOW_WEBUI_RESTORE = '1';
    expect(shouldSkipIsolatedWebUIAutoRestore()).toBe(false);
    await restoreDesktopWebUIFromPreferences();
    expect(startWebHostMock).toHaveBeenCalledTimes(1);
    expect(startWebHostMock.mock.calls[0]?.[0]).toMatchObject({
      port: 25990,
      allowRemote: false,
    });
    await stopDesktopWebUI();

    expect(resolveRemoteAccess({ allowRemote: true }, true)).toBe(false);

    vi.stubGlobal(
      'fetch',
      vi.fn(async () => new Response(JSON.stringify({ needs_setup: false }), { status: 200 }))
    );
    const { initWebuiBridge } = await import('@/process/bridge/webuiBridge');
    initWebuiBridge();
    const startIpc = webuiStartProviders.at(-1);
    expect(startIpc).toBeTypeOf('function');
    await startIpc!({ port: 25991, allowRemote: true });
    expect(startWebHostMock).toHaveBeenCalledTimes(2);
    expect(startWebHostMock.mock.calls[1]?.[0]).toMatchObject({
      port: 25991,
      allowRemote: false,
    });
    await stopDesktopWebUI();
  });

  it('redirects userData from --user-data-dir in configureChromium without unlinking real homedir CDP registry (R4)', async () => {
    const fakeHome = makeTempDir('aionui-chromium-home-');
    const fakeIsolatedUd = makeTempDir('aionui-chromium-ud-');
    const homeRegistry = path.join(fakeHome, '.aionui-cdp-registry.json');
    const isolatedRegistry = path.join(fakeIsolatedUd, '.aionui-cdp-registry.json');
    writeFileSync(homeRegistry, '{"keep":true}', 'utf8');
    writeFileSync(isolatedRegistry, '{"remove":true}', 'utf8');

    const { resolveCanonicalTargetPath } = await import('@/process/utils/isolatedRuntime');
    const canonicalUd = resolveCanonicalTargetPath(fakeIsolatedUd).canonical;

    const osMod = await import('os');
    const homedirSpy = vi.spyOn(osMod.default, 'homedir').mockReturnValue(fakeHome);
    try {
      vi.resetModules();
      process.env.AIONUI_AUTH_STORAGE_NAMESPACE = 'isolated-chromium-startup';
      process.env.AIONUI_CDP_PORT = '0';
      process.argv = ['AionUi.exe', `--user-data-dir="${fakeIsolatedUd}"`];

      const { app } = await import('electron');
      await import('@/process/utils/configureChromium');

      expect(app.setPath).toHaveBeenCalledWith('userData', canonicalUd);
      expect(existsSync(homeRegistry)).toBe(true);
      expect(existsSync(isolatedRegistry)).toBe(false);
    } finally {
      homedirSpy.mockRestore();
    }
  });

  it('does not eagerly read <cwd>/package.json when importing NodePlatformServices during desktop startup', async () => {
    const cwdSpy = vi.spyOn(process, 'cwd');
    try {
      vi.resetModules();
      const { NodePlatformServices } = await import('@/common/platform/NodePlatformServices');
      expect(cwdSpy).not.toHaveBeenCalled();

      const svc = new NodePlatformServices();
      expect(cwdSpy).not.toHaveBeenCalled();
      expect(typeof svc.paths.getName()).toBe('string');
      expect(cwdSpy).toHaveBeenCalledTimes(1);
    } finally {
      cwdSpy.mockRestore();
    }
  });

  it('refuses redirected RoamingAppData exemption when independent OS host home is unavailable (Round-4 #2)', async () => {
    const osMod = await import('node:os');
    const { resolveVerifiedIsolatedUserDataDir } = await import('@/process/utils/isolatedRuntime');

    // Pure path case: explicitly empty trustedHostHomeDir must NOT exempt realAppDataDir.
    expect(() =>
      resolveVerifiedIsolatedUserDataDir({
        env: {
          AIONUI_AUTH_STORAGE_NAMESPACE: 'isolated-unknown-home',
          APPDATA: 'D:\\ExampleWorkspace\\CustomHostRoot\\RoamingAppData',
        },
        argv: ['AionUi.exe', '--user-data-dir=D:\\ExampleWorkspace\\CustomHostRoot'],
        realAppDataDir: 'D:\\ExampleWorkspace\\CustomHostRoot\\RoamingAppData',
        trustedHostHomeDir: '',
        platform: 'win32',
      })
    ).toThrow(/Refusing isolated userData path overlapping protected directory/);

    // Runtime case: os.userInfo() throws -> host home is unknown -> exemption must still be denied.
    const userInfoSpy = vi.spyOn(osMod.default, 'userInfo').mockImplementation(() => {
      throw new Error('simulated os.userInfo failure');
    });
    try {
      const candidateDir = makeTempDir('aionui-unknown-home-');
      const roamingSub = path.join(candidateDir, 'RoamingAppData');
      mkdirSync(roamingSub, { recursive: true });
      expect(() =>
        resolveVerifiedIsolatedUserDataDir({
          env: {
            AIONUI_AUTH_STORAGE_NAMESPACE: 'isolated-unknown-home-runtime',
            APPDATA: roamingSub,
          },
          argv: ['AionUi.exe', `--user-data-dir=${candidateDir}`],
          realAppDataDir: roamingSub,
        })
      ).toThrow(/Refusing isolated userData path overlapping protected directory/);
    } finally {
      userInfoSpy.mockRestore();
    }
  });

  it('guards rendererRecovery, webuiConfig (.tmp & target), and initStorage WriteFile/backup handle nlink & queue-time checks (Round-4 #3)', async () => {
    const isoUd = makeTempDir('aionui-r4-subpaths-ud-');
    const extDir = makeTempDir('aionui-r4-subpaths-ext-');
    const extSentinel = path.join(extDir, 'outside-secret.json');
    const extOriginal = '{"precious":true}';
    writeFileSync(extSentinel, extOriginal, 'utf8');

    mockElectronPathState.userData = isoUd;
    process.env._TEST_ACTIVE_USER_DATA_DIR = isoUd;
    process.env.AIONUI_AUTH_STORAGE_NAMESPACE = 'isolated-r4-guards';
    process.argv = ['AionUi.exe', `--user-data-dir=${isoUd}`];

    // 1) rendererRecovery.ts: hard-linked renderer-recovery.json must NOT be read or overwritten
    const rrHardlink = path.join(isoUd, 'renderer-recovery.json');
    linkSync(extSentinel, rrHardlink);
    vi.resetModules();
    const { createRendererRecoveryPolicy } = await import('@/process/utils/rendererRecovery');
    const policy = createRendererRecoveryPolicy(() => 1_700_000_000_000);
    expect(policy.onCrash('launch-failed')).toEqual({ kind: 'prompt' });
    expect(readFileSync(extSentinel, 'utf8')).toBe(extOriginal);
    rmSync(rrHardlink, { force: true });

    // 2) webuiConfig.ts: hard-linked webui.config.json.tmp and webui.config.json must be rejected
    const webuiTmpHardlink = path.join(isoUd, 'webui.config.json.tmp');
    linkSync(extSentinel, webuiTmpHardlink);
    vi.resetModules();
    const { loadUserWebUIConfig, saveUserWebUIConfig } = await import('@/process/utils/webuiConfig');
    await expect(saveUserWebUIConfig({ port: 25995, allowRemote: false })).rejects.toThrow(/hard-linked file/);
    expect(readFileSync(extSentinel, 'utf8')).toBe(extOriginal);
    rmSync(webuiTmpHardlink, { force: true });

    const webuiCfgHardlink = path.join(isoUd, 'webui.config.json');
    linkSync(extSentinel, webuiCfgHardlink);
    expect(loadUserWebUIConfig()).toEqual({ config: {}, path: null, exists: false });
    await expect(saveUserWebUIConfig({ port: 25995, allowRemote: false })).rejects.toThrow(/hard-linked file/);
    expect(readFileSync(extSentinel, 'utf8')).toBe(extOriginal);
    rmSync(webuiCfgHardlink, { force: true });

    // 3) initStorage.ts: WriteFile rejects hard-linked config file without truncating external target,
    //    and backup() re-verifies paths at writeChain execution time.
    const cfgDir = path.join(isoUd, 'config');
    mkdirSync(cfgDir, { recursive: true });
    vi.resetModules();
    const initStorageMod = await import('@/process/utils/initStorage');
    const cfgFile = path.join(cfgDir, 'aionui-config.txt');
    linkSync(extSentinel, cfgFile);
    await expect(initStorageMod.ProcessConfig.setJson({} as never)).rejects.toThrow(/hard-linked file/);
    expect(readFileSync(extSentinel, 'utf8')).toBe(extOriginal);
    rmSync(cfgFile, { force: true });

    // Queue a backup while target dir is plain, then swap target dir to an external junction before
    // the backup runs in writeChain (by queuing behind a setJson write) — execution-time check must reject!
    await initStorageMod.ProcessConfig.setJson({} as never);
    const bakParent = path.join(isoUd, 'backup-parent');
    const pendingWrite = initStorageMod.ProcessConfig.setJson({} as never);
    const pendingBackup = initStorageMod.ProcessConfig.backup(path.join(bakParent, 'escaped-backup.txt'));
    symlinkSync(extDir, bakParent, process.platform === 'win32' ? 'junction' : 'dir');
    await pendingWrite;
    await expect(pendingBackup).rejects.toThrow(/Refusing symlink or junction|escapes verified isolated userData root/);
    expect(existsSync(path.join(extDir, 'escaped-backup.txt'))).toBe(false);
    expect(existsSync(cfgFile)).toBe(true);
  });

  it('persists and reuses the isolated analyticsId through setSentryDeviceId (Round-5 #2)', async () => {
    const root = startIsolated('aionui-analytics-');
    const { setSentryDeviceId } = await import('@/sentry');
    const { setUser } = await import('@sentry/electron/main');
    const { getOrCreateAnalyticsId } = await import('@/process/utils/analyticsId');

    setSentryDeviceId();
    const { id } = JSON.parse(readFileSync(path.join(root, 'analytics.json'), 'utf8')) as { id: string };
    expect(id).toMatch(/^[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}$/i);
    expect(setUser).toHaveBeenCalledWith({ id });
    expect(getOrCreateAnalyticsId()).toBe(id);
  });

  it('rejects a hard-linked analyticsId without using or overwriting the other file (Round-5 #2)', async () => {
    const root = startIsolated('aionui-analytics-link-');
    const outsideFile = path.join(makeTempDir('aionui-analytics-out-'), 'analytics.json');
    const original = '{"id":"outside-id"}';
    writeFileSync(outsideFile, original);
    linkSync(outsideFile, path.join(root, 'analytics.json'));

    const { getOrCreateAnalyticsId } = await import('@/process/utils/analyticsId');
    expect(getOrCreateAnalyticsId()).not.toBe('outside-id');
    expect(readFileSync(outsideFile, 'utf8')).toBe(original);
  });

  it('rejects a symbolic analyticsId leaf without opening its target (Round-5 #2)', async () => {
    const root = startIsolated('aionui-analytics-symlink-');
    const outsideDir = makeTempDir('aionui-analytics-out-');
    const outsideFile = path.join(outsideDir, 'analytics.json');
    const analyticsPath = path.join(root, 'analytics.json');
    const original = '{"id":"outside-id"}';
    writeFileSync(outsideFile, original);
    try {
      symlinkSync(outsideFile, analyticsPath, 'file');
    } catch (error) {
      // Windows without symlink privileges can still exercise a reparse point at the leaf.
      if (process.platform !== 'win32' || (error as NodeJS.ErrnoException).code !== 'EPERM') throw error;
      symlinkSync(outsideDir, analyticsPath, 'junction');
    }
    const { getOrCreateAnalyticsId } = await import('@/process/utils/analyticsId');
    const open = vi.spyOn(fs, 'openSync');
    syncBuiltinESMExports();

    expect(getOrCreateAnalyticsId()).not.toBe('outside-id');
    expect(open.mock.calls.some(([file]) => file === analyticsPath)).toBe(false);
    expect(readFileSync(outsideFile, 'utf8')).toBe(original);
  });

  it('keeps linked GPU and CDP settings and the legacy registry untouched (Round-5 #2)', async () => {
    const root = startIsolated('aionui-gpu-cdp-');
    delete process.env.AIONUI_CDP_PORT;
    const outsideDir = makeTempDir('aionui-gpu-cdp-out-');
    const gpuFile = path.join(outsideDir, 'gpu.config.json');
    const cdpFile = path.join(outsideDir, 'cdp.config.json');
    const registryName = '.aionui-cdp-registry.json';
    const registryFile = path.join(outsideDir, registryName);
    const gpuContent = '{"lastCrashAt":1,"crashCount":3,"disableHardwareAcceleration":true}';
    const cdpContent = '{"enabled":false}';
    writeFileSync(gpuFile, gpuContent);
    writeFileSync(cdpFile, cdpContent);
    writeFileSync(registryFile, '{}');
    linkSync(gpuFile, path.join(root, 'gpu.config.json'));
    linkSync(cdpFile, path.join(root, 'cdp.config.json'));
    linkSync(registryFile, path.join(root, registryName));
    vi.spyOn(console, 'warn').mockImplementation(() => {});
    const { applyGpuRecoveryFlags, setGpuUserOverride } = await import('@/process/utils/gpuRecovery');
    const { getCdpStatus, saveCdpConfig } = await import('@/process/utils/configureChromium');

    applyGpuRecoveryFlags();
    expect(setGpuUserOverride('force-off')).toMatchObject({ lastCrashAt: null, userOverride: null });
    expect(getCdpStatus().startupEnabled).toBe(true);
    saveCdpConfig({ enabled: true });
    expect(readFileSync(gpuFile, 'utf8')).toBe(gpuContent);
    expect(readFileSync(cdpFile, 'utf8')).toBe(cdpContent);
    expect(existsSync(path.join(root, registryName))).toBe(true);
  });

  it.each(['another inode', 'a hard link'])(
    'rejects a WebUI rename source replaced with %s after close (Round-5 #2)',
    async (replacement) => {
      const root = startIsolated('aionui-webui-rename-');
      const dest = path.join(root, 'webui.config.json');
      const tmp = dest + '.tmp';
      const outside = path.join(makeTempDir('aionui-webui-out-'), 'keep.json');
      const original = '{"port":25808}';
      const sentinel = '{"port":25809}';
      writeFileSync(dest, original);
      writeFileSync(outside, sentinel);
      const { saveUserWebUIConfig } = await import('@/process/utils/webuiConfig');
      const rename = vi.spyOn(fsPromises, 'rename');
      afterNextFileClose(() => {
        renameSync(tmp, tmp + '.original');
        if (replacement === 'a hard link') linkSync(outside, tmp);
        else writeFileSync(tmp, sentinel);
      });

      await expect(saveUserWebUIConfig({ port: 25810 })).rejects.toThrow(/\[Isolation\]/);
      expect(rename).not.toHaveBeenCalled();
      expect(readFileSync(dest, 'utf8')).toBe(original);
      expect(readFileSync(outside, 'utf8')).toBe(sentinel);
    }
  );

  it('rejects a WebUI rename destination linked after the temporary file was written (Round-5 #2)', async () => {
    const root = startIsolated('aionui-webui-dest-');
    const dest = path.join(root, 'webui.config.json');
    const outside = path.join(makeTempDir('aionui-webui-dest-out-'), 'keep.json');
    const sentinel = '{"port":25809}';
    writeFileSync(outside, sentinel);
    const { saveUserWebUIConfig } = await import('@/process/utils/webuiConfig');
    afterNextFileClose(() => linkSync(outside, dest));

    await expect(saveUserWebUIConfig({ port: 25810 })).rejects.toThrow(/hard-linked file/);
    expect(readFileSync(dest, 'utf8')).toBe(sentinel);
    expect(readFileSync(outside, 'utf8')).toBe(sentinel);
  });

  it('publishes sequential WebUI saves using their own temporary file contents (Round-5 #2)', async () => {
    const root = startIsolated('aionui-webui-saves-');
    const { loadUserWebUIConfig, saveUserWebUIConfig } = await import('@/process/utils/webuiConfig');
    const dest = path.join(root, 'webui.config.json');

    await Promise.all([saveUserWebUIConfig({ port: 25808 }), saveUserWebUIConfig({ port: 25809 })]);
    expect(loadUserWebUIConfig()).toEqual({ config: { port: 25809 }, path: dest, exists: true });
    expect(existsSync(dest + '.tmp')).toBe(false);
  });

  it('rejects an initStorage backup source opened after its parent moved outside the root (Round-5 #2)', async () => {
    const root = startIsolated('aionui-backup-source-');
    const { ProcessConfig } = await import('@/process/utils/initStorage');
    await ProcessConfig.setJson({});
    const configDir = path.join(root, 'config');
    const fileName = 'aionui-config.txt';
    const originalConfigDir = path.join(root, 'original-config');
    const outsideDir = makeTempDir('aionui-backup-source-out-');
    const outsideFile = path.join(outsideDir, fileName);
    const backupFile = path.join(root, 'backup', fileName);
    const sentinel = 'outside backup-source sentinel';
    writeFileSync(outsideFile, sentinel);
    const open = fsPromises.open;
    const read = vi.fn();
    vi.spyOn(fsPromises, 'open').mockImplementationOnce(async (file, flags) => {
      expect(flags).toBe(constants.O_RDONLY);
      renameSync(configDir, originalConfigDir);
      symlinkSync(outsideDir, configDir, process.platform === 'win32' ? 'junction' : 'dir');
      const handle = await open(file, flags);
      const readFile = handle.readFile.bind(handle);
      vi.spyOn(handle, 'readFile').mockImplementation(async () => {
        read();
        return readFile();
      });
      return handle;
    });
    vi.spyOn(console, 'error').mockImplementation(() => {});

    await expect(ProcessConfig.backup(backupFile)).rejects.toThrow(/Refusing symlink or junction|escapes/);
    expect(read).not.toHaveBeenCalled();
    expect(existsSync(backupFile)).toBe(false);
    expect(readFileSync(outsideFile, 'utf8')).toBe(sentinel);
    expect(existsSync(path.join(originalConfigDir, fileName))).toBe(true);
  });

  it('returns null for missing isolated files and rejects missing leaves under a junction (Round-5 #2)', async () => {
    const root = startIsolated('aionui-safe-missing-');
    const outsideDir = makeTempDir('aionui-missing-out-');
    const junction = path.join(root, 'directory-link');
    symlinkSync(outsideDir, junction, process.platform === 'win32' ? 'junction' : 'dir');
    const { readVerifiedIsolatedFile, readVerifiedIsolatedFileSync, unlinkVerifiedIsolatedFileSync } =
      await import('@/process/utils/isolatedRuntime');
    const safe = path.join(root, 'missing', 'child.json');
    const unsafe = path.join(junction, 'child.json');

    expect(readVerifiedIsolatedFileSync(root, safe)).toBeNull();
    await expect(readVerifiedIsolatedFile(root, safe)).resolves.toBeNull();
    expect(unlinkVerifiedIsolatedFileSync(root, safe, { allowMissing: true })).toBe(false);
    expect(() => readVerifiedIsolatedFileSync(root, unsafe)).toThrow(/\[Isolation\]/);
    await expect(readVerifiedIsolatedFile(root, unsafe)).rejects.toThrow(/\[Isolation\]/);
  });

  it('checks the opened write handle before truncating any file (Round-5 #2)', async () => {
    const root = startIsolated('aionui-write-handle-');
    const inside = path.join(root, 'config.json');
    const outside = path.join(makeTempDir('aionui-write-handle-out-'), 'config.json');
    writeFileSync(inside, 'inside');
    writeFileSync(outside, 'outside');
    const { writeVerifiedIsolatedFileSync } = await import('@/process/utils/isolatedRuntime');
    const open = fs.openSync;
    vi.spyOn(fs, 'openSync').mockImplementationOnce((file, flags, mode) => {
      expect(file).toBe(inside);
      expect(flags).toBe(constants.O_CREAT | constants.O_RDWR);
      return open(outside, flags, mode);
    });
    syncBuiltinESMExports();

    expect(() => writeVerifiedIsolatedFileSync(root, inside, 'changed')).toThrow(/File identity mismatch/);
    expect(readFileSync(inside, 'utf8')).toBe('inside');
    expect(readFileSync(outside, 'utf8')).toBe('outside');
  });

  it('protects the auto-update diagnostics file from an external hard link (Round-5 #2)', async () => {
    const root = startIsolated('aionui-updater-state-');
    const outsideFile = path.join(makeTempDir('aionui-updater-out-'), 'auto-update-diagnostics.json');
    const original = '{"currentAppVersion":"1.0","events":[]}';
    writeFileSync(outsideFile, original);
    linkSync(outsideFile, path.join(root, 'auto-update-diagnostics.json'));
    const { readAutoUpdateDiagnostics, recordAutoUpdateQuitAndInstall } =
      await import('@/process/services/autoUpdateDiagnostics');

    expect(readAutoUpdateDiagnostics(root)).toBeUndefined();
    recordAutoUpdateQuitAndInstall({ currentAppVersion: '2.0', userDataPath: root });
    expect(readFileSync(outsideFile, 'utf8')).toBe(original);
  });

  it('protects the Sentry report throttle file when startup log reporting runs (Round-5 #2)', async () => {
    const root = startIsolated('aionui-sentry-state-');
    const outsideFile = path.join(makeTempDir('aionui-sentry-out-'), 'sentry-log-report-state.json');
    const original = JSON.stringify({ lastReportAt: Date.now() });
    writeFileSync(outsideFile, original);
    linkSync(outsideFile, path.join(root, 'sentry-log-report-state.json'));
    const { scheduleStartupLogReport } = await import('@/sentry');
    const logError = vi.spyOn(console, 'error').mockImplementation(() => {});
    process.env.SENTRY_DSN = 'mock-report-enabled';
    vi.useFakeTimers();

    scheduleStartupLogReport({ webContents: { isLoading: () => false } } as Parameters<
      typeof scheduleStartupLogReport
    >[0]);
    await vi.advanceTimersByTimeAsync(30_000);
    expect(logError).toHaveBeenCalledWith(
      '[sentry] startup log report failed:',
      expect.objectContaining({ message: 'no log files' })
    );
    expect(readFileSync(outsideFile, 'utf8')).toBe(original);
  });

  it('keeps a replacement installer failure marker after reading the original (Round-5 #2)', async () => {
    const root = startIsolated('aionui-marker-identity-');
    const { consumeInstallerLastFailure, INSTALLER_LAST_FAILURE_FILE_NAME } =
      await import('@/process/services/installerLastFailure');
    const markerFile = path.join(root, INSTALLER_LAST_FAILURE_FILE_NAME);
    const payload = JSON.stringify({
      schemaVersion: 1,
      kind: 'app-cannot-be-closed',
      phase: 'customCheckAppRunning',
      silent: true,
      updated: true,
      retryCount: 2,
      instDir: root,
      logPath: path.join(root, 'installer.log'),
      at: new Date(0).toISOString(),
    });
    writeFileSync(markerFile, payload);
    afterNextFileClose(() => {
      renameSync(markerFile, markerFile + '.original');
      writeFileSync(markerFile, 'replacement');
    });

    await expect(consumeInstallerLastFailure({})).rejects.toThrow(/identity changed before removal/);
    expect(readFileSync(markerFile, 'utf8')).toBe('replacement');
  });

  it('returns prompt instead of relaunch when renderer-recovery.json persistence fails or is rejected by isolation guard (Round-5 #3)', async () => {
    startIsolated('aionui-renderer-persist-');
    const { createRendererRecoveryPolicy, RENDERER_RELOAD_BACKOFF_MS } =
      await import('@/process/utils/rendererRecovery');
    const truncate = vi.spyOn(fs, 'ftruncateSync').mockImplementation(() => {
      throw new Error('simulated write failure');
    });
    syncBuiltinESMExports();
    vi.spyOn(console, 'warn').mockImplementation(() => {});
    expect(createRendererRecoveryPolicy(rendererTestTime).onCrash('launch-failed')).toEqual({ kind: 'prompt' });
    expect(truncate).toHaveBeenCalledTimes(1);
    writeFileSync(path.join(mockElectronPathState.userData, 'renderer-recovery.json'), '{}');
    const ordinary = createRendererRecoveryPolicy(rendererTestTime);
    for (const delayMs of RENDERER_RELOAD_BACKOFF_MS) {
      expect(ordinary.onCrash('crashed')).toEqual({ kind: 'reload', delayMs });
    }
    // Ordinary 4th crash degrades directly to prompt without writing renderer-recovery.json.
    expect(ordinary.onCrash('crashed')).toEqual({ kind: 'prompt' });
    expect(truncate).toHaveBeenCalledTimes(1);
  });

  it('returns prompt if reading the renderer relaunch timestamp fails (Round-5 #3)', async () => {
    const root = startIsolated('aionui-renderer-read-failure-');
    const stateFile = path.join(root, 'renderer-recovery.json');
    const original = '{"lastRelaunchAt":1}';
    writeFileSync(stateFile, original);
    const { createRendererRecoveryPolicy } = await import('@/process/utils/rendererRecovery');
    vi.spyOn(fs, 'readSync').mockImplementationOnce(() => {
      throw new Error('simulated I/O error');
    });
    syncBuiltinESMExports();
    vi.spyOn(console, 'warn').mockImplementation(() => {});

    expect(createRendererRecoveryPolicy(() => 1_700_000_000_000).onCrash('launch-failed')).toEqual({ kind: 'prompt' });
    expect(readFileSync(stateFile, 'utf8')).toBe(original);
  });

  it('leaves corrupt isolated recovery state in place and falls back to prompt (Round-5 #3)', async () => {
    const root = startIsolated('aionui-renderer-corrupt-');
    const stateFile = path.join(root, 'renderer-recovery.json');
    writeFileSync(stateFile, 'corrupt');
    const { createRendererRecoveryPolicy } = await import('@/process/utils/rendererRecovery');
    vi.spyOn(console, 'warn').mockImplementation(() => {});

    expect(createRendererRecoveryPolicy(rendererTestTime).onCrash('launch-failed')).toEqual({ kind: 'prompt' });
    expect(readFileSync(stateFile, 'utf8')).toBe('corrupt');
  });

  it('allows a single relaunch and throttles a fresh policy using the saved timestamp (Round-5 #3)', async () => {
    const root = startIsolated('aionui-renderer-throttle-');
    const { createRendererRecoveryPolicy } = await import('@/process/utils/rendererRecovery');
    expect(createRendererRecoveryPolicy(rendererTestTime).onCrash('launch-failed')).toEqual({ kind: 'relaunch' });
    expect(JSON.parse(readFileSync(path.join(root, 'renderer-recovery.json'), 'utf8'))).toEqual({
      lastRelaunchAt: rendererTestTime(),
    });
    expect(createRendererRecoveryPolicy(() => rendererTestTime() + 10).onCrash('launch-failed')).toEqual({
      kind: 'prompt',
    });
  });

  it('serializes concurrent ProcessChatMessage set and backup operations for the same conversation file on one shared writeChain (Round-5 Y1)', async () => {
    const root = startIsolated('aionui-chat-queue-');
    const { ProcessChatMessage } = await import('@/process/utils/initStorage');
    const conversationId = 'conversation';
    const historyDir = path.join(root, 'config', 'aionui-chat-history');
    const backupDir = path.join(historyDir, 'backup');
    const liveFile = path.join(historyDir, conversationId + '.txt');
    const msgs1: TMessage[] = [{ id: '1', conversation_id: conversationId, type: 'text', content: { content: 'one' } }];
    const msgs2: TMessage[] = [{ id: '2', conversation_id: conversationId, type: 'text', content: { content: 'two' } }];
    const readMessages = (file: string): unknown => JSON.parse(decodeURIComponent(atob(readFileSync(file, 'utf8'))));
    const clock = vi.spyOn(Date, 'now').mockReturnValue(1_700_000_000_000);

    await Promise.all([ProcessChatMessage.set(conversationId, msgs1), ProcessChatMessage.backup(conversationId)]);
    expect(readdirSync(backupDir)).toEqual(['conversation_1700000000000.txt']);
    expect(readMessages(path.join(backupDir, 'conversation_1700000000000.txt'))).toEqual(msgs1);
    expect(existsSync(liveFile)).toBe(false);
    await expect(ProcessChatMessage.get(conversationId)).resolves.toEqual([]);

    clock.mockReturnValue(1_700_000_000_001);
    await Promise.all([
      ProcessChatMessage.set(path.join('nested', '..', conversationId), msgs1),
      ProcessChatMessage.backup(conversationId),
      ProcessChatMessage.set(conversationId, msgs2),
    ]);
    expect(readMessages(path.join(backupDir, 'conversation_1700000000001.txt'))).toEqual(msgs1);
    expect(readMessages(liveFile)).toEqual(msgs2);
    await expect(ProcessChatMessage.get(conversationId)).resolves.toEqual(msgs2);
  });

  it('rejects conversation history traversal even if the destination is inside userData (Round-5 Y1)', async () => {
    const root = startIsolated('aionui-chat-traversal-');
    const { ProcessChatMessage } = await import('@/process/utils/initStorage');
    const id = path.join('..', 'escaped');

    await expect(ProcessChatMessage.set(id, [])).rejects.toThrow(/escapes the conversation history directory/);
    await expect(ProcessChatMessage.get(id)).rejects.toThrow(/escapes the conversation history directory/);
    await expect(ProcessChatMessage.backup(id)).rejects.toThrow(/escapes the conversation history directory/);
    expect(existsSync(path.join(root, 'config', 'escaped.txt'))).toBe(false);
  });

  it('accepts real Windows Electron 37 app.getPath(appData)=<USERPROFILE>\\AppData\\Roaming under 04 while still blocking host home and junction escapes (M2-2)', async () => {
    const isoInstanceRoot = makeTempDir('aionui-04-electron37-');
    const dataDir = path.join(isoInstanceRoot, 'user-data');
    const userProfileIso = path.join(dataDir, 'UserProfile');
    const electron37AppData = path.join(userProfileIso, 'AppData', 'Roaming');
    const roamingIso = path.join(dataDir, 'RoamingAppData');
    const localIso = path.join(dataDir, 'LocalAppData');
    const tempIso = path.join(dataDir, 'Temp');
    for (const d of [dataDir, electron37AppData, roamingIso, localIso, tempIso]) {
      mkdirSync(d, { recursive: true });
    }

    const { resolveCanonicalTargetPath, resolveVerifiedIsolatedUserDataDir } =
      await import('@/process/utils/isolatedRuntime');
    const canonicalData = resolveCanonicalTargetPath(dataDir).canonical;

    // 1) Pure path checks: real Electron 37 shape succeeds when host home is known & outside candidate,
    //    but MUST fail when trustedHostHomeDir is unknown or overlaps candidate.
    const isoEnv = {
      AIONUI_AUTH_STORAGE_NAMESPACE: 'isolated-需求2-样例',
      USERPROFILE: userProfileIso,
      HOME: userProfileIso,
      APPDATA: roamingIso,
      LOCALAPPDATA: localIso,
      TEMP: tempIso,
      TMP: tempIso,
    };

    expect(
      resolveVerifiedIsolatedUserDataDir({
        env: { ...isoEnv, AIONUI_E2E_TEST: '1', AIONUI_E2E_USER_DATA_DIR: dataDir },
        argv: ['AionUi.exe'],
        realAppDataDir: electron37AppData,
        realHomeDir: userProfileIso,
        realTempDir: tempIso,
        trustedHostHomeDir: 'D:\\Users\\ExampleWorkspace',
        platform: 'win32',
      })
    ).toBe(canonicalData);

    expect(() =>
      resolveVerifiedIsolatedUserDataDir({
        env: { ...isoEnv, AIONUI_E2E_TEST: '1', AIONUI_E2E_USER_DATA_DIR: dataDir },
        argv: ['AionUi.exe'],
        realAppDataDir: electron37AppData,
        realHomeDir: userProfileIso,
        realTempDir: tempIso,
        trustedHostHomeDir: '',
        platform: 'win32',
      })
    ).toThrow(/Refusing isolated userData path overlapping protected directory/);

    expect(() =>
      resolveVerifiedIsolatedUserDataDir({
        env: {
          AIONUI_AUTH_STORAGE_NAMESPACE: 'isolated-host-overlap',
          USERPROFILE: 'D:\\Users\\ExampleWorkspace\\UserProfile',
          APPDATA: 'D:\\Users\\ExampleWorkspace\\RoamingAppData',
          LOCALAPPDATA: 'D:\\Users\\ExampleWorkspace\\LocalAppData',
        },
        argv: ['AionUi.exe', '--user-data-dir=D:\\Users\\ExampleWorkspace'],
        realAppDataDir: 'D:\\Users\\ExampleWorkspace\\UserProfile\\AppData\\Roaming',
        realHomeDir: 'D:\\Users\\ExampleWorkspace\\UserProfile',
        trustedHostHomeDir: 'D:\\Users\\ExampleWorkspace',
        platform: 'win32',
      })
    ).toThrow(/Refusing isolated userData path/);

    expect(() =>
      resolveVerifiedIsolatedUserDataDir({
        env: {
          ...isoEnv,
          LOCALAPPDATA: 'D:\\ExampleWorkspace\\UnredirectedHostLocal',
        },
        argv: ['AionUi.exe', '--user-data-dir=D:\\ExampleWorkspace\\UnredirectedHostLocal\\AionUi'],
        realAppDataDir: 'D:\\ExampleWorkspace\\UnredirectedHostLocal\\AionUi\\UserProfile\\AppData\\Roaming',
        realHomeDir: 'D:\\ExampleWorkspace\\UnredirectedHostLocal\\AionUi\\UserProfile',
        trustedHostHomeDir: 'D:\\Users\\ExampleWorkspace',
        platform: 'win32',
      })
    ).toThrow(/Refusing isolated userData path overlapping protected directory/);

    // 2) Live configureChromium + consumeInstallerLastFailure under real Electron 37 pathState (DesktopE2E & NormalStartupUpdateCheck)
    mockElectronPathState.appData = electron37AppData;
    mockElectronPathState.home = userProfileIso;
    mockElectronPathState.temp = tempIso;
    mockElectronPathState.userData = path.join(electron37AppData, 'AionUi');
    mockElectronPathState.sessionData = path.join(electron37AppData, 'AionUi');
    mockElectronPathState.logs = path.join(electron37AppData, 'AionUi', 'logs');

    vi.resetModules();
    Object.assign(process.env, isoEnv, {
      AIONUI_E2E_TEST: '1',
      AIONUI_E2E_USER_DATA_DIR: dataDir,
      AIONUI_DISABLE_AUTO_UPDATE: '1',
      AIONUI_CDP_PORT: '0',
    });
    process.argv = ['AionUi.exe'];

    const electronE2E = await import('electron');
    await import('@/process/utils/configureChromium');
    expect(electronE2E.app.exit).not.toHaveBeenCalled();
    expect(electronE2E.app.setPath).toHaveBeenCalledWith('userData', canonicalData);

    const { consumeInstallerLastFailure } = await import('@/process/services/installerLastFailure');
    await expect(consumeInstallerLastFailure({ appDataDir: electron37AppData })).resolves.toBeNull();

    vi.clearAllMocks();
    vi.resetModules();
    delete process.env.AIONUI_E2E_TEST;
    delete process.env.AIONUI_E2E_USER_DATA_DIR;
    delete process.env.AIONUI_DISABLE_AUTO_UPDATE;
    process.env.AIONUI_MULTI_INSTANCE = '1';
    process.argv = ['AionUi.exe', `--user-data-dir="${dataDir}"`];
    mockElectronPathState.appData = electron37AppData;
    mockElectronPathState.home = userProfileIso;
    mockElectronPathState.temp = tempIso;
    mockElectronPathState.userData = path.join(electron37AppData, 'AionUi');

    const electronNormal = await import('electron');
    await import('@/process/utils/configureChromium');
    expect(electronNormal.app.exit).not.toHaveBeenCalled();
    expect(electronNormal.app.setPath).toHaveBeenCalledWith('userData', canonicalData);

    // 3) Junction at <userData>\UserProfile\AppData escaping outside userData must be rejected
    if (process.platform === 'win32') {
      const outsideAppData = makeTempDir('aionui-04-escape-appdata-');
      mkdirSync(path.join(outsideAppData, 'Roaming'), { recursive: true });
      const badRoot = makeTempDir('aionui-04-bad-junc-');
      const badData = path.join(badRoot, 'user-data');
      const badProfile = path.join(badData, 'UserProfile');
      mkdirSync(badProfile, { recursive: true });
      mkdirSync(path.join(badData, 'RoamingAppData'), { recursive: true });
      mkdirSync(path.join(badData, 'LocalAppData'), { recursive: true });
      mkdirSync(path.join(badData, 'Temp'), { recursive: true });
      symlinkSync(outsideAppData, path.join(badProfile, 'AppData'), 'junction');

      expect(() =>
        resolveVerifiedIsolatedUserDataDir({
          env: {
            AIONUI_AUTH_STORAGE_NAMESPACE: 'isolated-junc-escape',
            USERPROFILE: badProfile,
            HOME: badProfile,
            APPDATA: path.join(badData, 'RoamingAppData'),
            LOCALAPPDATA: path.join(badData, 'LocalAppData'),
            TEMP: path.join(badData, 'Temp'),
            TMP: path.join(badData, 'Temp'),
          },
          argv: ['AionUi.exe', `--user-data-dir="${badData}"`],
          realAppDataDir: path.join(badProfile, 'AppData', 'Roaming'),
          realHomeDir: badProfile,
          realTempDir: path.join(badData, 'Temp'),
          trustedHostHomeDir: 'D:\\Users\\ExampleWorkspace',
          platform: 'win32',
        })
      ).toThrow(/Refusing symlink or junction|escapes verified isolated userData root/);
    }
  });
});
