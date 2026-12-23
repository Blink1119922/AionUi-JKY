/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { act, cleanup, renderHook } from '@testing-library/react';
import { useEffect, useState } from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useQuotaAutoRefresh } from '@renderer/pages/quota/useQuotaAutoRefresh';

const MINUTE = 60_000;

async function advanceBy(milliseconds: number) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(milliseconds);
  });
}

describe('useQuotaAutoRefresh', () => {
  let visibility: DocumentVisibilityState;

  function setVisibility(next: DocumentVisibilityState) {
    visibility = next;
    act(() => {
      document.dispatchEvent(new Event('visibilitychange'));
    });
  }

  beforeEach(() => {
    vi.useFakeTimers();
    localStorage.clear();
    visibility = 'visible';
    vi.spyOn(document, 'visibilityState', 'get').mockImplementation(() => visibility);
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('defaults to off without issuing a refresh on mount', async () => {
    const refresh = vi.fn(async () => {});
    const { result } = renderHook(() => useQuotaAutoRefresh({ active: true, refresh }));

    expect(result.current.intervalMinutes).toBe(0);
    await advanceBy(10 * MINUTE);
    expect(refresh).not.toHaveBeenCalled();
  });

  it.each(['2', '01', 'unknown'])('treats an unsupported stored value (%s) as off', (storedValue) => {
    vi.spyOn(Storage.prototype, 'getItem').mockReturnValue(storedValue);
    const { result } = renderHook(() => useQuotaAutoRefresh({ active: true, refresh: async () => {} }));

    expect(result.current.intervalMinutes).toBe(0);
  });

  it.each([1, 3, 5] as const)('starts the real refresh after %i minutes and remembers the choice', async (minutes) => {
    const refresh = vi.fn(async () => {});
    const first = renderHook(() => useQuotaAutoRefresh({ active: true, refresh }));

    act(() => first.result.current.setIntervalMinutes(minutes));
    first.unmount();

    const second = renderHook(() => useQuotaAutoRefresh({ active: true, refresh }));
    expect(second.result.current.intervalMinutes).toBe(minutes);
    await advanceBy(minutes * MINUTE - 1);
    expect(refresh).not.toHaveBeenCalled();
    await advanceBy(1);
    expect(refresh).toHaveBeenCalledExactlyOnceWith('automatic');
  });

  it('remembers turning auto-refresh off', async () => {
    const refresh = vi.fn(async () => {});
    const first = renderHook(() => useQuotaAutoRefresh({ active: true, refresh }));
    act(() => first.result.current.setIntervalMinutes(1));
    act(() => first.result.current.setIntervalMinutes(0));
    first.unmount();

    const second = renderHook(() => useQuotaAutoRefresh({ active: true, refresh }));
    expect(second.result.current.intervalMinutes).toBe(0);
    await advanceBy(5 * MINUTE);
    expect(refresh).not.toHaveBeenCalled();
  });

  it('still allows auto-refresh for the current panel when browser storage is blocked', async () => {
    vi.spyOn(Storage.prototype, 'getItem').mockImplementation(() => {
      throw new Error('storage blocked');
    });
    vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
      throw new Error('storage blocked');
    });
    const refresh = vi.fn(async () => {});
    const { result } = renderHook(() => useQuotaAutoRefresh({ active: true, refresh }));
    expect(result.current.intervalMinutes).toBe(0);

    act(() => result.current.setIntervalMinutes(1));
    await advanceBy(MINUTE);
    expect(refresh).toHaveBeenCalledExactlyOnceWith('automatic');
  });

  it('discards the old deadline after changing the interval and stops after turning off', async () => {
    const refresh = vi.fn(async () => {});
    const { result } = renderHook(() => useQuotaAutoRefresh({ active: true, refresh }));

    act(() => result.current.setIntervalMinutes(1));
    await advanceBy(MINUTE - 1);
    act(() => result.current.setIntervalMinutes(3));
    await advanceBy(3 * MINUTE - 1);
    expect(refresh).not.toHaveBeenCalled();
    await advanceBy(1);
    expect(refresh).toHaveBeenCalledTimes(1);

    act(() => result.current.setIntervalMinutes(0));
    await advanceBy(6 * MINUTE);
    expect(refresh).toHaveBeenCalledTimes(1);
  });

  it('pauses off-page polling and discards the previous deadline on return', async () => {
    const refresh = vi.fn(async () => {});
    const { result, rerender } = renderHook(({ active }) => useQuotaAutoRefresh({ active, refresh }), {
      initialProps: { active: true },
    });

    act(() => result.current.setIntervalMinutes(1));
    await advanceBy(MINUTE - 1);
    rerender({ active: false });
    await advanceBy(5 * MINUTE);
    expect(refresh).not.toHaveBeenCalled();

    rerender({ active: true });
    await advanceBy(MINUTE - 1);
    expect(refresh).not.toHaveBeenCalled();
    await advanceBy(1);
    expect(refresh).toHaveBeenCalledTimes(1);
  });

  it('waits a full interval in the foreground after being hidden', async () => {
    const refresh = vi.fn(async () => {});
    const { result } = renderHook(() => useQuotaAutoRefresh({ active: true, refresh }));

    act(() => result.current.setIntervalMinutes(1));
    await advanceBy(MINUTE - 1);
    setVisibility('hidden');
    await advanceBy(5 * MINUTE);
    expect(refresh).not.toHaveBeenCalled();

    setVisibility('visible');
    await advanceBy(MINUTE - 1);
    expect(refresh).not.toHaveBeenCalled();
    await advanceBy(1);
    expect(refresh).toHaveBeenCalledTimes(1);
  });

  it('cleans up scheduled work when the panel unmounts', async () => {
    const refresh = vi.fn(async () => {});
    const { result, unmount } = renderHook(() => useQuotaAutoRefresh({ active: true, refresh }));

    act(() => result.current.setIntervalMinutes(1));
    unmount();
    setVisibility('hidden');
    setVisibility('visible');
    await advanceBy(3 * MINUTE);
    expect(refresh).not.toHaveBeenCalled();
  });

  it('keeps the scheduled deadline when the refresh callback changes', async () => {
    const original = vi.fn(async () => {});
    const latest = vi.fn(async () => {});
    const { result, rerender } = renderHook(({ refresh }) => useQuotaAutoRefresh({ active: true, refresh }), {
      initialProps: { refresh: original },
    });

    act(() => result.current.setIntervalMinutes(1));
    await advanceBy(MINUTE - 1);
    rerender({ refresh: latest });
    await advanceBy(1);

    expect(original).not.toHaveBeenCalled();
    expect(latest).toHaveBeenCalledExactlyOnceWith('automatic');
  });

  it.each(['open', 'manual'] as const)('keeps the %s refresh available while auto-refresh is off', async (reason) => {
    const refresh = vi.fn(async () => {});
    const { result } = renderHook(() => useQuotaAutoRefresh({ active: true, refresh }));

    await act(async () => result.current.refreshNow(reason));
    expect(refresh).toHaveBeenCalledExactlyOnceWith(reason);
  });

  it('shows the quota result in a reopened panel while the first open is still pending', async () => {
    const inFlight = new Promise<number>((resolve) => setTimeout(() => resolve(42), MINUTE));
    const readQuota = vi.fn(() => inFlight);

    function useQuotaPanel() {
      const [quota, setQuota] = useState<number | null>(null);
      const { refreshNow } = useQuotaAutoRefresh({
        active: true,
        refresh: async () => setQuota(await readQuota()),
      });
      useEffect(() => {
        void refreshNow('open');
      }, [refreshNow]);
      return quota;
    }

    const first = renderHook(useQuotaPanel);
    await advanceBy(0);
    first.unmount();
    const reopened = renderHook(useQuotaPanel);

    await advanceBy(MINUTE);
    expect(reopened.result.current).toBe(42);
  });

  it('skips scheduled ticks while a slow auto-refresh is still running after remount', async () => {
    const refresh = vi
      .fn<(reason: string) => Promise<void>>()
      .mockImplementationOnce(() => new Promise((resolve) => setTimeout(resolve, 3.5 * MINUTE)));
    refresh.mockResolvedValue(undefined);
    const first = renderHook(() => useQuotaAutoRefresh({ active: true, refresh }));
    act(() => first.result.current.setIntervalMinutes(1));
    await advanceBy(MINUTE);
    first.unmount();

    renderHook(() => useQuotaAutoRefresh({ active: true, refresh }));
    await advanceBy(3 * MINUTE);
    expect(refresh).toHaveBeenCalledExactlyOnceWith('automatic');

    await advanceBy(MINUTE);
    expect(refresh.mock.calls).toEqual([['automatic'], ['automatic']]);
  });

  it('skips a scheduled tick during a slow manual refresh', async () => {
    const refresh = vi
      .fn<(reason: string) => Promise<void>>()
      .mockImplementationOnce(() => new Promise((resolve) => setTimeout(resolve, 1.5 * MINUTE)));
    refresh.mockResolvedValue(undefined);
    const { result } = renderHook(() => useQuotaAutoRefresh({ active: true, refresh }));
    act(() => result.current.setIntervalMinutes(1));
    const manual = result.current.refreshNow('manual');

    await advanceBy(MINUTE);
    expect(refresh).toHaveBeenCalledExactlyOnceWith('manual');
    await advanceBy(MINUTE);
    await manual;
    expect(refresh.mock.calls).toEqual([['manual'], ['automatic']]);
  });

  it('continues polling after a scheduled refresh rejects', async () => {
    const refresh = vi.fn<() => Promise<void>>().mockRejectedValueOnce(new Error('temporary outage'));
    refresh.mockResolvedValue(undefined);
    const { result } = renderHook(() => useQuotaAutoRefresh({ active: true, refresh }));

    act(() => result.current.setIntervalMinutes(1));
    await advanceBy(2 * MINUTE);
    expect(refresh).toHaveBeenCalledTimes(2);
  });

  it('returns a manual refresh error to the caller and allows another attempt', async () => {
    const failure = new Error('temporary outage');
    const refresh = vi.fn<() => Promise<void>>().mockRejectedValueOnce(failure);
    refresh.mockResolvedValue(undefined);
    const { result } = renderHook(() => useQuotaAutoRefresh({ active: true, refresh }));

    await expect(result.current.refreshNow('manual')).rejects.toBe(failure);
    await expect(result.current.refreshNow('manual')).resolves.toBeUndefined();
  });
});
