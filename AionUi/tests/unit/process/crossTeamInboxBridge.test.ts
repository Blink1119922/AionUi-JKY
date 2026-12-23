/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { BackendHttpError } from '@/common/adapter/httpBridge';
import type { CrossTeamInboxSnapshot, CrossTeamNoticeItem } from '@/common/types/team/crossTeamInbox';
import { CROSS_TEAM_POLL_INTERVAL_MS } from '@/common/utils/crossTeamInboxCore';

vi.mock('@process/services/i18n', () => ({
  default: {
    t: (_key: string, opts?: { defaultValue?: string }) => opts?.defaultValue ?? _key,
  },
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    crossTeamInbox: {
      getSnapshot: { invoke: vi.fn() },
      markRead: { invoke: vi.fn() },
      desktopGetState: { provider: vi.fn() },
      desktopRefresh: { provider: vi.fn() },
      desktopMarkRead: { provider: vi.fn() },
      desktopStateChanged: { emit: vi.fn() },
    },
  },
}));

vi.mock('@/process/bridge/notificationBridge', () => ({
  showNotification: vi.fn(async () => undefined),
}));

import { createCrossTeamInboxBridgeController } from '@/process/bridge/crossTeamInboxBridge';

const makeNotice = (over: Partial<CrossTeamNoticeItem> = {}): CrossTeamNoticeItem => ({
  notice_id: 'n-secret-1',
  source_team_id: 'team-a',
  source_slot_id: 's1',
  target_team_id: 'team-b',
  target_slot_id: 's2',
  reason: 'exception',
  summary: 'TOP_SECRET_UNTRUSTED_SUMMARY_DO_NOT_SHOW_IN_OS_BANNER',
  resource: 'secret-build-lock',
  coord_msg_id: '999',
  status: 'queued_dormant',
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

const snap = (revision: number, items: CrossTeamNoticeItem[]): CrossTeamInboxSnapshot => ({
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

describe('crossTeamInboxBridge (main-process single desktop poller)', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('polls on a single 15s timer, sends generic-only OS notification with team_id and dedupe_key, and never repeats', async () => {
    const fetchSnapshot = vi
      .fn<() => Promise<CrossTeamInboxSnapshot>>()
      .mockResolvedValueOnce(snap(0, []))
      .mockResolvedValueOnce(snap(1, [makeNotice()]))
      .mockResolvedValueOnce(snap(1, [makeNotice()]))
      .mockResolvedValueOnce(snap(2, [makeNotice({ status: 'failed', error_code: 'LEAD_CHANGED', revision: 2 })]))
      .mockResolvedValueOnce(snap(2, [makeNotice({ status: 'failed', error_code: 'LEAD_CHANGED', revision: 2 })]));
    const markReadRequest = vi.fn(async () => snap(3, [makeNotice({ read_at: 1797942900000, revision: 3 })]));
    const emitStateChanged = vi.fn();
    const notify = vi.fn(async () => undefined);

    const controller = createCrossTeamInboxBridgeController({
      fetchSnapshot,
      markReadRequest,
      emitStateChanged,
      notify,
    });

    controller.start();
    controller.start(); // idempotent single exit
    await vi.advanceTimersByTimeAsync(0);

    // Baseline boot poll does not fire notifications
    expect(fetchSnapshot).toHaveBeenCalledTimes(1);
    expect(notify).toHaveBeenCalledTimes(0);

    // First 15s poll after baseline adds n-secret-1 => fires one generic pending notification
    await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    expect(fetchSnapshot).toHaveBeenCalledTimes(2);
    expect(notify).toHaveBeenCalledTimes(1);
    const firstNotif = notify.mock.calls[0][0];
    expect(firstNotif.team_id).toBe('team-b');
    expect(firstNotif.dedupe_key).toBe('cross-team:local:n-secret-1:pending');
    // Must only show generic summary — never leak untrusted summary, resource, or coord_msg_id
    expect(firstNotif.body).not.toContain('TOP_SECRET_UNTRUSTED_SUMMARY');
    expect(firstNotif.body).not.toContain('secret-build-lock');
    expect(firstNotif.body).not.toContain('999');

    // Second 15s poll with same pending notice => no repeat notification
    await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    expect(fetchSnapshot).toHaveBeenCalledTimes(3);
    expect(notify).toHaveBeenCalledTimes(1);

    // Third 15s poll: transitions to failed => fires one failed notification
    await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    expect(fetchSnapshot).toHaveBeenCalledTimes(4);
    expect(notify).toHaveBeenCalledTimes(2);
    expect(notify.mock.calls[1][0]).toMatchObject({
      team_id: 'team-b',
      dedupe_key: 'cross-team:local:n-secret-1:failed',
    });

    // Fourth 15s poll: still failed => no repeat notification
    await vi.advanceTimersByTimeAsync(CROSS_TEAM_POLL_INTERVAL_MS);
    expect(notify).toHaveBeenCalledTimes(2);

    controller.stop();
  });

  it('keeps cached snapshot as stale on 503 and keeps badge state intact even if desktop notification throws', async () => {
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const fetchSnapshot = vi
      .fn<() => Promise<CrossTeamInboxSnapshot>>()
      .mockResolvedValueOnce(snap(0, []))
      .mockResolvedValueOnce(snap(1, [makeNotice()]))
      .mockRejectedValueOnce(
        new BackendHttpError({
          method: 'GET',
          path: '/api/cross-team-inbox',
          status: 503,
          body: { status: 'failed', persisted: false, error_code: 'STORE_CORRUPT' },
        })
      );
    const emitStateChanged = vi.fn();
    const notify = vi.fn(async () => {
      throw new Error('notification subsystem unavailable');
    });

    const controller = createCrossTeamInboxBridgeController({
      fetchSnapshot,
      markReadRequest: vi.fn(),
      emitStateChanged,
      notify,
    });

    await controller.refresh();
    await controller.refresh();
    await Promise.resolve();

    expect(notify).toHaveBeenCalledTimes(1);
    expect(controller.getState().snapshot?.counts['team-b']).toEqual({ unread: 1, pending: 1, failed: 0 });
    expect(controller.getState().stale).toBe(false);
    expect(emitStateChanged).toHaveBeenCalledTimes(2);

    // 503 failure keeps old snapshot intact and marks stale
    await controller.refresh();
    expect(controller.getState().stale).toBe(true);
    expect(controller.getState().errorCode).toBe('STORE_CORRUPT');
    expect(controller.getState().snapshot?.items).toHaveLength(1);
    expect(controller.getState().snapshot?.counts['team-b']).toEqual({ unread: 1, pending: 1, failed: 0 });

    controller.stop();
    errSpy.mockRestore();
  });

  it('does not replay historical notices on initial desktop boot or restart, only notifying on subsequent new or newly-failed notices', async () => {
    const histNotice = makeNotice({ notice_id: 'n-hist-1', status: 'queued_dormant', revision: 4 });
    const newNotice = makeNotice({ notice_id: 'n-live-2', status: 'queued_busy', revision: 5 });

    const fetchBoot1 = vi
      .fn<() => Promise<CrossTeamInboxSnapshot>>()
      .mockResolvedValueOnce(snap(4, [histNotice]))
      .mockResolvedValueOnce(snap(5, [histNotice, newNotice]));
    const notifyBoot1 = vi.fn(async () => undefined);

    const controller1 = createCrossTeamInboxBridgeController({
      fetchSnapshot: fetchBoot1,
      markReadRequest: vi.fn(),
      emitStateChanged: vi.fn(),
      notify: notifyBoot1,
    });

    // Initial boot snapshot is baseline: badge counts update, zero notifications sent
    await controller1.refresh();
    expect(controller1.getState().snapshot?.counts['team-b']).toEqual({ unread: 1, pending: 1, failed: 0 });
    expect(notifyBoot1).not.toHaveBeenCalled();

    // Subsequent poll introduces n-live-2: notifies once for n-live-2 only
    await controller1.refresh();
    expect(notifyBoot1).toHaveBeenCalledTimes(1);
    expect(notifyBoot1.mock.calls[0][0].dedupe_key).toBe('cross-team:local:n-live-2:pending');
    controller1.stop();

    // Simulated desktop restart with the same rev-5 snapshot: zero replayed notifications
    const notifyBoot2 = vi.fn(async () => undefined);
    const controller2 = createCrossTeamInboxBridgeController({
      fetchSnapshot: vi.fn(async () => snap(5, [histNotice, newNotice])),
      markReadRequest: vi.fn(),
      emitStateChanged: vi.fn(),
      notify: notifyBoot2,
    });

    await controller2.refresh();
    expect(controller2.getState().snapshot?.counts['team-b']).toEqual({ unread: 2, pending: 2, failed: 0 });
    expect(notifyBoot2).not.toHaveBeenCalled();
    controller2.stop();
  });
});
