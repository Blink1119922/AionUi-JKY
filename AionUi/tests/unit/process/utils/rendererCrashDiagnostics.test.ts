/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const electronMocks = vi.hoisted(() => ({
  getAppMetrics: vi.fn(),
  getPath: vi.fn(),
  setPath: vi.fn(),
  crashReporterStart: vi.fn(),
}));

vi.mock('electron', () => ({
  app: {
    getAppMetrics: electronMocks.getAppMetrics,
    getPath: electronMocks.getPath,
    setPath: electronMocks.setPath,
  },
  crashReporter: {
    start: electronMocks.crashReporterStart,
  },
}));

import {
  APP_METRICS_MAX_SAMPLES,
  APP_METRICS_SAMPLE_INTERVAL_MS,
  createAppMetricsSampler,
  createRendererCrashPromptHandler,
  initLocalCrashReporter,
  LOCAL_CRASH_DUMPS_MAX_FILES,
  pruneCrashDumpFiles,
  sanitizeAppMetrics,
  shouldStartLocalCrashReporter,
} from '@/process/utils/rendererCrashDiagnostics';
import { resolveEffectiveSentryDsn } from '@/process/utils/sentryDsn';

describe('rendererCrashDiagnostics', () => {
  let tempDir: string;
  let originalSentryDsn: string | undefined;

  beforeEach(() => {
    tempDir = fs.mkdtempSync(path.join(os.tmpdir(), 'aionui-crash-diag-'));
    originalSentryDsn = process.env.SENTRY_DSN;
    delete process.env.SENTRY_DSN;
    vi.clearAllMocks();
  });

  afterEach(() => {
    if (originalSentryDsn === undefined) {
      delete process.env.SENTRY_DSN;
    } else {
      process.env.SENTRY_DSN = originalSentryDsn;
    }
    vi.useRealTimers();
    fs.rmSync(tempDir, { recursive: true, force: true });
  });

  describe('sanitizeAppMetrics & createAppMetricsSampler', () => {
    it('strips non-memory metadata and keeps only process type, pid, and memory byte counts', () => {
      const sanitized = sanitizeAppMetrics([
        {
          type: 'Tab',
          pid: 4242,
          creationTime: 123,
          cpu: { percentCPUUsage: 5, idleWakeupsPerSecond: 1 },
          name: 'Sensitive Conversation Title',
          serviceName: 'secret.service',
          sandboxed: true,
          memory: {
            workingSetSize: 100,
            peakWorkingSetSize: 250,
            privateBytes: 80,
          },
        } as Electron.ProcessMetric,
      ]);

      expect(sanitized).toEqual([
        {
          type: 'Tab',
          pid: 4242,
          workingSetBytes: 100 * 1024,
          peakWorkingSetBytes: 250 * 1024,
          privateBytes: 80 * 1024,
        },
      ]);
      expect(JSON.stringify(sanitized)).not.toContain('Sensitive');
      expect(JSON.stringify(sanitized)).not.toContain('secret.service');
    });

    it('samples every 10s, retains at most 6 rolling samples, and clears its timer on stop()', () => {
      vi.useFakeTimers();
      let currentTime = 1_700_000_000_000;
      let sampleSeq = 0;

      const sampler = createAppMetricsSampler({
        now: () => currentTime,
        getAppMetrics: () => {
          sampleSeq += 1;
          return [
            {
              type: 'Tab',
              pid: 100 + sampleSeq,
              memory: { workingSetSize: sampleSeq * 10, peakWorkingSetSize: sampleSeq * 20 },
            } as Electron.ProcessMetric,
          ];
        },
      });

      sampler.start();
      expect(sampler.getSamples()).toHaveLength(1);

      for (let i = 0; i < 8; i += 1) {
        currentTime += APP_METRICS_SAMPLE_INTERVAL_MS;
        vi.advanceTimersByTime(APP_METRICS_SAMPLE_INTERVAL_MS);
      }

      const retained = sampler.getSamples();
      expect(retained).toHaveLength(APP_METRICS_MAX_SAMPLES);
      // Should keep samples 4..9 (pids 104..109)
      expect(retained.map((entry) => entry.processes[0].pid)).toEqual([104, 105, 106, 107, 108, 109]);

      sampler.stop();
      const beforeAdvance = sampleSeq;
      vi.advanceTimersByTime(APP_METRICS_SAMPLE_INTERVAL_MS * 3);
      expect(sampleSeq).toBe(beforeAdvance);
    });
  });

  describe('local offline crashReporter & .dmp pruning', () => {
    it('skips local crashReporter when SENTRY_DSN is set or in test/CI/headless modes', () => {
      expect(shouldStartLocalCrashReporter({ env: {}, argv: ['AionUi.exe'] })).toBe(true);
      expect(shouldStartLocalCrashReporter({ env: { SENTRY_DSN: 'https://example@sentry.io/1' }, argv: [] })).toBe(
        false
      );
      expect(shouldStartLocalCrashReporter({ env: { AIONUI_E2E_TEST: '1' }, argv: [] })).toBe(false);
      expect(shouldStartLocalCrashReporter({ env: { NODE_ENV: 'test' }, argv: [] })).toBe(false);
      expect(shouldStartLocalCrashReporter({ env: { VITEST: 'true' }, argv: [] })).toBe(false);
      expect(shouldStartLocalCrashReporter({ env: { CI: 'true' }, argv: [] })).toBe(false);
      expect(shouldStartLocalCrashReporter({ env: {}, argv: [], isWebUIMode: true })).toBe(false);
      expect(shouldStartLocalCrashReporter({ env: {}, argv: [], isResetPasswordMode: true })).toBe(false);
      expect(shouldStartLocalCrashReporter({ env: {}, argv: [], isVersionMode: true })).toBe(false);
      expect(shouldStartLocalCrashReporter({ env: {}, argv: ['AionUi.exe', '--headless'] })).toBe(false);
    });

    it('keeps effective SENTRY_DSN consistent across both build-time and runtime env mismatch combinations', () => {
      // Combination 1: build-time DSN baked in, runtime env has no SENTRY_DSN -> Sentry owns crash reporting, local reporter skips.
      expect(resolveEffectiveSentryDsn({ buildTimeDsn: 'https://build@sentry.io/1', runtimeEnv: {} })).toBe(
        'https://build@sentry.io/1'
      );
      expect(
        shouldStartLocalCrashReporter({
          buildTimeSentryDsn: 'https://build@sentry.io/1',
          env: {},
          argv: ['AionUi.exe'],
        })
      ).toBe(false);

      // Combination 2: build-time DSN empty, runtime env provides SENTRY_DSN -> Sentry uses runtime DSN, local reporter skips.
      expect(
        resolveEffectiveSentryDsn({
          buildTimeDsn: '',
          runtimeEnv: { SENTRY_DSN: 'https://runtime@sentry.io/2' },
        })
      ).toBe('https://runtime@sentry.io/2');
      expect(
        shouldStartLocalCrashReporter({
          buildTimeSentryDsn: '',
          env: { SENTRY_DSN: 'https://runtime@sentry.io/2' },
          argv: ['AionUi.exe'],
        })
      ).toBe(false);

      // Neither build-time nor runtime DSN present -> local offline crashReporter starts.
      expect(resolveEffectiveSentryDsn({ buildTimeDsn: '', runtimeEnv: {} })).toBeUndefined();
      expect(
        shouldStartLocalCrashReporter({
          buildTimeSentryDsn: '',
          env: {},
          argv: ['AionUi.exe'],
        })
      ).toBe(true);
    });

    it('keeps at most the 5 newest .dmp files and leaves non-dmp files untouched', () => {
      const reportsDir = path.join(tempDir, 'reports');
      fs.mkdirSync(reportsDir, { recursive: true });
      fs.writeFileSync(path.join(tempDir, 'metadata.txt'), 'keep me');

      for (let i = 1; i <= 8; i += 1) {
        const dumpPath = path.join(reportsDir, `crash-${i}.dmp`);
        fs.writeFileSync(dumpPath, `dump-${i}`);
        const mtime = new Date(1_700_000_000_000 + i * 1000);
        fs.utimesSync(dumpPath, mtime, mtime);
      }

      const deleted = pruneCrashDumpFiles(tempDir, LOCAL_CRASH_DUMPS_MAX_FILES);
      expect(deleted).toBe(3);

      const remaining = fs.readdirSync(reportsDir).toSorted();
      expect(remaining).toEqual(['crash-4.dmp', 'crash-5.dmp', 'crash-6.dmp', 'crash-7.dmp', 'crash-8.dmp']);
      expect(fs.existsSync(path.join(tempDir, 'metadata.txt'))).toBe(true);
    });

    it('starts crashReporter with uploadToServer=false and prunes old dumps when eligible', () => {
      const reportsDir = path.join(tempDir, 'reports');
      fs.mkdirSync(reportsDir, { recursive: true });
      for (let i = 1; i <= 6; i += 1) {
        const dumpPath = path.join(reportsDir, `dump-${i}.dmp`);
        fs.writeFileSync(dumpPath, `dump-${i}`);
        const mtime = new Date(1_700_000_000_000 + i * 1000);
        fs.utimesSync(dumpPath, mtime, mtime);
      }

      const startReporter = vi.fn();
      const result = initLocalCrashReporter({
        env: {},
        argv: ['AionUi.exe'],
        getCrashDumpsDir: () => tempDir,
        startReporter,
      });

      expect(result).toEqual({ started: true, prunedCount: 1, crashDumpsDir: tempDir });
      expect(startReporter).toHaveBeenCalledWith({ uploadToServer: false, compress: false });
      expect(fs.readdirSync(reportsDir)).toHaveLength(5);
    });
  });

  describe('createRendererCrashPromptHandler', () => {
    it('prevents re-entrancy while a dialog is open and routes reload vs restart choices', async () => {
      let resolveBox: ((value: Electron.MessageBoxReturnValue) => void) | undefined;
      const showMessageBox = vi.fn(
        () =>
          new Promise<Electron.MessageBoxReturnValue>((resolve) => {
            resolveBox = resolve;
          })
      );
      const onReload = vi.fn();
      const onRestart = vi.fn();
      const logWarn = vi.fn();

      const handler = createRendererCrashPromptHandler({
        isWindowDestroyed: () => false,
        showMessageBox,
        t: (key) => key,
        onReload,
        onRestart,
        logWarn,
      });

      const first = handler('crashed');
      const duplicate = await handler('crashed');
      expect(duplicate).toBe(false);
      expect(showMessageBox).toHaveBeenCalledTimes(1);

      // User picks button 0 (Reload Page, keep background tasks)
      resolveBox?.({ response: 0, checkboxChecked: false });
      expect(await first).toBe(true);
      expect(onReload).toHaveBeenCalledTimes(1);
      expect(onRestart).not.toHaveBeenCalled();

      // Next crash can open a fresh dialog and pick button 1 (Restart App)
      const second = handler('crashed');
      resolveBox?.({ response: 1, checkboxChecked: false });
      expect(await second).toBe(true);
      expect(onRestart).toHaveBeenCalledTimes(1);
    });
  });
});
