/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

/**
 * Platform-agnostic application bridge handlers.
 * Safe to use in both Electron and WebUI server mode.
 * Electron-only handlers (restart, devtools, zoom, CDP) remain in applicationBridge.ts.
 */
import os from 'os';
import path from 'path';
import { ipcBridge } from '@/common';
import { createSkillFileService } from '@process/services/skills';
import { getSystemDir, ProcessEnv } from '@process/utils/initStorage';
import {
  isIsolatedDesktopRuntime,
  resolveVerifiedIsolatedUserDataDir,
  sanitizeIsolatedDirConfigWithinRoot,
} from '@process/utils/isolatedRuntime';
import { copyDirectoryRecursively, getConfigPath, getDataPath, resolveCliSafePath } from '@process/utils';

export function initApplicationBridgeCore(): void {
  const skillFiles = createSkillFileService();
  ipcBridge.fs.listSkillFiles.provider(({ skill_location }) => skillFiles.list(skill_location));
  ipcBridge.fs.readSkillFile.provider(({ skill_location, relative_path }) =>
    skillFiles.read(skill_location, relative_path)
  );

  // application.systemInfo is served by the backend via HTTP; updateSystemInfo
  // and getPath below remain buildProvider (true IPC) because they need
  // main-process-only APIs (copyDirectoryRecursively, os.homedir()).
  ipcBridge.application.updateSystemInfo.provider(async ({ cacheDir, workDir, logDir }) => {
    const oldDir = getSystemDir();
    let safeCacheDir = resolveCliSafePath(cacheDir, getConfigPath());
    let safeWorkDir = resolveCliSafePath(workDir, getDataPath());
    let safeLogDir = logDir ? resolveCliSafePath(logDir, oldDir.logDir) : oldDir.logDir;

    if (isIsolatedDesktopRuntime(process.env, process.argv)) {
      const verifiedIsolatedRoot = resolveVerifiedIsolatedUserDataDir({
        env: process.env,
        argv: process.argv,
      });
      const canonicalDirs = sanitizeIsolatedDirConfigWithinRoot(
        { cacheDir: safeCacheDir, workDir: safeWorkDir, logDir: safeLogDir },
        verifiedIsolatedRoot
      );
      safeCacheDir = canonicalDirs.cacheDir ?? safeCacheDir;
      safeWorkDir = canonicalDirs.workDir ?? safeWorkDir;
      safeLogDir = canonicalDirs.logDir ?? safeLogDir;
    }

    if (oldDir.cacheDir !== safeCacheDir) {
      await copyDirectoryRecursively(oldDir.cacheDir, safeCacheDir);
    }
    await ProcessEnv.set('aionui.dir', { cacheDir: safeCacheDir, workDir: safeWorkDir, logDir: safeLogDir });
  });

  ipcBridge.application.getPath.provider(({ name }) => {
    // Resolve common paths without Electron
    const home = os.homedir();
    const map: Record<string, string> = {
      home,
      desktop: path.join(home, 'Desktop'),
      downloads: path.join(home, 'Downloads'),
    };
    return Promise.resolve(map[name] ?? home);
  });
}
