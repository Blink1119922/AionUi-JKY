/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { app } from 'electron';
import * as fs from 'fs';
import * as path from 'path';
import {
  readVerifiedIsolatedFileSync,
  tryResolveVerifiedIsolatedUserDataDir,
  writeVerifiedIsolatedFileSync,
} from './isolatedRuntime';

// 持久化文件：userData/renderer-recovery.json
const STATE_FILE = 'renderer-recovery.json';

// 同一崩溃窗口内的重载退避序列；超出后交由用户确认原地重载或重启应用，避免误杀后台运行中任务。
export const RENDERER_RELOAD_BACKOFF_MS = [0, 1000, 3000];

// 距上次崩溃超过此时间后视作新一轮故障，重置重载计数。
export const RENDERER_CRASH_RESET_MS = 60 * 1000;

// 应用级自动重启的最小间隔；窗口内再次触发则退化为弹窗询问用户，避免重启死循环或静默死窗。
export const RENDERER_RELAUNCH_THROTTLE_MS = 5 * 60 * 1000;

export type RendererCrashAction = { kind: 'reload'; delayMs: number } | { kind: 'relaunch' } | { kind: 'prompt' };

export interface RendererRecoveryPolicy {
  onCrash(reason: string): RendererCrashAction;
  reset(): void;
}

type RecoveryState = {
  lastRelaunchAt?: number;
};

function readLocalStateFile(statePath: string): Buffer | null {
  let stat: fs.Stats;
  try {
    stat = fs.lstatSync(statePath);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return null;
    throw error;
  }
  if (stat.isSymbolicLink() || !stat.isFile() || stat.nlink !== 1) {
    throw new Error(`[RendererRecovery] Recovery state is not a single-link regular file: ${statePath}`);
  }
  return fs.readFileSync(statePath);
}

function readState(): { ok: boolean; state: RecoveryState } {
  try {
    const verifiedRoot = tryResolveVerifiedIsolatedUserDataDir();
    const statePath = path.join(verifiedRoot ?? app.getPath('userData'), STATE_FILE);
    const raw = verifiedRoot
      ? readVerifiedIsolatedFileSync(verifiedRoot, statePath, { label: 'rendererRecoveryFile' })
      : readLocalStateFile(statePath);
    if (raw === null) return { ok: true, state: {} };

    const state = JSON.parse(raw.toString('utf8')) as RecoveryState | null;
    if (
      !state ||
      typeof state !== 'object' ||
      Array.isArray(state) ||
      (state.lastRelaunchAt !== undefined && (!Number.isFinite(state.lastRelaunchAt) || state.lastRelaunchAt < 0))
    ) {
      throw new Error('[RendererRecovery] Invalid relaunch throttle state');
    }
    return { ok: true, state };
  } catch (error) {
    console.warn('[RendererRecovery] Failed to read recovery state:', error);
    return { ok: false, state: {} };
  }
}

function writeState(state: RecoveryState): boolean {
  try {
    const verifiedRoot = tryResolveVerifiedIsolatedUserDataDir();
    const statePath = path.join(verifiedRoot ?? app.getPath('userData'), STATE_FILE);
    const payload = JSON.stringify(state, null, 2);
    if (verifiedRoot) {
      writeVerifiedIsolatedFileSync(verifiedRoot, statePath, payload, { label: 'rendererRecoveryFile' });
    } else {
      fs.writeFileSync(statePath, payload, 'utf8');
    }
    return true;
  } catch (err) {
    console.warn('[RendererRecovery] Failed to write recovery state:', err);
    return false;
  }
}

/**
 * Decides how to recover from a renderer `render-process-gone` event.
 *
 * Ordinary crashes get an in-place reload with backoff; once exhausted, we
 * return `{ kind: 'prompt' }` so the main process asks the user whether to
 * reload the page (preserving running background agents) or restart the app.
 * A `launch-failed` renderer cannot be recovered by reloading (e.g. app files
 * were replaced while running), so it escalates to a throttled app relaunch and
 * falls back to `{ kind: 'prompt' }` if throttled or recovery state is unusable.
 */
export function createRendererRecoveryPolicy(now: () => number = Date.now): RendererRecoveryPolicy {
  let attempts = 0;
  let lastCrashAt = 0;

  const escalateRelaunch = (t: number): RendererCrashAction => {
    const { ok, state } = readState();
    if (!ok || (state.lastRelaunchAt !== undefined && t - state.lastRelaunchAt < RENDERER_RELAUNCH_THROTTLE_MS)) {
      return { kind: 'prompt' };
    }
    if (!writeState({ ...state, lastRelaunchAt: t })) {
      return { kind: 'prompt' };
    }
    return { kind: 'relaunch' };
  };

  return {
    onCrash(reason: string): RendererCrashAction {
      const t = now();
      if (t - lastCrashAt > RENDERER_CRASH_RESET_MS) attempts = 0;
      lastCrashAt = t;

      // Reloading spawns another renderer launch attempt, which hits the same
      // failure — retrying in-place would recreate the crash storm.
      if (reason === 'launch-failed') return escalateRelaunch(t);

      // Do not silently relaunch on ordinary crashes: relaunch kills aioncore
      // and in-flight background agents. Let the user choose via native dialog.
      if (attempts >= RENDERER_RELOAD_BACKOFF_MS.length) return { kind: 'prompt' };
      const delayMs = RENDERER_RELOAD_BACKOFF_MS[attempts];
      attempts++;
      return { kind: 'reload', delayMs };
    },
    reset(): void {
      attempts = 0;
      lastCrashAt = 0;
    },
  };
}
