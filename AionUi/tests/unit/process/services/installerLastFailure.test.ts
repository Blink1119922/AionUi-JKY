import { mkdtempSync, existsSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';

const tempDirs: string[] = [];

const makeAppDataDir = () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'aionui-installer-last-failure-'));
  tempDirs.push(dir);
  return dir;
};

afterEach(async () => {
  const fs = await import('node:fs/promises');
  await Promise.all(tempDirs.splice(0).map((dir) => fs.rm(dir, { recursive: true, force: true })));
});

describe('installerLastFailure service', () => {
  it('consumes a valid installer-last-failure marker once from the AppData AionUi directory', async () => {
    const { consumeInstallerLastFailure, getInstallerLastFailureMarkerPath } =
      await import('@/process/services/installerLastFailure');
    const appDataDir = makeAppDataDir();
    const markerPath = getInstallerLastFailureMarkerPath(appDataDir);

    await import('node:fs/promises').then((fs) => fs.mkdir(path.dirname(markerPath), { recursive: true }));
    writeFileSync(
      markerPath,
      JSON.stringify({
        schemaVersion: 1,
        kind: 'app-cannot-be-closed',
        phase: 'customCheckAppRunning',
        silent: true,
        updated: true,
        retryCount: 3,
        instDir: 'D:\\AionUi',
        logPath: 'C:\\Users\\me\\AppData\\Local\\Temp\\aionui-installer-2.1.27-20260702-151830-ab12cd34ef56.log',
        at: '2026-07-01T00:00:00.000Z',
        blockers: [{ pid: 1234, name: 'AionUi.exe' }],
      })
    );

    const consumed = await consumeInstallerLastFailure({ appDataDir });

    expect(consumed).toMatchObject({
      schemaVersion: 1,
      kind: 'app-cannot-be-closed',
      phase: 'customCheckAppRunning',
      silent: true,
      updated: true,
      retryCount: 3,
      instDir: 'D:\\AionUi',
      logPath: 'C:\\Users\\me\\AppData\\Local\\Temp\\aionui-installer-2.1.27-20260702-151830-ab12cd34ef56.log',
      at: '2026-07-01T00:00:00.000Z',
    });
    expect(consumed?.blockers).toEqual([{ pid: 1234, name: 'AionUi.exe' }]);
    expect(existsSync(markerPath)).toBe(false);
    await expect(consumeInstallerLastFailure({ appDataDir })).resolves.toBeNull();
  });

  it('does not consume malformed marker JSON', async () => {
    const { consumeInstallerLastFailure, getInstallerLastFailureMarkerPath } =
      await import('@/process/services/installerLastFailure');
    const appDataDir = makeAppDataDir();
    const markerPath = getInstallerLastFailureMarkerPath(appDataDir);

    await import('node:fs/promises').then((fs) => fs.mkdir(path.dirname(markerPath), { recursive: true }));
    writeFileSync(markerPath, JSON.stringify({ schemaVersion: 1, kind: 'wrong-kind' }));

    await expect(consumeInstallerLastFailure({ appDataDir })).resolves.toBeNull();
    expect(readFileSync(markerPath, 'utf8')).toContain('wrong-kind');
  });

  it('consumes a valid UTF-8 BOM-prefixed marker written by Windows PowerShell', async () => {
    const { consumeInstallerLastFailure, getInstallerLastFailureMarkerPath } =
      await import('@/process/services/installerLastFailure');
    const appDataDir = makeAppDataDir();
    const markerPath = getInstallerLastFailureMarkerPath(appDataDir);

    await import('node:fs/promises').then((fs) => fs.mkdir(path.dirname(markerPath), { recursive: true }));
    writeFileSync(
      markerPath,
      `\uFEFF${JSON.stringify({
        schemaVersion: 1,
        kind: 'app-cannot-be-closed',
        phase: 'customCheckAppRunning',
        silent: true,
        updated: true,
        retryCount: 3,
        instDir: 'D:\\AionUi',
        logPath: 'C:\\Users\\me\\AppData\\Local\\Temp\\aionui-installer-2.1.27-20260702-151830-ab12cd34ef56.log',
        at: '2026-07-01T00:00:00.000Z',
      })}`,
      'utf8'
    );

    await expect(consumeInstallerLastFailure({ appDataDir })).resolves.toMatchObject({
      kind: 'app-cannot-be-closed',
      logPath: 'C:\\Users\\me\\AppData\\Local\\Temp\\aionui-installer-2.1.27-20260702-151830-ab12cd34ef56.log',
    });
    expect(existsSync(markerPath)).toBe(false);
  });

  it('confines marker consumption to isolated userData and never deletes Roaming\\AionUi marker in isolated mode (R4)', async () => {
    const { consumeInstallerLastFailure, getInstallerLastFailureMarkerPath, INSTALLER_LAST_FAILURE_FILE_NAME } =
      await import('@/process/services/installerLastFailure');
    const roamingAppDataDir = makeAppDataDir();
    const isolatedUserDataDir = makeAppDataDir();
    const roamingMarkerPath = getInstallerLastFailureMarkerPath(roamingAppDataDir);
    const isolatedMarkerPath = path.join(isolatedUserDataDir, INSTALLER_LAST_FAILURE_FILE_NAME);

    await import('node:fs/promises').then((fs) => fs.mkdir(path.dirname(roamingMarkerPath), { recursive: true }));
    const validPayload = JSON.stringify({
      schemaVersion: 1,
      kind: 'app-cannot-be-closed',
      phase: 'customCheckAppRunning',
      silent: true,
      updated: true,
      retryCount: 2,
      instDir: 'L:\\AionUi',
      logPath: 'C:\\Temp\\aionui-installer.log',
      at: '2026-11-22T00:00:00.000Z',
    });
    writeFileSync(roamingMarkerPath, validPayload, 'utf8');

    // 1) Isolated via AIONUI_AUTH_STORAGE_NAMESPACE + --user-data-dir without isolated marker file -> null, Roaming untouched
    await expect(
      consumeInstallerLastFailure({
        appDataDir: roamingAppDataDir,
        env: { AIONUI_AUTH_STORAGE_NAMESPACE: 'isolated-sample' },
        argv: ['AionUi.exe', `--user-data-dir=${isolatedUserDataDir}`],
      })
    ).resolves.toBeNull();
    expect(existsSync(roamingMarkerPath)).toBe(true);

    // 2) Isolated via --user-data-dir -> consumes ONLY isolated marker, Roaming untouched
    writeFileSync(isolatedMarkerPath, validPayload, 'utf8');
    const consumedFromIsolated = await consumeInstallerLastFailure({
      appDataDir: roamingAppDataDir,
      env: {},
      argv: ['AionUi.exe', `--user-data-dir="${isolatedUserDataDir}"`],
    });
    expect(consumedFromIsolated?.instDir).toBe('L:\\AionUi');
    expect(existsSync(isolatedMarkerPath)).toBe(false);
    expect(existsSync(roamingMarkerPath)).toBe(true);

    // 3) Isolated via namespace or E2E flag WITHOUT explicit directory -> throws B1 error, never falls back to Roaming
    await expect(
      consumeInstallerLastFailure({
        appDataDir: roamingAppDataDir,
        env: { AIONUI_AUTH_STORAGE_NAMESPACE: 'isolated-only-ns' },
        argv: ['AionUi.exe'],
      })
    ).rejects.toThrow(/requires an explicit --user-data-dir or AIONUI_E2E_USER_DATA_DIR/);
    expect(existsSync(roamingMarkerPath)).toBe(true);

    // 4) Explicit --user-data-dir pointing to Roaming\AionUi -> throws B1 error, Roaming marker untouched
    await expect(
      consumeInstallerLastFailure({
        appDataDir: roamingAppDataDir,
        env: { AIONUI_AUTH_STORAGE_NAMESPACE: 'isolated-hijack' },
        argv: ['AionUi.exe', `--user-data-dir=${path.join(roamingAppDataDir, 'AionUi')}`],
      })
    ).rejects.toThrow(/Refusing isolated userData path/);
    expect(existsSync(roamingMarkerPath)).toBe(true);
  });
});
