/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { BackendHttpError } from '@/common/adapter/httpBridge';
import type { CrossTeamInboxSnapshot, CrossTeamNoticeItem } from '@/common/types/team/crossTeamInbox';
import {
  applyCrossTeamFetchFailure,
  applyCrossTeamSnapshot,
  buildCrossTeamNotificationDedupeKey,
  createCrossTeamInboxPoller,
  createInitialCrossTeamState,
  CROSS_TEAM_POLL_INTERVAL_MS,
  extractCrossTeamErrorCode,
  getCrossTeamCountsForTeam,
  getCrossTeamTotalCounts,
  normalizeCrossTeamSnapshot,
} from '@/common/utils/crossTeamInboxCore';

const makeItem = (over: Partial<CrossTeamNoticeItem> = {}): CrossTeamNoticeItem => ({
  notice_id: 'n1',
  source_team_id: 'team-a',
  source_slot_id: 's1',
  target_team_id: 'team-b',
  target_slot_id: 's2',
  reason: 'exception',
  summary: '申请特批借用构建锁 10 分钟',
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

const makeSnapshot = (
  revision: number,
  items: CrossTeamNoticeItem[],
  counts?: CrossTeamInboxSnapshot['counts']
): CrossTeamInboxSnapshot => {
  const derivedCounts: CrossTeamInboxSnapshot['counts'] = {};
  for (const item of items) {
    const entry = derivedCounts[item.target_team_id] ?? { unread: 0, pending: 0, failed: 0 };
    if (item.read_at === null) entry.unread += 1;
    if (item.status === 'queued_busy' || item.status === 'queued_dormant' || item.status === 'queued_resetting') {
      entry.pending += 1;
    }
    if (item.status === 'failed') entry.failed += 1;
    derivedCounts[item.target_team_id] = entry;
  }
  return {
    revision,
    counts: counts ?? derivedCounts,
    items,
  };
};

describe('crossTeamInboxCore', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('normalizes the exact 033 API sample snapshot without projection fields', () => {
    const raw = {
      revision: 1,
      counts: { 'team-b': { unread: 1, pending: 1, failed: 0 } },
      items: [makeItem()],
    };
    const normalized = normalizeCrossTeamSnapshot(raw);
    expect(normalized).toEqual(raw);
    expect('projection' in normalized.items[0]).toBe(false);
    expect(getCrossTeamCountsForTeam(normalized, 'team-b')).toEqual({ unread: 1, pending: 1, failed: 0 });
    expect(getCrossTeamCountsForTeam(normalized, 'team-missing')).toEqual({ unread: 0, pending: 0, failed: 0 });
    expect(getCrossTeamTotalCounts(normalized, ['team-b', 'team-c'])).toEqual({ unread: 1, pending: 1, failed: 0 });
  });

  it('enforces monotonic revision guard and ignores out-of-order older revisions', () => {
    const s0 = createInitialCrossTeamState('user-1');
    const r2 = applyCrossTeamSnapshot(s0, makeSnapshot(2, [makeItem({ revision: 2, read_at: 1797942900000 })]), 2000);
    expect(r2.state.snapshot?.revision).toBe(2);
    expect(r2.ignoredStaleRevision).toBe(false);

    // Older revision arrives late from an earlier GET
    const r1 = applyCrossTeamSnapshot(r2.state, makeSnapshot(1, [makeItem({ revision: 1, read_at: null })]), 2500);
    expect(r1.ignoredStaleRevision).toBe(true);
    expect(r1.notifications).toEqual([]);
    expect(r1.state.snapshot?.revision).toBe(2);
    expect(r1.state.snapshot?.items[0].read_at).toBe(1797942900000);
  });

  it('notifies once for newly added pending notices and once when transitioning to failed', () => {
    const s0 = createInitialCrossTeamState('user-1');
    const b0 = applyCrossTeamSnapshot(s0, makeSnapshot(0, []), 500);
    expect(b0.notifications).toEqual([]);

    // Poll 1: n1 queued_busy (unread) + n2 woken (unread) + n3 queued_dormant (already read)
    const p1 = applyCrossTeamSnapshot(
      b0.state,
      makeSnapshot(1, [
        makeItem({ notice_id: 'n1', status: 'queued_busy', read_at: null }),
        makeItem({ notice_id: 'n2', status: 'woken', started_at: 1797942810000, read_at: null }),
        makeItem({ notice_id: 'n3', status: 'queued_dormant', read_at: 1797942820000 }),
      ]),
      1000
    );
    expect(p1.notifications).toHaveLength(1);
    expect(p1.notifications[0]).toMatchObject({
      noticeId: 'n1',
      targetTeamId: 'team-b',
      trigger: 'pending',
      dedupeKey: buildCrossTeamNotificationDedupeKey('user-1', 'n1', 'pending'),
    });

    // Poll 2: n1 changes queued_busy -> queued_resetting (still pending) => NO duplicate notification
    const p2 = applyCrossTeamSnapshot(
      p1.state,
      makeSnapshot(2, [makeItem({ notice_id: 'n1', status: 'queued_resetting', revision: 2 })]),
      2000
    );
    expect(p2.notifications).toEqual([]);

    // Poll 3: n1 transitions queued_resetting -> failed => notifies once with failed trigger
    const p3 = applyCrossTeamSnapshot(
      p2.state,
      makeSnapshot(3, [makeItem({ notice_id: 'n1', status: 'failed', error_code: 'LEAD_CHANGED', revision: 3 })]),
      3000
    );
    expect(p3.notifications).toHaveLength(1);
    expect(p3.notifications[0]).toMatchObject({
      noticeId: 'n1',
      targetTeamId: 'team-b',
      trigger: 'failed',
      errorCode: 'LEAD_CHANGED',
      dedupeKey: buildCrossTeamNotificationDedupeKey('user-1', 'n1', 'failed'),
    });

    // Poll 4: n1 stays failed => NO duplicate failed notification
    const p4 = applyCrossTeamSnapshot(
      p3.state,
      makeSnapshot(4, [makeItem({ notice_id: 'n1', status: 'failed', error_code: 'LEAD_CHANGED', revision: 4 })]),
      4000
    );
    expect(p4.notifications).toEqual([]);
  });

  it('preserves previous snapshot and marks stale on 503 STORE_UNAVAILABLE / STORE_CORRUPT, then recovers cleanly', () => {
    const s0 = createInitialCrossTeamState('user-1');
    const b0 = applyCrossTeamSnapshot(s0, makeSnapshot(0, []), 500);
    const p1 = applyCrossTeamSnapshot(
      b0.state,
      makeSnapshot(5, [makeItem({ notice_id: 'n1', status: 'queued_dormant' })]),
      1000
    );
    expect(p1.notifications).toHaveLength(1);

    const err503 = new BackendHttpError({
      method: 'GET',
      path: '/api/cross-team-inbox',
      status: 503,
      body: { status: 'failed', persisted: false, error_code: 'STORE_UNAVAILABLE' },
    });
    expect(extractCrossTeamErrorCode(err503)).toBe('STORE_UNAVAILABLE');

    const failed = applyCrossTeamFetchFailure(p1.state, err503, 2000);
    expect(failed.stale).toBe(true);
    expect(failed.errorCode).toBe('STORE_UNAVAILABLE');
    expect(failed.snapshot).toEqual(p1.state.snapshot);

    // Recover with same revision + new notice n2 at rev 6: n1 is NOT re-notified, n2 IS notified
    const recovered = applyCrossTeamSnapshot(
      failed,
      makeSnapshot(6, [
        makeItem({ notice_id: 'n1', status: 'queued_dormant', revision: 5 }),
        makeItem({ notice_id: 'n2', status: 'queued_busy', revision: 6 }),
      ]),
      3000
    );
    expect(recovered.state.stale).toBe(false);
    expect(recovered.state.errorCode).toBeNull();
    expect(recovered.notifications).toHaveLength(1);
    expect(recovered.notifications[0].noticeId).toBe('n2');
  });

  it('runs a single polling exit, coalesces concurrent refreshes, isolates notification errors, and clears cache on user switch', async () => {
    let resolveFirstFetch: ((snap: CrossTeamInboxSnapshot) => void) | null = null;
    const fetchSnapshot = vi.fn(
      () =>
        new Promise<CrossTeamInboxSnapshot>((resolve) => {
          resolveFirstFetch = resolve;
        })
    );
    const markReadRequest = vi.fn(async () =>
      makeSnapshot(3, [makeItem({ notice_id: 'n1', status: 'queued_busy', read_at: 1797942999000, revision: 3 })])
    );
    const onStateChange = vi.fn();
    const onNotifications = vi.fn(async () => {
      throw new Error('OS notification service crashed');
    });
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});

    const poller = createCrossTeamInboxPoller({
      initialUserKey: 'user-1',
      fetchSnapshot,
      markReadRequest,
      onStateChange,
      onNotifications,
    });

    // Calling start() twice must NOT register a second polling timer or second initial GET
    poller.start();
    poller.start();
    expect(poller.isRunning()).toBe(true);
    expect(fetchSnapshot).toHaveBeenCalledTimes(1);

    // Concurrent manual refresh coalesces onto the same in-flight GET
    const rA = poller.refresh();
    const rB = poller.refresh();
    expect(fetchSnapshot).toHaveBeenCalledTimes(1);

    resolveFirstFetch!(makeSnapshot(0, []));
    await Promise.all([rA, rB]);
    await Promise.resolve();

    // Baseline poll updates revision without emitting notifications
    expect(poller.getState().snapshot?.revision).toBe(0);
    expect(onNotifications).not.toHaveBeenCalled();

    // Next 15s tick introduces n1 -> even though onNotifications throws, state & badge counts publish cleanly
    fetchSnapshot.mockResolvedValueOnce(
      makeSnapshot(1, [makeItem({ notice_id: 'n1', status: 'queued_busy', revision: 1 })])
    );
    await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    await Promise.resolve();
    expect(fetchSnapshot).toHaveBeenCalledTimes(2);
    expect(poller.getState().snapshot?.revision).toBe(1);
    expect(poller.getState().snapshot?.counts['team-b']).toEqual({ unread: 1, pending: 1, failed: 0 });
    expect(onNotifications).toHaveBeenCalledTimes(1);

    // Next 15s tick triggers exactly one more GET; same notice still pending -> no repeat notification
    fetchSnapshot.mockResolvedValueOnce(
      makeSnapshot(2, [makeItem({ notice_id: 'n1', status: 'queued_busy', revision: 2 })])
    );
    await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    expect(fetchSnapshot).toHaveBeenCalledTimes(3);
    expect(onNotifications).toHaveBeenCalledTimes(1);

    // Explicit markRead applies higher revision
    await poller.markRead('n1');
    expect(markReadRequest).toHaveBeenCalledWith('n1');
    expect(poller.getState().snapshot?.revision).toBe(3);
    expect(poller.getState().snapshot?.counts['team-b']).toEqual({ unread: 0, pending: 1, failed: 0 });

    // Switching user hides user-1's data without erasing user-1's isolated bucket
    const switched = poller.setUserKey('user-2');
    expect(switched.userKey).toBe('user-2');
    expect(switched.snapshot).toBeNull();
    expect(switched.stale).toBe(false);

    // Switching back to user-1 restores user-1's isolated bucket and preserves dedupe keys
    const restored = poller.setUserKey('user-1');
    expect(restored.userKey).toBe('user-1');
    expect(restored.snapshot?.revision).toBe(3);
    fetchSnapshot.mockResolvedValueOnce(
      makeSnapshot(4, [makeItem({ notice_id: 'n1', status: 'queued_busy', read_at: 1797942999000, revision: 4 })])
    );
    await poller.refresh();
    // Already-notified n1 must NOT re-notify after account round-trip
    expect(onNotifications).toHaveBeenCalledTimes(1);

    poller.stop();
    expect(poller.isRunning()).toBe(false);
    await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS * 3);
    expect(fetchSnapshot).toHaveBeenCalledTimes(4);
    errorSpy.mockRestore();
  });

  it('ignores a stale in-flight refresh failure after a newer markRead mutation already succeeded', async () => {
    let rejectStaleRefresh: ((err: unknown) => void) | null = null;
    const fetchSnapshot = vi
      .fn<() => Promise<CrossTeamInboxSnapshot>>()
      .mockResolvedValueOnce(makeSnapshot(1, [makeItem({ notice_id: 'n1', status: 'queued_busy', revision: 1 })]))
      .mockImplementationOnce(
        () =>
          new Promise<CrossTeamInboxSnapshot>((_resolve, reject) => {
            rejectStaleRefresh = reject;
          })
      );
    const markReadRequest = vi.fn(async () =>
      makeSnapshot(2, [makeItem({ notice_id: 'n1', status: 'queued_busy', read_at: 1797942999000, revision: 2 })])
    );

    const poller = createCrossTeamInboxPoller({
      initialUserKey: 'user-1',
      fetchSnapshot,
      markReadRequest,
    });

    await poller.refresh();
    expect(poller.getState().snapshot?.revision).toBe(1);

    // Start GET #2, then complete markRead (revision 2) while GET #2 is still in flight
    const staleRefreshPromise = poller.refresh();
    await poller.markRead('n1');
    expect(poller.getState().snapshot?.revision).toBe(2);
    expect(poller.getState().stale).toBe(false);

    // Now the older GET #2 rejects — must NOT flip the fresher rev-2 state to stale
    rejectStaleRefresh!(new Error('late timeout'));
    await staleRefreshPromise;

    expect(poller.getState().snapshot?.revision).toBe(2);
    expect(poller.getState().stale).toBe(false);
    expect(poller.getState().errorCode).toBeNull();
  });

  it('sends bare GET /api/cross-team-inbox and PUT /api/cross-team-inbox/{id}/read with empty JSON object body', async () => {
    const fetchMock = vi.fn(async () => ({
      ok: true,
      status: 200,
      headers: { get: () => 'application/json' },
      json: async () => makeSnapshot(1, [makeItem({ read_at: 1797942900000 })]),
    }));
    vi.stubGlobal('fetch', fetchMock);
    const { crossTeamInbox } = await import('@/common/adapter/ipcBridge');

    await crossTeamInbox.getSnapshot.invoke();
    expect(fetchMock).toHaveBeenCalledWith(
      expect.stringMatching(/\/api\/cross-team-inbox$/),
      expect.objectContaining({ method: 'GET' })
    );

    const updated = await crossTeamInbox.markRead.invoke({ notice_id: 'n/1' });
    expect(fetchMock).toHaveBeenCalledWith(
      expect.stringMatching(/\/api\/cross-team-inbox\/n%2F1\/read$/),
      expect.objectContaining({
        method: 'PUT',
        body: '{}',
        headers: expect.objectContaining({ 'Content-Type': 'application/json' }),
      })
    );
    expect(updated.revision).toBe(1);
    expect(updated.items[0].read_at).toBe(1797942900000);
  });

  it('invalidates in-flight refresh requests when stop() is called so late responses neither publish state nor emit notifications', async () => {
    let resolveLateFetch: ((snap: CrossTeamInboxSnapshot) => void) | null = null;
    const fetchSnapshot = vi
      .fn<() => Promise<CrossTeamInboxSnapshot>>()
      .mockResolvedValueOnce(makeSnapshot(1, []))
      .mockImplementationOnce(
        () =>
          new Promise<CrossTeamInboxSnapshot>((resolve) => {
            resolveLateFetch = resolve;
          })
      );
    const onStateChange = vi.fn();
    const onNotifications = vi.fn();

    const poller = createCrossTeamInboxPoller({
      initialUserKey: 'user-1',
      fetchSnapshot,
      markReadRequest: vi.fn(),
      onStateChange,
      onNotifications,
    });

    await poller.refresh();
    expect(poller.getState().snapshot?.revision).toBe(1);
    onStateChange.mockClear();
    onNotifications.mockClear();

    const latePromise = poller.refresh();
    poller.stop();

    resolveLateFetch!(makeSnapshot(2, [makeItem({ notice_id: 'n-late', status: 'queued_busy', revision: 2 })]));
    await latePromise;

    expect(poller.getState().snapshot?.revision).toBe(1);
    expect(poller.getState().snapshot?.items).toEqual([]);
    expect(onStateChange).not.toHaveBeenCalled();
    expect(onNotifications).not.toHaveBeenCalled();
  });

  it('treats the first successful snapshot after cold start or restart as baseline without replaying historical notifications', async () => {
    const histPending = makeItem({ notice_id: 'n-hist-pending', status: 'queued_dormant', revision: 5 });
    const histFailed = makeItem({
      notice_id: 'n-hist-failed',
      status: 'failed',
      error_code: 'LEAD_CHANGED',
      revision: 5,
    });
    const fetch1 = vi
      .fn<() => Promise<CrossTeamInboxSnapshot>>()
      .mockResolvedValueOnce(makeSnapshot(5, [histPending, histFailed]))
      .mockResolvedValueOnce(
        makeSnapshot(6, [
          makeItem({ notice_id: 'n-hist-pending', status: 'failed', error_code: 'TIMEOUT', revision: 6 }),
          histFailed,
          makeItem({ notice_id: 'n-new', status: 'queued_busy', revision: 6 }),
        ])
      );
    const onNotifications1 = vi.fn();

    const poller1 = createCrossTeamInboxPoller({
      initialUserKey: 'user-1',
      fetchSnapshot: fetch1,
      markReadRequest: vi.fn(),
      onNotifications: onNotifications1,
    });

    // Cold start baseline: updates badges/snapshot, emits ZERO historical notifications
    await poller1.refresh();
    expect(poller1.getState().snapshot?.counts['team-b']).toEqual({ unread: 2, pending: 1, failed: 1 });
    expect(onNotifications1).not.toHaveBeenCalled();

    // Subsequent poll: newly failed existing notice + newly added pending notice emit once
    await poller1.refresh();
    expect(onNotifications1).toHaveBeenCalledTimes(1);
    expect(onNotifications1.mock.calls[0][0]).toEqual([
      expect.objectContaining({ noticeId: 'n-hist-pending', trigger: 'failed', errorCode: 'TIMEOUT' }),
      expect.objectContaining({ noticeId: 'n-new', trigger: 'pending' }),
    ]);

    // Simulated restart: fresh poller receiving the same rev-6 snapshot emits ZERO notifications
    const onNotifications2 = vi.fn();
    const poller2 = createCrossTeamInboxPoller({
      initialUserKey: 'user-1',
      fetchSnapshot: vi.fn(async () =>
        makeSnapshot(6, [
          makeItem({ notice_id: 'n-hist-pending', status: 'failed', error_code: 'TIMEOUT', revision: 6 }),
          histFailed,
          makeItem({ notice_id: 'n-new', status: 'queued_busy', revision: 6 }),
        ])
      ),
      markReadRequest: vi.fn(),
      onNotifications: onNotifications2,
    });
    await poller2.refresh();
    expect(poller2.getState().snapshot?.counts['team-b']).toEqual({ unread: 3, pending: 1, failed: 2 });
    expect(onNotifications2).not.toHaveBeenCalled();
  });

  it('rejects HTTP 200 snapshots missing counts or containing malformed items, keeping previous snapshot intact and marking state stale', async () => {
    expect(() => normalizeCrossTeamSnapshot({ revision: 2, items: [{}] })).toThrow('INVALID_CROSS_TEAM_SNAPSHOT');
    expect(() => normalizeCrossTeamSnapshot({ revision: 2, counts: null, items: [] })).toThrow(
      'INVALID_CROSS_TEAM_SNAPSHOT'
    );
    expect(() => normalizeCrossTeamSnapshot({ revision: 2, counts: {}, items: [{}] })).toThrow(
      'INVALID_CROSS_TEAM_SNAPSHOT'
    );

    const validRev1 = makeSnapshot(1, [makeItem({ notice_id: 'n1', status: 'queued_dormant', revision: 1 })]);
    const malformedRev2 = { revision: 2, items: [{}] } as unknown as CrossTeamInboxSnapshot;
    const validRev2 = makeSnapshot(2, [
      makeItem({ notice_id: 'n1', status: 'queued_dormant', read_at: 1797942999000, revision: 2 }),
    ]);

    const fetchSnapshot = vi
      .fn<() => Promise<CrossTeamInboxSnapshot>>()
      .mockResolvedValueOnce(validRev1)
      .mockResolvedValueOnce(malformedRev2)
      .mockResolvedValueOnce(validRev2);
    const onNotifications = vi.fn();

    const poller = createCrossTeamInboxPoller({
      initialUserKey: 'user-1',
      fetchSnapshot,
      markReadRequest: vi.fn(),
      onNotifications,
    });

    await poller.refresh();
    expect(poller.getState().snapshot?.revision).toBe(1);
    expect(poller.getState().stale).toBe(false);

    // Malformed HTTP 200 (missing counts + [{}]) must NOT clear old snapshot and must mark stale
    await poller.refresh();
    expect(poller.getState().stale).toBe(true);
    expect(poller.getState().errorCode).toBe('INVALID_CROSS_TEAM_SNAPSHOT');
    expect(poller.getState().snapshot).toEqual(validRev1);
    expect(onNotifications).not.toHaveBeenCalled();

    // Subsequent valid response clears stale cleanly
    await poller.refresh();
    expect(poller.getState().stale).toBe(false);
    expect(poller.getState().errorCode).toBeNull();
    expect(poller.getState().snapshot?.revision).toBe(2);
  });

  it('discards loaded baseline when logging out via setUserKey("") so re-login with the same user treats the first snapshot as baseline', async () => {
    const n1 = makeItem({ notice_id: 'n1', status: 'queued_busy', revision: 1 });
    const nDuringLogout = makeItem({ notice_id: 'n-during-logout', status: 'queued_dormant', revision: 2 });
    const nAfterRelogin = makeItem({ notice_id: 'n-after-relogin', status: 'queued_busy', revision: 3 });

    const fetchSnapshot = vi
      .fn<() => Promise<CrossTeamInboxSnapshot>>()
      .mockResolvedValueOnce(makeSnapshot(1, [n1]))
      .mockResolvedValueOnce(makeSnapshot(2, [n1, nDuringLogout]))
      .mockResolvedValueOnce(makeSnapshot(3, [n1, nDuringLogout, nAfterRelogin]));
    const onNotifications = vi.fn();

    const poller = createCrossTeamInboxPoller({
      initialUserKey: 'user-1',
      fetchSnapshot,
      markReadRequest: vi.fn(),
      onNotifications,
    });

    // Initial baseline
    await poller.refresh();
    expect(poller.getState().hasLoadedOnce).toBe(true);
    expect(onNotifications).not.toHaveBeenCalled();

    // Logout clears loaded baseline for user-1
    const loggedOut = poller.setUserKey('');
    expect(loggedOut.userKey).toBe('');
    expect(loggedOut.snapshot).toBeNull();
    expect(loggedOut.hasLoadedOnce).toBe(false);

    // Re-login as the same user-1: starts without loaded baseline
    const relogged = poller.setUserKey('user-1');
    expect(relogged.userKey).toBe('user-1');
    expect(relogged.snapshot).toBeNull();
    expect(relogged.hasLoadedOnce).toBe(false);

    // First snapshot after re-login updates counts/snapshot without replaying notices accumulated during logout
    await poller.refresh();
    expect(poller.getState().snapshot?.revision).toBe(2);
    expect(poller.getState().snapshot?.counts['team-b']).toEqual({ unread: 2, pending: 2, failed: 0 });
    expect(onNotifications).not.toHaveBeenCalled();

    // Subsequent new notice notifies normally
    await poller.refresh();
    expect(onNotifications).toHaveBeenCalledTimes(1);
    expect(onNotifications.mock.calls[0][0]).toEqual([
      expect.objectContaining({ noticeId: 'n-after-relogin', trigger: 'pending' }),
    ]);
  });
});
