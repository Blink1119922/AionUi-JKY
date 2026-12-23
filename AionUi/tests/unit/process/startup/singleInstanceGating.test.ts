/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { join } from 'node:path';
import { describe, expect, it, vi } from 'vitest';
import { acquireStartupInstance, registerBackendStartup } from '@/process/startup/singleInstanceGating';
import { probeWindowsDesktop, type DesktopProbeResult } from '@/process/startup/windowsDesktopProbe';

const providerLink = 'aionui://add-provider?base_url=https%3A%2F%2Fexample.invalid';

function launch(
  desktop: DesktopProbeResult,
  {
    skipLock = false,
    lockAvailable = true,
    deepLinkUrl,
  }: { skipLock?: boolean; lockAvailable?: boolean; deepLinkUrl?: string } = {}
) {
  const detectDesktop = vi.fn(() => desktop);
  const reportDesktop = vi.fn();
  const electron = {
    requestSingleInstanceLock: vi.fn((_additionalData: { deepLinkUrl?: string }) => lockAvailable),
    whenReady: vi.fn(),
  };
  const startupInstance = acquireStartupInstance({
    detectDesktop,
    reportDesktop,
    skipSingleInstanceLock: skipLock,
    requestSingleInstanceLock: () => electron.requestSingleInstanceLock({ deepLinkUrl }),
  });
  registerBackendStartup(startupInstance, electron.whenReady);
  return { ...electron, startupInstance, detectDesktop, reportDesktop };
}

describe('single-instance startup', () => {
  it.each([
    { deepLinkUrl: undefined, skipLock: false },
    { deepLinkUrl: providerLink, skipLock: false },
    { deepLinkUrl: providerLink, skipLock: true },
  ])('stops a background desktop before the lock or Core (%j)', (options) => {
    const result = launch({ status: 'blocked', detail: 'desktop=Background inputDesktop=Default' }, options);
    expect(result.startupInstance).toBe('blocked');
    expect(result.requestSingleInstanceLock).not.toHaveBeenCalled();
    expect(result.whenReady).not.toHaveBeenCalled();
  });

  it.each(['Default', 'CurrentCustomDesktop'])('starts Core on the active %s desktop after checking it', (desktop) => {
    const result = launch({ status: 'interactive', detail: `desktop=${desktop} inputDesktop=${desktop}` });
    expect(result.detectDesktop).toHaveBeenCalledBefore(result.requestSingleInstanceLock);
    expect(result.requestSingleInstanceLock).toHaveBeenCalledBefore(result.whenReady);
    expect(result.whenReady).toHaveBeenCalledTimes(1);
  });

  it.each([undefined, providerLink])('lets Electron notify the primary instance with %s', (deepLinkUrl) => {
    const result = launch({ status: 'interactive', detail: 'Default' }, { lockAvailable: false, deepLinkUrl });
    expect(result.startupInstance).toBe('secondary');
    expect(result.requestSingleInstanceLock).toHaveBeenCalledWith({ deepLinkUrl });
    expect(result.whenReady).not.toHaveBeenCalled();
  });

  it('keeps the visible multi-instance rehearsal available without taking the lock', () => {
    const result = launch({ status: 'interactive', detail: 'Default' }, { skipLock: true });
    expect(result.requestSingleInstanceLock).not.toHaveBeenCalled();
    expect(result.whenReady).toHaveBeenCalledTimes(1);
  });

  it('reports probe errors before continuing to the ordinary single-instance path', () => {
    const error = { status: 'unknown', detail: 'access denied' } as const;
    const result = launch(error);
    expect(result.reportDesktop).toHaveBeenCalledWith(error, expect.any(Number));
    expect(result.reportDesktop).toHaveBeenCalledBefore(result.requestSingleInstanceLock);
    expect(result.whenReady).toHaveBeenCalledTimes(1);
  });
});

describe('bundled Windows desktop probe', () => {
  const packagedWindows = { platform: 'win32', isPackaged: true, resourcesPath: 'isolated resources' } as const;

  it.each([
    { exitCode: 0, stdout: 'station=WinSta0 desktop=Custom inputDesktop=Custom', status: 'interactive' },
    { exitCode: 10, stdout: 'station=Service-0x0 desktop=Default', status: 'blocked' },
    { exitCode: 11, stdout: 'station=WinSta0 desktop=Custom inputDesktop=Default', status: 'blocked' },
  ])('reads the packaged probe result for exit $exitCode', ({ exitCode, stdout, status }) => {
    const run = vi.fn(() => ({ status: exitCode, stdout: `${stdout}\r\n`, stderr: '' }));
    expect(probeWindowsDesktop({ ...packagedWindows, run })).toMatchObject({
      status,
      detail: expect.stringContaining(stdout),
    });
    expect(run).toHaveBeenCalledWith(
      join(packagedWindows.resourcesPath, 'windows-desktop-probe.exe'),
      [],
      expect.objectContaining({ windowsHide: true, encoding: 'utf8' })
    );
  });

  it.each([
    { status: null, stdout: '', stderr: '', error: new Error('spawn ENOENT') },
    { status: null, stdout: '', stderr: '', error: new Error('spawn ETIMEDOUT') },
    { status: 0, stdout: '', stderr: '' },
    { status: 10, stdout: '', stderr: '' },
    { status: 12, stdout: '', stderr: 'GetThreadDesktop failed (Win32 5)' },
    { status: 99, stdout: 'invalid', stderr: '' },
  ])('handles a missing, interrupted or invalid result (%j)', (output) => {
    expect(probeWindowsDesktop({ ...packagedWindows, run: () => output }).status).toBe('unknown');
  });

  it.each([
    { platform: 'win32', isPackaged: false },
    { platform: 'linux', isPackaged: true },
    { platform: 'darwin', isPackaged: true },
  ] as const)('keeps the existing path for $platform, isPackaged=$isPackaged', (runtime) => {
    const run = vi.fn();
    expect(probeWindowsDesktop({ ...packagedWindows, ...runtime, run }).status).toBe('not-applicable');
    expect(run).not.toHaveBeenCalled();
  });
});
