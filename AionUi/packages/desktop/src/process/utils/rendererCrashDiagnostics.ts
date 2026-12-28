/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { app, crashReporter, type MessageBoxOptions, type MessageBoxReturnValue } from 'electron';
import * as fs from 'fs';
import * as path from 'path';
import { resolveVerifiedIsolatedSubpath, tryResolveVerifiedIsolatedUserDataDir } from './isolatedRuntime';
import { resolveEffectiveSentryDsn } from './sentryDsn';

export const APP_METRICS_SAMPLE_INTERVAL_MS = 10_000;
export const APP_METRICS_MAX_SAMPLES = 6;
export const LOCAL_CRASH_DUMPS_MAX_FILES = 5;

const MAX_CRASH_DUMP_SCAN_DEPTH = 3;

export type SanitizedProcessMemoryMetric = {
  type: string;
  pid: number;
  workingSetBytes: number;
  peakWorkingSetBytes: number;
  privateBytes?: number;
};

export type AppMetricsSample = {
  capturedAt: string;
  processes: SanitizedProcessMemoryMetric[];
};

export type AppMetricsSampler = {
  start(): void;
  stop(): void;
  captureNow(): AppMetricsSample | null;
  getSamples(): AppMetricsSample[];
};

export type AppMetricsSamplerDeps = {
  getAppMetrics?: () => Electron.ProcessMetric[];
  now?: () => number;
  intervalMs?: number;
  maxSamples?: number;
};

/**
 * Strips process metrics down to process type, PID, and memory byte counts so
 * crash logs never leak titles, URLs, service names, or command-line arguments.
 */
export function sanitizeAppMetrics(metrics: readonly Electron.ProcessMetric[]): SanitizedProcessMemoryMetric[] {
  return metrics.map((metric) => {
    const entry: SanitizedProcessMemoryMetric = {
      type: metric.type,
      pid: metric.pid,
      workingSetBytes: Math.round((metric.memory?.workingSetSize ?? 0) * 1024),
      peakWorkingSetBytes: Math.round((metric.memory?.peakWorkingSetSize ?? 0) * 1024),
    };
    if (typeof metric.memory?.privateBytes === 'number' && Number.isFinite(metric.memory.privateBytes)) {
      entry.privateBytes = Math.round(metric.memory.privateBytes * 1024);
    }
    return entry;
  });
}

export function createAppMetricsSampler(deps: AppMetricsSamplerDeps = {}): AppMetricsSampler {
  const getAppMetrics = deps.getAppMetrics ?? (() => app.getAppMetrics());
  const now = deps.now ?? Date.now;
  const intervalMs = deps.intervalMs ?? APP_METRICS_SAMPLE_INTERVAL_MS;
  const maxSamples = deps.maxSamples ?? APP_METRICS_MAX_SAMPLES;
  const samples: AppMetricsSample[] = [];
  let timer: ReturnType<typeof setInterval> | null = null;

  const captureNow = (): AppMetricsSample | null => {
    try {
      const sample: AppMetricsSample = {
        capturedAt: new Date(now()).toISOString(),
        processes: sanitizeAppMetrics(getAppMetrics()),
      };
      samples.push(sample);
      if (samples.length > maxSamples) {
        samples.splice(0, samples.length - maxSamples);
      }
      return sample;
    } catch (error) {
      console.warn('[AionUi] Failed to sample app metrics:', error);
      return null;
    }
  };

  return {
    start(): void {
      if (timer !== null) return;
      captureNow();
      timer = setInterval(captureNow, intervalMs);
      timer.unref?.();
    },
    stop(): void {
      if (timer === null) return;
      clearInterval(timer);
      timer = null;
    },
    captureNow,
    getSamples(): AppMetricsSample[] {
      return samples.slice();
    },
  };
}

export type LocalCrashReporterEligibilityOptions = {
  env?: NodeJS.ProcessEnv;
  buildTimeSentryDsn?: string;
  argv?: readonly string[];
  isWebUIMode?: boolean;
  isResetPasswordMode?: boolean;
  isVersionMode?: boolean;
};

export function shouldStartLocalCrashReporter(options: LocalCrashReporterEligibilityOptions = {}): boolean {
  const env = options.env ?? process.env;
  const argv = options.argv ?? process.argv;

  if (resolveEffectiveSentryDsn({ buildTimeDsn: options.buildTimeSentryDsn, runtimeEnv: env })) return false;
  if (env.AIONUI_E2E_TEST === '1') return false;
  if (env.NODE_ENV === 'test' || Boolean(env.VITEST)) return false;
  if (env.CI === 'true' || env.CI === '1' || env.GITHUB_ACTIONS === 'true') return false;
  if (options.isWebUIMode || options.isResetPasswordMode || options.isVersionMode) return false;
  if (
    argv.some(
      (arg) =>
        arg === '--webui' ||
        arg === '--resetpass' ||
        arg === '--version' ||
        arg === '-v' ||
        arg === '--headless' ||
        arg === '--ozone-platform=headless'
    )
  ) {
    return false;
  }
  return true;
}

type DumpFileEntry = {
  filePath: string;
  mtimeMs: number;
};

function collectCrashDumpFiles(dir: string, depth: number, out: DumpFileEntry[]): void {
  if (depth > MAX_CRASH_DUMP_SCAN_DEPTH) return;

  let entries: string[];
  try {
    entries = fs.readdirSync(dir);
  } catch {
    return;
  }

  for (const name of entries) {
    const fullPath = path.join(dir, name);
    let stat: fs.Stats;
    try {
      stat = fs.lstatSync(fullPath);
    } catch {
      continue;
    }
    if (stat.isSymbolicLink()) continue;
    if (stat.isDirectory()) {
      collectCrashDumpFiles(fullPath, depth + 1, out);
      continue;
    }
    if (stat.isFile() && name.toLowerCase().endsWith('.dmp')) {
      out.push({ filePath: fullPath, mtimeMs: stat.mtimeMs });
    }
  }
}

/**
 * Retains at most `maxFiles` newest `.dmp` crash dumps inside `crashDumpsDir`
 * and deletes older ones so offline dumps do not accumulate unboundedly on disk.
 */
export function pruneCrashDumpFiles(crashDumpsDir: string, maxFiles = LOCAL_CRASH_DUMPS_MAX_FILES): number {
  if (!crashDumpsDir || maxFiles < 0) return 0;

  const files: DumpFileEntry[] = [];
  collectCrashDumpFiles(crashDumpsDir, 0, files);
  if (files.length <= maxFiles) return 0;

  files.sort((a, b) => b.mtimeMs - a.mtimeMs || b.filePath.localeCompare(a.filePath));
  const stale = files.slice(maxFiles);
  let deleted = 0;

  for (const entry of stale) {
    try {
      fs.unlinkSync(entry.filePath);
      deleted += 1;
    } catch (error) {
      console.warn(`[AionUi] Failed to prune old crash dump ${entry.filePath}:`, error);
    }
  }
  return deleted;
}

export type InitLocalCrashReporterOptions = LocalCrashReporterEligibilityOptions & {
  maxFiles?: number;
  startReporter?: (options: Electron.CrashReporterStartOptions) => void;
  getCrashDumpsDir?: () => string;
  setCrashDumpsDir?: (dir: string) => void;
};

export type InitLocalCrashReporterResult = {
  started: boolean;
  prunedCount: number;
  crashDumpsDir?: string;
};

export function initLocalCrashReporter(options: InitLocalCrashReporterOptions = {}): InitLocalCrashReporterResult {
  if (!shouldStartLocalCrashReporter(options)) {
    return { started: false, prunedCount: 0 };
  }

  const maxFiles = options.maxFiles ?? LOCAL_CRASH_DUMPS_MAX_FILES;
  const startReporter = options.startReporter ?? ((opts) => crashReporter.start(opts));
  const getCrashDumpsDir = options.getCrashDumpsDir ?? (() => app.getPath('crashDumps'));
  const setCrashDumpsDir = options.setCrashDumpsDir ?? ((dir) => app.setPath('crashDumps', dir));

  try {
    const verifiedIsolatedRoot = tryResolveVerifiedIsolatedUserDataDir();
    if (verifiedIsolatedRoot) {
      const isolatedDumpsDir = resolveVerifiedIsolatedSubpath(
        verifiedIsolatedRoot,
        path.join(verifiedIsolatedRoot, 'crashDumps'),
        { label: 'isolatedCrashDumpsDir' }
      );
      fs.mkdirSync(isolatedDumpsDir, { recursive: true });
      setCrashDumpsDir(isolatedDumpsDir);
    }

    const crashDumpsDir = getCrashDumpsDir();
    const prunedCount = pruneCrashDumpFiles(crashDumpsDir, maxFiles);
    startReporter({
      uploadToServer: false,
      compress: false,
    });
    console.info(
      `[AionUi] Local offline crashReporter started (uploadToServer=false, dir=${crashDumpsDir}, pruned=${prunedCount})`
    );
    return { started: true, prunedCount, crashDumpsDir };
  } catch (error) {
    console.warn('[AionUi] Failed to start local offline crashReporter:', error);
    return { started: false, prunedCount: 0 };
  }
}

export type RendererCrashPromptDeps = {
  isWindowDestroyed: () => boolean;
  showMessageBox: (options: MessageBoxOptions) => Promise<MessageBoxReturnValue>;
  t: (key: string, options?: { defaultValue?: string }) => string;
  onReload: () => void;
  onRestart: () => void;
  logWarn?: (message: string, ...args: unknown[]) => void;
  logError?: (message: string, ...args: unknown[]) => void;
};

/**
 * Re-entrancy-guarded native dialog handler for `{ kind: 'prompt' }` recovery
 * decisions. Lets the user reload the renderer while keeping background tasks
 * alive, or explicitly restart the whole app.
 */
export function createRendererCrashPromptHandler(deps: RendererCrashPromptDeps): (reason: string) => Promise<boolean> {
  let promptOpen = false;
  const logWarn = deps.logWarn ?? console.warn;
  const logError = deps.logError ?? console.error;

  return async (reason: string): Promise<boolean> => {
    if (promptOpen) {
      logWarn(`[AionUi] Renderer crash recovery dialog already open; skipping duplicate prompt (reason=${reason})`);
      return false;
    }
    if (deps.isWindowDestroyed()) {
      return false;
    }

    promptOpen = true;
    try {
      const result = await deps.showMessageBox({
        type: 'warning',
        title: deps.t('common.rendererCrash.title', { defaultValue: 'Page Stopped Responding' }),
        message: deps.t('common.rendererCrash.message', {
          defaultValue: 'The AionUi window stopped unexpectedly after multiple recovery attempts.',
        }),
        detail: deps.t('common.rendererCrash.detail', {
          defaultValue:
            'Choose "Reload Page" to refresh the window while keeping running background agents and tasks alive, or "Restart App" to restart everything (which will stop running tasks).',
        }),
        buttons: [
          deps.t('common.rendererCrash.reloadButton', { defaultValue: 'Reload Page (Keep Background Tasks)' }),
          deps.t('common.rendererCrash.restartButton', { defaultValue: 'Restart App (Stops Running Tasks)' }),
        ],
        defaultId: 0,
        noLink: true,
      });

      if (result.response === 1) {
        logWarn(`[AionUi] User chose to restart app after renderer crash (reason=${reason})`);
        deps.onRestart();
        return true;
      }

      if (!deps.isWindowDestroyed()) {
        deps.onReload();
      }
      return true;
    } catch (error) {
      logError('[AionUi] Failed to show renderer crash recovery dialog:', error);
      return false;
    } finally {
      promptOpen = false;
    }
  };
}
