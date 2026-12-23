/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type { DesktopProbeResult } from './windowsDesktopProbe';

type StartupInstance = 'blocked' | 'primary' | 'secondary';

/** Decide whether startup may continue before Electron can forward a protocol URL or own the lock. */
export function acquireStartupInstance({
  detectDesktop,
  reportDesktop,
  skipSingleInstanceLock,
  requestSingleInstanceLock,
}: {
  detectDesktop: () => DesktopProbeResult;
  reportDesktop: (result: DesktopProbeResult, elapsedMs: number) => void;
  skipSingleInstanceLock: boolean;
  requestSingleInstanceLock: () => boolean;
}): StartupInstance {
  const started = performance.now();
  const desktop = detectDesktop();
  reportDesktop(desktop, Math.round(performance.now() - started));
  if (desktop.status === 'blocked') return 'blocked';
  return skipSingleInstanceLock || requestSingleInstanceLock() ? 'primary' : 'secondary';
}

/** Only the lock owner (or an authorized multi-instance run) may start a local Core. */
export function registerBackendStartup(startupInstance: StartupInstance, register: () => void): void {
  if (startupInstance === 'primary') register();
}
