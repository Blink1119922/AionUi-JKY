/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { spawnSync, type SpawnSyncOptionsWithStringEncoding, type SpawnSyncReturns } from 'node:child_process';
import { join } from 'node:path';

export type DesktopProbeResult =
  | { status: 'not-applicable' }
  | { status: 'interactive' | 'blocked' | 'unknown'; detail: string };

type RunProbe = (
  executable: string,
  args: string[],
  options: SpawnSyncOptionsWithStringEncoding
) => Pick<SpawnSyncReturns<string>, 'stdout' | 'stderr' | 'status' | 'error'>;

/** Inspect the current desktop before a packaged Windows process can acquire the Electron lock. */
export function probeWindowsDesktop({
  platform,
  isPackaged,
  resourcesPath,
  run = spawnSync,
}: {
  platform: NodeJS.Platform;
  isPackaged: boolean;
  resourcesPath: string;
  run?: RunProbe;
}): DesktopProbeResult {
  if (platform !== 'win32' || !isPackaged) return { status: 'not-applicable' };

  const result = run(join(resourcesPath, 'windows-desktop-probe.exe'), [], {
    encoding: 'utf8',
    windowsHide: true,
    timeout: 5_000,
  });
  const detail = result.stdout?.trim() ?? '';
  if (!result.error && detail) {
    if (result.status === 0) return { status: 'interactive', detail };
    if (result.status === 10) return { status: 'blocked', detail: `non-interactive window station; ${detail}` };
    if (result.status === 11) return { status: 'blocked', detail: `background desktop; ${detail}` };
  }
  return {
    status: 'unknown',
    detail: result.error?.message || result.stderr?.trim() || `unexpected probe result (exit=${result.status})`,
  };
}
