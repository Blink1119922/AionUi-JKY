/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { act, renderHook } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { BackendHttpError } from '@/common/adapter/httpBridge';
import type {
  CrossTeamInboxChangedEvent,
  CrossTeamInboxSnapshot,
  CrossTeamInboxState,
  CrossTeamNoticeItem,
  CrossTeamRefreshOptions,
} from '@/common/types/team/crossTeamInbox';
import { CROSS_TEAM_POLL_INTERVAL_MS } from '@/common/utils/crossTeamInboxCore';

const mocks = vi.hoisted(() => {
  const desktopStateHandlers: Array<(state: CrossTeamInboxState) => void> = [];
  const changedHandlers: Array<(event: CrossTeamInboxChangedEvent) => void> = [];
  const reconnectedHandlers: Array<() => void> = [];
  return {
    isElectron: false,
    pathname: '/guid',
    auth: {
      user: { id: 'user-1', username: 'alice' } as { id: string; username: string } | null,
      status: 'authenticated' as 'authenticated' | 'unauthenticated' | 'checking',
    },
    notificationEnabled: true,
    navigate: vi.fn(),
    getSnapshot: vi.fn<() => Promise<CrossTeamInboxSnapshot>>(),
    markRead: vi.fn<(p: { notice_id: string }) => Promise<CrossTeamInboxSnapshot>>(),
    desktopGetState: vi.fn<() => Promise<CrossTeamInboxState>>(),
    desktopRefresh: vi.fn<(options?: CrossTeamRefreshOptions) => Promise<CrossTeamInboxState>>(),
    desktopMarkRead: vi.fn<(p: { notice_id: string }) => Promise<CrossTeamInboxState>>(),
    ensureSession: vi.fn(),
    desktopStateHandlers,
    changedHandlers,
    reconnectedHandlers,
  };
});

vi.mock('@/renderer/utils/platform', () => ({
  isElectronDesktop: () => mocks.isElectron,
}));

vi.mock('react-router-dom', () => ({
  useLocation: () => ({ pathname: mocks.pathname }),
  useNavigate: () => mocks.navigate,
}));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (_key: string, opts?: { defaultValue?: string }) => opts?.defaultValue ?? _key,
  }),
}));

vi.mock('@/renderer/hooks/context/AuthContext', () => ({
  useAuth: () => mocks.auth,
}));

vi.mock('@/common/config/configService', () => ({
  configService: {
    get: () => mocks.notificationEnabled,
  },
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    crossTeamInbox: {
      getSnapshot: { invoke: () => mocks.getSnapshot() },
      markRead: { invoke: (p: { notice_id: string }) => mocks.markRead(p) },
      changed: {
        on: (cb: (event: CrossTeamInboxChangedEvent) => void) => {
          mocks.changedHandlers.push(cb);
          return () => {
            const idx = mocks.changedHandlers.indexOf(cb);
            if (idx >= 0) mocks.changedHandlers.splice(idx, 1);
          };
        },
      },
      desktopGetState: { invoke: () => mocks.desktopGetState() },
      desktopRefresh: {
        invoke: (options?: CrossTeamRefreshOptions) =>
          options !== undefined ? mocks.desktopRefresh(options) : mocks.desktopRefresh(),
      },
      desktopMarkRead: { invoke: (p: { notice_id: string }) => mocks.desktopMarkRead(p) },
      desktopStateChanged: {
        on: (cb: (state: CrossTeamInboxState) => void) => {
          mocks.desktopStateHandlers.push(cb);
          return () => {
            const idx = mocks.desktopStateHandlers.indexOf(cb);
            if (idx >= 0) mocks.desktopStateHandlers.splice(idx, 1);
          };
        },
      },
    },
    realtime: {
      reconnected: {
        on: (cb: () => void) => {
          mocks.reconnectedHandlers.push(cb);
          return () => {
            const idx = mocks.reconnectedHandlers.indexOf(cb);
            if (idx >= 0) mocks.reconnectedHandlers.splice(idx, 1);
          };
        },
      },
    },
    team: {
      ensureSession: { invoke: (...args: unknown[]) => mocks.ensureSession(...args) },
      created: { on: () => () => {} },
      renamed: { on: () => () => {} },
      removed: { on: () => () => {} },
    },
  },
}));

import {
  markCrossTeamNoticeReadAction,
  resetCrossTeamInboxStoreForTest,
  useCrossTeamInbox,
  useCrossTeamInboxSync,
} from '@/renderer/pages/team/hooks/useCrossTeamInboxStore';

const makeItem = (over: Partial<CrossTeamNoticeItem> = {}): CrossTeamNoticeItem => ({
  notice_id: 'n1',
  source_team_id: 'team-a',
  source_slot_id: 's1',
  target_team_id: 'team-b',
  target_slot_id: 's2',
  reason: 'exception',
  summary: 'RAW_SENSITIVE_SUMMARY_TEXT',
  resource: 'build',
  coord_msg_id: '42',
  status: 'queued_busy',
  persisted: true,
  revision: 1,
  accepted_at: 1797942800000,
  updated_at: 1797942800000,
  started_at: null,
  read_at: null,
  error_code: null,
  execution_error: null,
  ...over,
});

const makeSnap = (revision: number, items: CrossTeamNoticeItem[]): CrossTeamInboxSnapshot => ({
  revision,
  counts: {
    'team-b': {
      unread: items.filter((i) => i.read_at === null).length,
      pending: items.filter((i) => i.status.startsWith('queued_')).length,
      failed: items.filter((i) => i.status === 'failed').length,
    },
  },
  items,
});

describe('useCrossTeamInboxSync', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    resetCrossTeamInboxStoreForTest();
    mocks.isElectron = false;
    mocks.pathname = '/guid';
    mocks.auth = { user: { id: 'user-1', username: 'alice' }, status: 'authenticated' };
    mocks.notificationEnabled = true;
    mocks.navigate.mockClear();
    mocks.getSnapshot.mockReset();
    mocks.markRead.mockReset();
    mocks.desktopGetState.mockReset();
    mocks.desktopRefresh.mockReset();
    mocks.desktopMarkRead.mockReset();
    mocks.ensureSession.mockReset();
    mocks.desktopStateHandlers.length = 0;
    mocks.changedHandlers.length = 0;
    mocks.reconnectedHandlers.length = 0;
  });

  afterEach(() => {
    resetCrossTeamInboxStoreForTest();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('in Electron desktop mode creates zero renderer intervals and delegates refresh/markRead to main process', async () => {
    mocks.isElectron = true;
    const stateRev1: CrossTeamInboxState = {
      userKey: 'local',
      stateSeq: 1,
      snapshot: makeSnap(1, [makeItem()]),
      stale: false,
      errorCode: null,
      lastSuccessAt: 1000,
      lastErrorAt: null,
      hasLoadedOnce: true,
    };
    const stateRev2: CrossTeamInboxState = {
      userKey: 'local',
      stateSeq: 2,
      snapshot: makeSnap(2, [makeItem({ read_at: 1797942999000, revision: 2 })]),
      stale: false,
      errorCode: null,
      lastSuccessAt: 2000,
      lastErrorAt: null,
      hasLoadedOnce: true,
    };
    let resolveLateGetState: ((state: CrossTeamInboxState) => void) | null = null;
    mocks.desktopGetState.mockImplementation(
      () =>
        new Promise<CrossTeamInboxState>((resolve) => {
          resolveLateGetState = resolve;
        })
    );
    mocks.desktopRefresh.mockResolvedValue(stateRev2);

    const { result, rerender } = renderHook(() => {
      useCrossTeamInboxSync();
      return useCrossTeamInbox();
    });

    // Live push delivers rev 2 before initial getState resolves with older rev 1
    await act(async () => {
      mocks.desktopStateHandlers.forEach((cb) => cb(stateRev2));
      resolveLateGetState?.(stateRev1);
      await Promise.resolve();
    });

    expect(mocks.desktopGetState).toHaveBeenCalledTimes(1);
    expect(mocks.desktopRefresh).toHaveBeenCalledTimes(1);
    expect(mocks.getSnapshot).not.toHaveBeenCalled();
    // Late getState(rev=1, seq=1) must NOT overwrite live state(rev=2, seq=2)
    expect(result.current.snapshot?.revision).toBe(2);
    expect(result.current.snapshot?.items[0].read_at).toBe(1797942999000);

    // Advancing 60s must NOT trigger renderer polling in Electron (main process owns the single poller)
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS * 4);
    });
    expect(mocks.desktopRefresh).toHaveBeenCalledTimes(1);
    expect(mocks.getSnapshot).not.toHaveBeenCalled();

    // Opening a team triggers immediate refresh ONLY — never markRead, never ensureSession
    mocks.pathname = '/team/team-b';
    rerender();
    await act(async () => {
      await Promise.resolve();
    });
    expect(mocks.desktopRefresh).toHaveBeenCalledTimes(2);
    expect(mocks.desktopMarkRead).not.toHaveBeenCalled();
    expect(mocks.markRead).not.toHaveBeenCalled();
    expect(mocks.ensureSession).not.toHaveBeenCalled();

    // WS reconnect & window focus trigger immediate desktopRefresh
    await act(async () => {
      mocks.reconnectedHandlers.forEach((cb) => cb());
      window.dispatchEvent(new Event('focus'));
      await Promise.resolve();
    });
    expect(mocks.desktopRefresh).toHaveBeenCalledTimes(4);
  });

  it('in WebUI mode polls on a single 15s exit, clears cache on user switch, preserves stale state on 503, and sends generic hidden-tab notification', async () => {
    mocks.isElectron = false;
    const notifications: Array<{ title: string; options?: NotificationOptions; click?: () => void }> = [];

    class FakeBrowserNotification {
      static permission = 'granted';
      clickHandler?: () => void;
      close = vi.fn();
      constructor(title: string, options?: NotificationOptions) {
        const record = { title, options, click: undefined as (() => void) | undefined };
        notifications.push(record);
        this.record = record;
      }
      record: { title: string; options?: NotificationOptions; click?: () => void };
      addEventListener(event: string, cb: () => void) {
        if (event === 'click') {
          this.clickHandler = cb;
          this.record.click = cb;
        }
      }
    }

    vi.stubGlobal('Notification', FakeBrowserNotification);
    Object.defineProperty(window, 'isSecureContext', { value: true, configurable: true });
    Object.defineProperty(document, 'hidden', { value: true, configurable: true });
    const focusSpy = vi.spyOn(window, 'focus').mockImplementation(() => {});

    mocks.getSnapshot
      .mockResolvedValueOnce(makeSnap(0, []))
      .mockResolvedValueOnce(makeSnap(1, [makeItem({ notice_id: 'n1', status: 'queued_busy' })]))
      .mockRejectedValueOnce(
        new BackendHttpError({
          method: 'GET',
          path: '/api/cross-team-inbox',
          status: 503,
          body: { status: 'failed', persisted: false, error_code: 'STORE_UNAVAILABLE' },
        })
      );

    const { result, rerender } = renderHook(() => {
      useCrossTeamInboxSync();
      return useCrossTeamInbox();
    });

    // Baseline poll (rev 0) emits zero notifications
    await act(async () => {
      await Promise.resolve();
    });
    expect(mocks.getSnapshot).toHaveBeenCalledTimes(1);
    expect(result.current.snapshot?.revision).toBe(0);
    expect(notifications).toHaveLength(0);

    // 15s poll delivers newly added n1 -> fires generic hidden-tab notification once
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });

    expect(mocks.getSnapshot).toHaveBeenCalledTimes(2);
    expect(result.current.snapshot?.revision).toBe(1);
    expect(notifications).toHaveLength(1);
    expect(notifications[0].options?.tag).toBe('cross-team:user-1:n1:pending');
    expect(notifications[0].options?.body).not.toContain('RAW_SENSITIVE_SUMMARY_TEXT');

    // Clicking browser notification navigates to /team/team-b without marking cross-team notice read
    notifications[0].click?.();
    expect(focusSpy).toHaveBeenCalledTimes(1);
    expect(mocks.navigate).toHaveBeenCalledWith('/team/team-b');
    expect(mocks.markRead).not.toHaveBeenCalled();

    // 15s poll fails with 503 -> retains old snapshot and marks stale
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });
    expect(result.current.stale).toBe(true);
    expect(result.current.errorCode).toBe('STORE_UNAVAILABLE');
    expect(result.current.snapshot?.items).toHaveLength(1);

    // Explicit markRead sends PUT and updates snapshot
    mocks.markRead.mockResolvedValueOnce(
      makeSnap(2, [makeItem({ notice_id: 'n1', status: 'queued_busy', read_at: 1797942999000, revision: 2 })])
    );
    await act(async () => {
      await markCrossTeamNoticeReadAction('n1');
    });
    expect(mocks.markRead).toHaveBeenCalledWith({ notice_id: 'n1' });
    expect(result.current.stale).toBe(false);
    expect(result.current.snapshot?.counts['team-b']).toEqual({ unread: 0, pending: 1, failed: 0 });

    // User switch hides user-1's data without erasing it; switching back restores user-1's bucket
    mocks.auth = { user: { id: 'user-2', username: 'bob' }, status: 'authenticated' };
    mocks.getSnapshot.mockResolvedValueOnce({ revision: 0, counts: {}, items: [] });
    rerender();
    expect(result.current.state.userKey).toBe('user-2');
    expect(result.current.snapshot).toBeNull();

    await act(async () => {
      await Promise.resolve();
    });
    expect(result.current.snapshot).toEqual({ revision: 0, counts: {}, items: [] });

    // Switching back to user-1 preserves user-1's isolated state & dedupe keys (no repeat notification for n1)
    mocks.auth = { user: { id: 'user-1', username: 'alice' }, status: 'authenticated' };
    mocks.getSnapshot.mockResolvedValueOnce(
      makeSnap(2, [makeItem({ notice_id: 'n1', status: 'queued_busy', read_at: 1797942999000, revision: 2 })])
    );
    rerender();
    expect(result.current.state.userKey).toBe('user-1');
    expect(result.current.snapshot?.revision).toBe(2);
    await act(async () => {
      await Promise.resolve();
    });
    expect(notifications).toHaveLength(1);
    expect(mocks.ensureSession).not.toHaveBeenCalled();
  });

  it('in WebUI foreground mode suppresses notifications for both current and other teams while updating badges, and notifies once in background unless disabled', async () => {
    mocks.isElectron = false;
    mocks.pathname = '/team/team-a';
    const notifications: Array<{ title: string; options?: NotificationOptions }> = [];

    class FakeBrowserNotification {
      static permission = 'granted';
      close = vi.fn();
      constructor(title: string, options?: NotificationOptions) {
        notifications.push({ title, options });
      }
      addEventListener() {}
    }

    vi.stubGlobal('Notification', FakeBrowserNotification);
    Object.defineProperty(window, 'isSecureContext', { value: true, configurable: true });
    Object.defineProperty(document, 'hidden', { value: false, configurable: true });

    const snapWithTeams = (revision: number, items: CrossTeamNoticeItem[]): CrossTeamInboxSnapshot => {
      const counts: CrossTeamInboxSnapshot['counts'] = {};
      for (const item of items) {
        const entry = counts[item.target_team_id] ?? { unread: 0, pending: 0, failed: 0 };
        if (item.read_at === null) entry.unread += 1;
        if (item.status.startsWith('queued_')) entry.pending += 1;
        if (item.status === 'failed') entry.failed += 1;
        counts[item.target_team_id] = entry;
      }
      return { revision, counts, items };
    };

    const nOther = makeItem({ notice_id: 'n-other', target_team_id: 'team-b', status: 'queued_busy', revision: 1 });
    const nSame = makeItem({ notice_id: 'n-same', target_team_id: 'team-a', status: 'queued_busy', revision: 2 });
    const nBg = makeItem({ notice_id: 'n-bg', target_team_id: 'team-b', status: 'queued_busy', revision: 3 });
    const nDisabled = makeItem({
      notice_id: 'n-disabled',
      target_team_id: 'team-b',
      status: 'queued_busy',
      revision: 4,
    });

    mocks.getSnapshot
      .mockResolvedValueOnce(snapWithTeams(0, []))
      .mockResolvedValueOnce(snapWithTeams(1, [nOther]))
      .mockResolvedValueOnce(snapWithTeams(2, [nOther, nSame]))
      .mockResolvedValueOnce(snapWithTeams(3, [nOther, nSame, nBg]))
      .mockResolvedValueOnce(snapWithTeams(3, [nOther, nSame, nBg]))
      .mockResolvedValueOnce(snapWithTeams(4, [nOther, nSame, nBg, nDisabled]));

    const { result } = renderHook(() => {
      useCrossTeamInboxSync();
      return useCrossTeamInbox();
    });

    // Baseline poll (rev 0)
    await act(async () => {
      await Promise.resolve();
    });
    expect(notifications).toHaveLength(0);

    // Foreground on /team/team-a: notice targeting OTHER team (team-b) MUST NOT notify, only update badge
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });
    expect(notifications).toHaveLength(0);
    expect(result.current.snapshot?.counts['team-b']).toEqual({ unread: 1, pending: 1, failed: 0 });

    // Foreground on /team/team-a: notice targeting CURRENT team (team-a) MUST NOT notify, only update badge
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });
    expect(notifications).toHaveLength(0);
    expect(result.current.snapshot?.counts['team-a']).toEqual({ unread: 1, pending: 1, failed: 0 });

    // Background tab with notifications enabled: notifies ONCE for n-bg
    Object.defineProperty(document, 'hidden', { value: true, configurable: true });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });
    expect(notifications).toHaveLength(1);
    expect(notifications[0].options?.tag).toBe('cross-team:user-1:n-bg:pending');

    // Repeated poll in background does NOT re-notify for n-bg
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });
    expect(notifications).toHaveLength(1);

    // Background tab with notification setting disabled: suppresses popup while still updating badge counts
    mocks.notificationEnabled = false;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });
    expect(notifications).toHaveLength(1);
    expect(result.current.snapshot?.counts['team-b']).toEqual({ unread: 3, pending: 3, failed: 0 });
  });

  it('clears active user and invalidates in-flight GET on unmount (logout) so late responses neither restore snapshot nor fire notifications', async () => {
    mocks.isElectron = false;
    const notifications: Array<{ title: string; options?: NotificationOptions }> = [];

    class FakeBrowserNotification {
      static permission = 'granted';
      close = vi.fn();
      constructor(title: string, options?: NotificationOptions) {
        notifications.push({ title, options });
      }
      addEventListener() {}
    }

    vi.stubGlobal('Notification', FakeBrowserNotification);
    Object.defineProperty(window, 'isSecureContext', { value: true, configurable: true });
    Object.defineProperty(document, 'hidden', { value: true, configurable: true });

    let resolveLateGet: ((snap: CrossTeamInboxSnapshot) => void) | null = null;
    mocks.getSnapshot
      .mockResolvedValueOnce(makeSnap(1, [makeItem({ notice_id: 'n-old', status: 'queued_busy', revision: 1 })]))
      .mockImplementationOnce(
        () =>
          new Promise<CrossTeamInboxSnapshot>((resolve) => {
            resolveLateGet = resolve;
          })
      );

    const { result, unmount } = renderHook(() => {
      useCrossTeamInboxSync();
      return useCrossTeamInbox();
    });

    await act(async () => {
      await Promise.resolve();
    });
    expect(result.current.snapshot?.revision).toBe(1);

    // Kick off next 15s poll (remains in-flight) then unmount Layout on logout
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });
    expect(mocks.getSnapshot).toHaveBeenCalledTimes(2);
    unmount();

    // Resolve the pre-logout in-flight GET after unmount with a new notice
    await act(async () => {
      resolveLateGet!(
        makeSnap(2, [
          makeItem({ notice_id: 'n-old', status: 'queued_busy', revision: 1 }),
          makeItem({ notice_id: 'n-after-logout', status: 'queued_busy', revision: 2 }),
        ])
      );
      await Promise.resolve();
    });

    expect(notifications).toHaveLength(0);

    // Subsequent unauthenticated or next-user consumer must NOT see the logged-out account's snapshot
    mocks.auth = { user: null, status: 'unauthenticated' as unknown as 'authenticated' };
    const { result: afterLogout } = renderHook(() => useCrossTeamInbox());
    expect(afterLogout.current.snapshot).toBeNull();
    expect(afterLogout.current.state.userKey).toBe('');
  });

  it('never exposes the previous account snapshot on the very first render after switching accounts', async () => {
    mocks.isElectron = false;
    mocks.getSnapshot
      .mockResolvedValueOnce(makeSnap(1, [makeItem({ notice_id: 'n-u1', status: 'queued_busy', revision: 1 })]))
      .mockImplementationOnce(() => new Promise<CrossTeamInboxSnapshot>(() => {}));

    const seenByUser: Array<{ authUserId: string; userKey: string; revision: number | null }> = [];

    const { rerender } = renderHook(() => {
      useCrossTeamInboxSync();
      const inbox = useCrossTeamInbox();
      seenByUser.push({
        authUserId: mocks.auth.user?.id ?? '',
        userKey: inbox.state.userKey,
        revision: inbox.snapshot?.revision ?? null,
      });
      return inbox;
    });

    await act(async () => {
      await Promise.resolve();
    });
    expect(seenByUser.at(-1)).toEqual({ authUserId: 'user-1', userKey: 'user-1', revision: 1 });

    // Switch to user-2 while user-2's GET is still pending:
    // the VERY FIRST render under user-2 must NOT expose user-1's revision 1 snapshot!
    seenByUser.length = 0;
    mocks.auth = { user: { id: 'user-2', username: 'bob' }, status: 'authenticated' };
    rerender();

    expect(seenByUser.length).toBeGreaterThan(0);
    expect(seenByUser[0]).toEqual({ authUserId: 'user-2', userKey: 'user-2', revision: null });
    for (const entry of seenByUser) {
      expect(entry.revision).toBeNull();
    }
  });

  it('claims notifications across WebUI tabs so the same notice fires only once across two tabs', async () => {
    mocks.isElectron = false;
    localStorage.clear();
    const notifications: Array<{ title: string; options?: NotificationOptions }> = [];

    class FakeBrowserNotification {
      static permission = 'granted';
      close = vi.fn();
      constructor(title: string, options?: NotificationOptions) {
        notifications.push({ title, options });
      }
      addEventListener() {}
    }

    vi.stubGlobal('Notification', FakeBrowserNotification);
    Object.defineProperty(window, 'isSecureContext', { value: true, configurable: true });
    Object.defineProperty(document, 'hidden', { value: true, configurable: true });

    const baselineSnap = makeSnap(0, []);
    const pendingSnap = makeSnap(1, [makeItem({ notice_id: 'n-shared', status: 'queued_busy', revision: 1 })]);
    const failedSnap = makeSnap(2, [
      makeItem({ notice_id: 'n-shared', status: 'failed', error_code: 'LEAD_CHANGED', revision: 2 }),
    ]);

    // Load two genuinely separate module instances (simulating two open WebUI tabs sharing localStorage)
    vi.resetModules();
    const tabAModule = await import('@/renderer/pages/team/hooks/useCrossTeamInboxStore');
    vi.resetModules();
    const tabBModule = await import('@/renderer/pages/team/hooks/useCrossTeamInboxStore');

    mocks.getSnapshot
      .mockResolvedValueOnce(baselineSnap) // Tab A baseline
      .mockResolvedValueOnce(baselineSnap) // Tab B baseline
      .mockResolvedValueOnce(pendingSnap) // Tab A poll 1 -> claims & notifies
      .mockResolvedValueOnce(pendingSnap) // Tab B poll 1 -> already claimed -> suppressed
      .mockResolvedValueOnce(failedSnap) // Tab B poll 2 -> new failed dedupeKey -> claims & notifies
      .mockResolvedValueOnce(failedSnap); // Tab A poll 2 -> already claimed -> suppressed

    const tabA = renderHook(() => {
      tabAModule.useCrossTeamInboxSync();
      return tabAModule.useCrossTeamInbox();
    });
    const tabB = renderHook(() => {
      tabBModule.useCrossTeamInboxSync();
      return tabBModule.useCrossTeamInbox();
    });

    // Both tabs complete baseline (rev 0)
    await act(async () => {
      await Promise.resolve();
    });
    expect(notifications).toHaveLength(0);

    // Both tabs poll rev 1 (pending n-shared): total notifications across BOTH tabs must be 1
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });
    expect(notifications).toHaveLength(1);
    expect(notifications[0].options?.tag).toBe('cross-team:user-1:n-shared:pending');

    // Both tabs poll rev 2 (n-shared transitions to failed): total notifications across BOTH tabs must be 2
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });
    expect(notifications).toHaveLength(2);
    expect(notifications[1].options?.tag).toBe('cross-team:user-1:n-shared:failed');

    tabA.unmount();
    tabB.unmount();
    tabAModule.resetCrossTeamInboxStoreForTest();
    tabBModule.resetCrossTeamInboxStoreForTest();
  });

  it('falls back to in-memory per-tab dedupe and still notifies when accessing window.localStorage throws SecurityError', async () => {
    mocks.isElectron = false;
    const notifications: Array<{ title: string; options?: NotificationOptions }> = [];

    class FakeBrowserNotification {
      static permission = 'granted';
      close = vi.fn();
      constructor(title: string, options?: NotificationOptions) {
        notifications.push({ title, options });
      }
      addEventListener() {}
    }

    vi.stubGlobal('Notification', FakeBrowserNotification);
    Object.defineProperty(window, 'isSecureContext', { value: true, configurable: true });
    Object.defineProperty(document, 'hidden', { value: true, configurable: true });

    const originalStorageDescriptor = Object.getOwnPropertyDescriptor(window, 'localStorage');
    Object.defineProperty(window, 'localStorage', {
      configurable: true,
      get() {
        throw new DOMException('Access is denied for this document.', 'SecurityError');
      },
    });

    try {
      const n1 = makeItem({ notice_id: 'n-sec-1', status: 'queued_busy', revision: 1 });
      const n2 = makeItem({ notice_id: 'n-sec-2', status: 'queued_dormant', revision: 1 });
      const n1Failed = makeItem({
        notice_id: 'n-sec-1',
        status: 'failed',
        error_code: 'TIMEOUT',
        revision: 3,
      });

      mocks.getSnapshot
        .mockResolvedValueOnce(makeSnap(0, []))
        .mockResolvedValueOnce(makeSnap(1, [n1, n2]))
        .mockResolvedValueOnce(
          makeSnap(2, [makeItem({ notice_id: 'n-sec-1', status: 'queued_resetting', revision: 2 }), n2])
        )
        .mockResolvedValueOnce(makeSnap(3, [n1Failed, n2]))
        .mockResolvedValueOnce(makeSnap(3, [n1Failed, n2]));

      const { result, unmount } = renderHook(() => {
        useCrossTeamInboxSync();
        return useCrossTeamInbox();
      });

      // Baseline poll (rev 0)
      await act(async () => {
        await Promise.resolve();
      });
      expect(notifications).toHaveLength(0);

      // Batch with two new pending notices: SecurityError on window.localStorage must NOT abort batch
      await act(async () => {
        await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
      });
      expect(result.current.snapshot?.counts['team-b']).toEqual({ unread: 2, pending: 2, failed: 0 });
      expect(notifications).toHaveLength(2);
      expect(notifications.map((n) => n.options?.tag)).toEqual([
        'cross-team:user-1:n-sec-1:pending',
        'cross-team:user-1:n-sec-2:pending',
      ]);

      // Subsequent poll with same pending notices must be deduplicated in-memory
      await act(async () => {
        await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
      });
      expect(notifications).toHaveLength(2);

      // Transition to failed notifies once and is deduplicated in-memory on repeat poll
      await act(async () => {
        await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
      });
      expect(notifications).toHaveLength(3);
      expect(notifications[2].options?.tag).toBe('cross-team:user-1:n-sec-1:failed');

      await act(async () => {
        await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
      });
      expect(notifications).toHaveLength(3);

      unmount();
    } finally {
      if (originalStorageDescriptor) {
        Object.defineProperty(window, 'localStorage', originalStorageDescriptor);
      }
    }
  });

  it('resets baseline on logout/unmount so re-logging into the same account updates badges without replaying accumulated notices, while subsequent new notices still notify', async () => {
    mocks.isElectron = false;
    const notifications: Array<{ title: string; options?: NotificationOptions }> = [];

    class FakeBrowserNotification {
      static permission = 'granted';
      close = vi.fn();
      constructor(title: string, options?: NotificationOptions) {
        notifications.push({ title, options });
      }
      addEventListener() {}
    }

    vi.stubGlobal('Notification', FakeBrowserNotification);
    Object.defineProperty(window, 'isSecureContext', { value: true, configurable: true });
    Object.defineProperty(document, 'hidden', { value: true, configurable: true });

    const nInitial = makeItem({ notice_id: 'n-initial', status: 'queued_busy', revision: 1 });
    const nLive = makeItem({ notice_id: 'n-live', status: 'queued_busy', revision: 2 });
    const nDuringLogout = makeItem({ notice_id: 'n-during-logout', status: 'queued_dormant', revision: 3 });
    const nInitialFailed = makeItem({
      notice_id: 'n-initial',
      status: 'failed',
      error_code: 'LEAD_CHANGED',
      revision: 3,
    });
    const nAfterRelogin = makeItem({ notice_id: 'n-after-relogin', status: 'queued_busy', revision: 4 });
    const nDuringInPlaceLogout = makeItem({
      notice_id: 'n-during-in-place-logout',
      status: 'queued_busy',
      revision: 5,
    });
    const nAfterInPlaceRelogin = makeItem({
      notice_id: 'n-after-in-place-relogin',
      status: 'queued_busy',
      revision: 6,
    });

    mocks.getSnapshot
      .mockResolvedValueOnce(makeSnap(1, [nInitial]))
      .mockResolvedValueOnce(makeSnap(2, [nInitial, nLive]))
      .mockResolvedValueOnce(makeSnap(3, [nInitialFailed, nLive, nDuringLogout]))
      .mockResolvedValueOnce(makeSnap(4, [nInitialFailed, nLive, nDuringLogout, nAfterRelogin]))
      .mockResolvedValueOnce(makeSnap(5, [nInitialFailed, nLive, nDuringLogout, nAfterRelogin, nDuringInPlaceLogout]))
      .mockResolvedValueOnce(
        makeSnap(6, [nInitialFailed, nLive, nDuringLogout, nAfterRelogin, nDuringInPlaceLogout, nAfterInPlaceRelogin])
      );

    // Session 1: login as user-1
    const session1 = renderHook(() => {
      useCrossTeamInboxSync();
      return useCrossTeamInbox();
    });

    // Baseline poll (rev 1): badge updates, 0 notifications
    await act(async () => {
      await Promise.resolve();
    });
    expect(session1.result.current.snapshot?.counts['team-b']).toEqual({ unread: 1, pending: 1, failed: 0 });
    expect(notifications).toHaveLength(0);

    // Live incremental poll (rev 2): notifies once for n-live
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });
    expect(notifications).toHaveLength(1);
    expect(notifications[0].options?.tag).toBe('cross-team:user-1:n-live:pending');

    // Logout path A: ProtectedLayout unmounts Layout
    session1.unmount();

    // Session 2: same account user-1 logs back in while tab is hidden
    const session2 = renderHook(() => {
      useCrossTeamInboxSync();
      return useCrossTeamInbox();
    });

    // First successful snapshot after re-login MUST serve as new baseline:
    // badges update to include notices accumulated during logout, ZERO replay notifications
    await act(async () => {
      await Promise.resolve();
    });
    expect(session2.result.current.snapshot?.revision).toBe(3);
    expect(session2.result.current.snapshot?.counts['team-b']).toEqual({ unread: 3, pending: 2, failed: 1 });
    expect(notifications).toHaveLength(1);

    // Next incremental notice after re-login notifies normally
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });
    expect(notifications).toHaveLength(2);
    expect(notifications[1].options?.tag).toBe('cross-team:user-1:n-after-relogin:pending');

    // Logout path B: auth transitions to unauthenticated/null without unmount, then re-logs in as user-1
    mocks.auth = { user: null, status: 'unauthenticated' };
    session2.rerender();
    expect(session2.result.current.snapshot).toBeNull();

    mocks.auth = { user: { id: 'user-1', username: 'alice' }, status: 'authenticated' };
    session2.rerender();

    // First snapshot after in-place re-login is also treated as baseline (badge updates, no replay popup)
    await act(async () => {
      await Promise.resolve();
    });
    expect(session2.result.current.snapshot?.revision).toBe(5);
    expect(session2.result.current.snapshot?.counts['team-b']).toEqual({ unread: 5, pending: 4, failed: 1 });
    expect(notifications).toHaveLength(2);

    // Subsequent new notice notifies normally
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });
    expect(notifications).toHaveLength(3);
    expect(notifications[2].options?.tag).toBe('cross-team:user-1:n-after-in-place-relogin:pending');

    session2.unmount();
  });

  it('preserves loaded baseline across WS reconnect, transient fetch failure recovery, and window focus refresh so new notices still notify', async () => {
    mocks.isElectron = false;
    const notifications: Array<{ title: string; options?: NotificationOptions }> = [];

    class FakeBrowserNotification {
      static permission = 'granted';
      close = vi.fn();
      constructor(title: string, options?: NotificationOptions) {
        notifications.push({ title, options });
      }
      addEventListener() {}
    }

    vi.stubGlobal('Notification', FakeBrowserNotification);
    Object.defineProperty(window, 'isSecureContext', { value: true, configurable: true });
    Object.defineProperty(document, 'hidden', { value: true, configurable: true });

    const nBase = makeItem({ notice_id: 'n-base', status: 'queued_busy', revision: 1 });
    const nReconnect = makeItem({ notice_id: 'n-reconnect', status: 'queued_busy', revision: 2 });
    const nRecovered = makeItem({ notice_id: 'n-recovered', status: 'queued_dormant', revision: 3 });
    const nFocus = makeItem({ notice_id: 'n-focus', status: 'failed', error_code: 'TIMEOUT', revision: 4 });

    mocks.getSnapshot
      .mockResolvedValueOnce(makeSnap(1, [nBase]))
      .mockResolvedValueOnce(makeSnap(2, [nBase, nReconnect]))
      .mockRejectedValueOnce(
        new BackendHttpError({
          method: 'GET',
          path: '/api/cross-team-inbox',
          status: 503,
          body: { status: 'failed', persisted: false, error_code: 'STORE_UNAVAILABLE' },
        })
      )
      .mockResolvedValueOnce(makeSnap(3, [nBase, nReconnect, nRecovered]))
      .mockResolvedValueOnce(makeSnap(4, [nBase, nReconnect, nRecovered, nFocus]));

    const { result, unmount } = renderHook(() => {
      useCrossTeamInboxSync();
      return useCrossTeamInbox();
    });

    // Baseline poll (rev 1)
    await act(async () => {
      await Promise.resolve();
    });
    expect(result.current.snapshot?.revision).toBe(1);
    expect(notifications).toHaveLength(0);

    // 1. WS reconnect refresh MUST keep baseline and notify for n-reconnect
    await act(async () => {
      mocks.reconnectedHandlers.forEach((cb) => cb());
      await Promise.resolve();
    });
    expect(result.current.snapshot?.revision).toBe(2);
    expect(notifications).toHaveLength(1);
    expect(notifications[0].options?.tag).toBe('cross-team:user-1:n-reconnect:pending');

    // 2. Transient 503 failure marks stale, subsequent recovery MUST keep baseline and notify for n-recovered
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });
    expect(result.current.stale).toBe(true);
    expect(result.current.snapshot?.revision).toBe(2);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });
    expect(result.current.stale).toBe(false);
    expect(result.current.snapshot?.revision).toBe(3);
    expect(notifications).toHaveLength(2);
    expect(notifications[1].options?.tag).toBe('cross-team:user-1:n-recovered:pending');

    // 3. Window focus refresh MUST keep baseline and detect n-focus without resetting baseline
    await act(async () => {
      window.dispatchEvent(new Event('focus'));
      await Promise.resolve();
    });
    expect(result.current.snapshot?.revision).toBe(4);
    expect(notifications).toHaveLength(3);
    expect(notifications[2].options?.tag).toBe('cross-team:user-1:n-focus:failed');

    unmount();
  });

  it('in Electron desktop mode subscribes to team.crossTeamInboxChanged and invokes desktopRefresh with minRevision only when needed', async () => {
    mocks.isElectron = true;
    const stateRev2: CrossTeamInboxState = {
      userKey: 'local',
      stateSeq: 1,
      snapshot: makeSnap(2, [makeItem({ revision: 2, read_at: null })]),
      stale: false,
      errorCode: null,
      lastSuccessAt: 1000,
      lastErrorAt: null,
      hasLoadedOnce: true,
    };
    const stateRev4: CrossTeamInboxState = {
      userKey: 'local',
      stateSeq: 2,
      snapshot: makeSnap(4, [makeItem({ revision: 4, read_at: 1798089999000 })]),
      stale: false,
      errorCode: null,
      lastSuccessAt: 2000,
      lastErrorAt: null,
      hasLoadedOnce: true,
    };
    const stateRev4Stale: CrossTeamInboxState = {
      ...stateRev4,
      stateSeq: 3,
      stale: true,
      errorCode: 'STORE_UNAVAILABLE',
      lastErrorAt: 2500,
    };
    const stateRev4Recovered: CrossTeamInboxState = {
      ...stateRev4,
      stateSeq: 4,
      stale: false,
      errorCode: null,
      lastSuccessAt: 3000,
    };

    mocks.desktopGetState.mockResolvedValue(stateRev2);
    mocks.desktopRefresh
      .mockResolvedValueOnce(stateRev2) // initial mount refresh
      .mockResolvedValueOnce(stateRev4) // realtime rev 4
      .mockResolvedValueOnce(stateRev4Recovered); // stale recovery rev 4

    const { result, unmount } = renderHook(() => {
      useCrossTeamInboxSync();
      return useCrossTeamInbox();
    });

    await act(async () => {
      await Promise.resolve();
    });
    expect(result.current.snapshot?.revision).toBe(2);
    expect(mocks.desktopRefresh).toHaveBeenCalledTimes(1);
    expect(mocks.changedHandlers).toHaveLength(1);

    // Higher revision event triggers immediate desktopRefresh({ minRevision: 4 }) even when user_id is real backend UUID
    await act(async () => {
      mocks.changedHandlers.forEach((cb) => cb({ user_id: 'backend-local-uuid', revision: 4 }));
      await Promise.resolve();
    });
    expect(mocks.desktopRefresh).toHaveBeenCalledTimes(2);
    expect(mocks.desktopRefresh).toHaveBeenLastCalledWith({ minRevision: 4 });
    expect(result.current.snapshot?.revision).toBe(4);
    expect(result.current.snapshot?.counts['team-b']).toEqual({ unread: 0, pending: 1, failed: 0 });

    // Equal, lower, or invalid revisions while fresh MUST NOT trigger redundant desktopRefresh
    await act(async () => {
      mocks.changedHandlers.forEach((cb) => {
        cb({ user_id: 'backend-local-uuid', revision: 4 });
        cb({ user_id: 'backend-local-uuid', revision: 3 });
        cb({ user_id: 'backend-local-uuid', revision: -1 });
        cb({ user_id: 'backend-local-uuid', revision: 4.5 });
        cb({ user_id: 'backend-local-uuid', revision: Number.NaN });
        cb(null as unknown as CrossTeamInboxChangedEvent);
      });
      await Promise.resolve();
    });
    expect(mocks.desktopRefresh).toHaveBeenCalledTimes(2);

    // When cached desktop state is stale at rev=4, receiving rev=4 still refreshes to recover
    await act(async () => {
      mocks.desktopStateHandlers.forEach((cb) => cb(stateRev4Stale));
      mocks.changedHandlers.forEach((cb) => cb({ user_id: 'backend-local-uuid', revision: 4 }));
      await Promise.resolve();
    });
    expect(mocks.desktopRefresh).toHaveBeenCalledTimes(3);
    expect(mocks.desktopRefresh).toHaveBeenLastCalledWith({ minRevision: 4 });
    expect(result.current.stale).toBe(false);

    unmount();
    expect(mocks.changedHandlers).toHaveLength(0);
  });

  it('in WebUI mode subscribes to team.crossTeamInboxChanged for immediate refresh, skips lower/equal/other-user revisions, and catches up after in-flight GET race', async () => {
    mocks.isElectron = false;

    let resolveInFlightOldGet: ((snap: CrossTeamInboxSnapshot) => void) | null = null;
    mocks.getSnapshot
      .mockResolvedValueOnce(makeSnap(1, [makeItem({ revision: 1, read_at: null })])) // initial baseline
      .mockResolvedValueOnce(makeSnap(2, [makeItem({ revision: 2, read_at: null })])) // realtime rev 2
      .mockImplementationOnce(
        () =>
          new Promise<CrossTeamInboxSnapshot>((resolve) => {
            resolveInFlightOldGet = resolve;
          })
      ) // 15s poll in flight (will return rev 2)
      .mockResolvedValueOnce(makeSnap(3, [makeItem({ revision: 3, read_at: 1798089999000 })])); // trailing catch-up rev 3

    const { result, unmount } = renderHook(() => {
      useCrossTeamInboxSync();
      return useCrossTeamInbox();
    });

    await act(async () => {
      await Promise.resolve();
    });
    expect(mocks.getSnapshot).toHaveBeenCalledTimes(1);
    expect(result.current.snapshot?.revision).toBe(1);
    expect(mocks.changedHandlers).toHaveLength(1);

    // Realtime event with higher revision refreshes immediately (no 15s wait)
    await act(async () => {
      mocks.changedHandlers.forEach((cb) => cb({ user_id: 'user-1', revision: 2 }));
      await Promise.resolve();
    });
    expect(mocks.getSnapshot).toHaveBeenCalledTimes(2);
    expect(result.current.snapshot?.revision).toBe(2);

    // Equal, lower, invalid, or mismatched user_id events do NOT trigger extra GET
    await act(async () => {
      mocks.changedHandlers.forEach((cb) => {
        cb({ user_id: 'user-1', revision: 2 });
        cb({ user_id: 'user-1', revision: 1 });
        cb({ user_id: 'user-2', revision: 99 });
        cb({ user_id: 'user-1', revision: -2 });
        cb({ user_id: 'user-1', revision: 2.2 });
      });
      await Promise.resolve();
    });
    expect(mocks.getSnapshot).toHaveBeenCalledTimes(2);

    // Start 15s poll (in-flight GET #3); while in flight, realtime rev=3 arrives
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    });
    expect(mocks.getSnapshot).toHaveBeenCalledTimes(3);

    await act(async () => {
      mocks.changedHandlers.forEach((cb) => cb({ user_id: 'user-1', revision: 3 }));
      // Old in-flight GET #3 returns stale rev 2 -> poller immediately issues trailing GET #4 returning rev 3
      resolveInFlightOldGet!(makeSnap(2, [makeItem({ revision: 2, read_at: null })]));
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(mocks.getSnapshot).toHaveBeenCalledTimes(4);
    expect(result.current.snapshot?.revision).toBe(3);
    expect(result.current.snapshot?.counts['team-b']).toEqual({ unread: 0, pending: 1, failed: 0 });
    expect(mocks.ensureSession).not.toHaveBeenCalled();

    unmount();
    expect(mocks.changedHandlers).toHaveLength(0);
  });
});
