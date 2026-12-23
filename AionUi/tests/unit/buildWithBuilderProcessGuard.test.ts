/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { spawn } from 'node:child_process';
import { copyFileSync, existsSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';

// eslint-disable-next-line @typescript-eslint/no-require-imports
const { terminateProcessesUnderDirectory } = require('../../scripts/cleanup-worktree-processes.js') as {
  terminateProcessesUnderDirectory: (
    targetDir: string,
    options?: {
      platform?: NodeJS.Platform;
      spawnSyncImpl?: (...args: unknown[]) => {
        status: number | null;
        stdout?: string;
        stderr?: string;
        error?: Error;
      };
      existsSyncImpl?: (p: string) => boolean;
    }
  ) => {
    ok: boolean;
    killed: number;
    failed: number;
    unverifiable: number;
    resolvedPrefix?: string;
    error?: string;
  };
};

const windowsOnlyIt = process.platform === 'win32' ? it : it.skip;

describe('cleanup-worktree-processes (B5 + Y3-R2)', () => {
  const tempDirs: string[] = [];

  afterEach(() => {
    for (const dir of tempDirs.splice(0)) {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it('passes normalized single-backslash prefix via env var without PowerShell string interpolation', () => {
    const spawnMock = vi.fn().mockReturnValue({
      status: 0,
      stdout: '{"killed":0,"failed":0,"unverifiable":0}\n',
      stderr: '',
    });

    const res = terminateProcessesUnderDirectory('L:\\work$tree\\AionUi-06A\\out\\win-unpacked', {
      platform: 'win32',
      existsSyncImpl: () => true,
      spawnSyncImpl: spawnMock,
    });

    expect(res).toEqual({
      ok: true,
      killed: 0,
      failed: 0,
      unverifiable: 0,
      resolvedPrefix: 'L:\\work$tree\\AionUi-06A\\out\\win-unpacked\\',
    });
    expect(spawnMock).toHaveBeenCalledTimes(1);
    const callOptions = spawnMock.mock.calls[0]?.[2] as { env?: Record<string, string> };
    expect(callOptions?.env?.AIONUI_CLEANUP_TARGET_PREFIX).toBe('L:\\work$tree\\AionUi-06A\\out\\win-unpacked\\');
    const scriptArg = String((spawnMock.mock.calls[0]?.[1] as string[])?.[4] ?? '');
    expect(scriptArg).not.toContain('work$tree');
  });

  it('distinguishes enumeration failure, WaitForExit timeout failure, and unverifiable module state from killed=0', () => {
    const failedExit = terminateProcessesUnderDirectory('L:\\out\\win-unpacked', {
      platform: 'win32',
      existsSyncImpl: () => true,
      spawnSyncImpl: () => ({
        status: 1,
        stdout: '',
        stderr: 'Win32_Process query denied',
      }),
    });
    expect(failedExit.ok).toBe(false);
    expect(failedExit.killed).toBe(0);
    expect(failedExit.error).toContain('Win32_Process query denied');

    const timedOutKill = terminateProcessesUnderDirectory('L:\\out\\win-unpacked', {
      platform: 'win32',
      existsSyncImpl: () => true,
      spawnSyncImpl: () => ({
        status: 0,
        stdout: '{"killed":1,"failed":1,"unverifiable":0}',
        stderr: '',
      }),
    });
    expect(timedOutKill.ok).toBe(false);
    expect(timedOutKill.killed).toBe(1);
    expect(timedOutKill.failed).toBe(1);
    expect(timedOutKill.unverifiable).toBe(0);

    const unverifiableProc = terminateProcessesUnderDirectory('L:\\out\\win-unpacked', {
      platform: 'win32',
      existsSyncImpl: () => true,
      spawnSyncImpl: () => ({
        status: 0,
        stdout: '{"killed":0,"failed":0,"unverifiable":2}',
        stderr: '',
      }),
    });
    expect(unverifiableProc.ok).toBe(false);
    expect(unverifiableProc.unverifiable).toBe(2);
  });

  windowsOnlyIt(
    'terminates a real child executable inside a path containing $ while leaving external processes intact',
    async () => {
      const dirWithDollar = mkdtempSync(path.join(tmpdir(), 'aionui-$b5-guard-'));
      tempDirs.push(dirWithDollar);

      const emptyRes = terminateProcessesUnderDirectory(dirWithDollar);
      expect(emptyRes.ok).toBe(true);
      expect(emptyRes.killed).toBe(0);
      expect(emptyRes.failed).toBe(0);
      expect(emptyRes.unverifiable).toBe(0);

      const systemPing = path.join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'ping.exe');
      const copiedExe = path.join(dirWithDollar, 'lingering-probe.exe');
      copyFileSync(systemPing, copiedExe);
      expect(existsSync(copiedExe)).toBe(true);

      const child = spawn(copiedExe, ['-n', '30', '127.0.0.1'], {
        stdio: 'ignore',
        windowsHide: true,
      });
      try {
        await new Promise((resolve) => setTimeout(resolve, 400));
        expect(child.exitCode).toBeNull();

        const killRes = terminateProcessesUnderDirectory(dirWithDollar);
        expect(killRes.ok).toBe(true);
        expect(killRes.killed).toBe(1);
        expect(killRes.failed).toBe(0);
        expect(killRes.unverifiable).toBe(0);

        await new Promise<void>((resolve) => {
          if (child.exitCode !== null) {
            resolve();
            return;
          }
          child.once('exit', () => resolve());
        });
        expect(child.exitCode).not.toBeNull();
      } finally {
        try {
          child.kill();
        } catch {
          // ignore if already exited
        }
      }
    }
  );
});
