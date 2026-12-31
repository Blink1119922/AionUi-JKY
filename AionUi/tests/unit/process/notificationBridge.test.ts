/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

let notificationEnabled: boolean | undefined = true;
const clickedEmit = vi.fn();
const platformSend = vi.fn();

// Defined via vi.hoisted so the hoisted vi.mock factory can reference the class
// at evaluation time without a temporal-dead-zone error.
const { FakeElectronNotification } = vi.hoisted(() => {
  class FakeElectronNotification {
    static instances: FakeElectronNotification[] = [];
    static isSupported = vi.fn(() => true);
    handlers: Record<string, () => void> = {};
    show = vi.fn();
    constructor(public options: { title: string; body: string; icon?: string }) {
      FakeElectronNotification.instances.push(this);
    }
    on(event: string, cb: () => void): this {
      this.handlers[event] = cb;
      return this;
    }
  }
  return { FakeElectronNotification };
});

vi.mock('@/common', () => ({
  ipcBridge: {
    notification: {
      show: { provider: vi.fn() },
      clicked: { emit: (...args: unknown[]) => clickedEmit(...args) },
    },
  },
}));

vi.mock('@/common/platform', () => ({
  getPlatformServices: () => ({
    paths: { isPackaged: () => false },
    notification: { send: (...args: unknown[]) => platformSend(...args) },
  }),
}));

vi.mock('@process/utils/initStorage', () => ({
  ProcessConfig: { get: vi.fn(async () => notificationEnabled) },
}));

vi.mock('@/common/electronSafe', () => ({
  electronNotification: FakeElectronNotification,
}));

vi.mock('fs', () => ({ default: { existsSync: () => false }, existsSync: () => false }));

import {
  showNotification,
  setNotificationMainWindow,
  resetNotificationDedupeForTest,
} from '@/process/bridge/notificationBridge';

const makeWindow = (focused: boolean) => ({
  isDestroyed: () => false,
  isFocused: () => focused,
  isMinimized: () => false,
  restore: vi.fn(),
  show: vi.fn(),
  focus: vi.fn(),
});

let logSpy: ReturnType<typeof vi.spyOn>;

beforeEach(() => {
  notificationEnabled = true;
  clickedEmit.mockClear();
  platformSend.mockClear();
  FakeElectronNotification.instances.length = 0;
  resetNotificationDedupeForTest();
  logSpy = vi.spyOn(console, 'log').mockImplementation(() => {});
});

afterEach(() => {
  logSpy.mockRestore();
});

describe('showNotification', () => {
  it('honors explicit foreground completion opt-in, settings and dedupe', async () => {
    setNotificationMainWindow(makeWindow(true) as never);
    const options = {
      title: 'AionUi',
      body: 'done',
      team_id: 'a',
      dedupe_key: 'team-completion:a:r',
      allow_when_focused: true,
    };
    notificationEnabled = false;
    await showNotification(options);
    expect(FakeElectronNotification.instances).toHaveLength(0);
    notificationEnabled = true;
    await showNotification(options);
    await showNotification(options);
    expect(FakeElectronNotification.instances).toHaveLength(1);
  });
  it('suppresses focused cross-team calls and only shows once after blur', async () => {
    const options = { title: 'AionUi', body: 'new', team_id: 'a', dedupe_key: 'cross-team:a:r' };
    setNotificationMainWindow(makeWindow(true) as never);
    await showNotification(options);
    expect(FakeElectronNotification.instances).toHaveLength(0);
    setNotificationMainWindow(makeWindow(false) as never);
    await showNotification(options);
    await showNotification(options);
    expect(FakeElectronNotification.instances).toHaveLength(1);
  });
  it('shows a native notification when the main window is not focused', async () => {
    setNotificationMainWindow(makeWindow(false) as never);
    await showNotification({ title: 'AionUi', body: 'done', conversation_id: 'c1' });
    expect(FakeElectronNotification.instances).toHaveLength(1);
    expect(FakeElectronNotification.instances[0].show).toHaveBeenCalledTimes(1);
  });

  it('does not notify when the main window is focused', async () => {
    setNotificationMainWindow(makeWindow(true) as never);
    await showNotification({ title: 'AionUi', body: 'done', conversation_id: 'c1' });
    expect(FakeElectronNotification.instances).toHaveLength(0);
  });

  it('does not notify when the setting is disabled', async () => {
    notificationEnabled = false;
    setNotificationMainWindow(makeWindow(false) as never);
    await showNotification({ title: 'AionUi', body: 'done', conversation_id: 'c1' });
    expect(FakeElectronNotification.instances).toHaveLength(0);
  });

  it('focuses the window and emits notification.clicked on click', async () => {
    const win = makeWindow(false);
    setNotificationMainWindow(win as never);
    await showNotification({ title: 'AionUi', body: 'done', conversation_id: 'c1' });

    FakeElectronNotification.instances[0].handlers.click?.();

    expect(win.show).toHaveBeenCalledTimes(1);
    expect(win.focus).toHaveBeenCalledTimes(1);
    expect(clickedEmit).toHaveBeenCalledWith({ conversation_id: 'c1' });
  });

  it('logs when skipping because notifications are disabled in settings', async () => {
    notificationEnabled = false;
    setNotificationMainWindow(makeWindow(false) as never);
    await showNotification({ title: 'AionUi', body: 'done', conversation_id: 'c1' });
    expect(logSpy).toHaveBeenCalledWith('[Notification] Skipped: notifications are disabled in settings');
  });

  it('logs when skipping because the main window is focused', async () => {
    setNotificationMainWindow(makeWindow(true) as never);
    await showNotification({ title: 'AionUi', body: 'done', conversation_id: 'c1' });
    expect(logSpy).toHaveBeenCalledWith('[Notification] Skipped: main window is focused');
  });

  it('logs after calling show() including the isSupported result', async () => {
    setNotificationMainWindow(makeWindow(false) as never);
    await showNotification({ title: 'AionUi', body: 'done', conversation_id: 'c1' });
    expect(FakeElectronNotification.instances[0].show).toHaveBeenCalledTimes(1);
    expect(logSpy).toHaveBeenCalledWith('[Notification] show() called (isSupported=true)');
  });

  it('emits team_id on click so team notifications navigate to the team page', async () => {
    const win = makeWindow(false);
    setNotificationMainWindow(win as never);
    await showNotification({ title: 'AionUi', body: 'Team Alpha finished', team_id: 'team-1' });

    FakeElectronNotification.instances[0].handlers.click?.();

    expect(win.show).toHaveBeenCalledTimes(1);
    expect(win.focus).toHaveBeenCalledTimes(1);
    expect(clickedEmit).toHaveBeenCalledWith({ team_id: 'team-1' });
  });

  it('deduplicates notifications sharing the same dedupe_key without suppressing different notification kinds', async () => {
    setNotificationMainWindow(makeWindow(false) as never);
    await showNotification({
      title: 'AionUi',
      body: 'Team Alpha finished',
      team_id: 'team-1',
      dedupe_key: 'team-completion:team-1:run-1',
    });
    await showNotification({
      title: 'AionUi',
      body: 'Team Alpha finished',
      team_id: 'team-1',
      dedupe_key: 'team-completion:team-1:run-1',
    });
    await showNotification({
      title: 'AionUi',
      body: 'Cross-team alert for Team Alpha',
      team_id: 'team-1',
      dedupe_key: 'cross-team:team-1:run-1',
    });

    expect(FakeElectronNotification.instances).toHaveLength(2);
    expect(FakeElectronNotification.instances[0].options.body).toBe('Team Alpha finished');
    expect(FakeElectronNotification.instances[1].options.body).toBe('Cross-team alert for Team Alpha');
  });

  it('forwards kind: team_backlog on click for leader backlog notifications (explicit kind or team-backlog dedupe_key)', async () => {
    const win = makeWindow(false);
    setNotificationMainWindow(win as never);
    await showNotification({
      title: 'AionUi',
      body: 'Leader busy: 2 waiting',
      team_id: 'team-1',
      dedupe_key: 'team-backlog:team-1:turn-1',
      allow_when_focused: true,
    });

    FakeElectronNotification.instances[0].handlers.click?.();

    expect(clickedEmit).toHaveBeenCalledWith({ team_id: 'team-1', kind: 'team_backlog' });
  });

  it('retains per-team team-backlog turn dedupe after 200+ other-team backlog and non-backlog notifications, and re-notifies on a new turn_id', async () => {
    setNotificationMainWindow(makeWindow(false) as never);

    await showNotification({
      title: 'AionUi',
      body: 'Team A backlog turn-a1',
      team_id: 'team-a',
      dedupe_key: 'team-backlog:team-a:turn-a1',
      allow_when_focused: true,
    });
    expect(FakeElectronNotification.instances).toHaveLength(1);

    // Churn 210 distinct turns on Team B plus 210 unrelated completion notifications
    await Promise.all(
      Array.from({ length: 210 }, (_, idx) =>
        showNotification({
          title: 'AionUi',
          body: `Team B backlog turn-b-${idx + 1}`,
          team_id: 'team-b',
          dedupe_key: `team-backlog:team-b:turn-b-${idx + 1}`,
          allow_when_focused: true,
        })
      )
    );
    await Promise.all(
      Array.from({ length: 210 }, (_, idx) =>
        showNotification({
          title: 'AionUi',
          body: `Team B finished run-${idx + 1}`,
          team_id: 'team-b',
          dedupe_key: `team-completion:team-b:run-${idx + 1}`,
          allow_when_focused: true,
        })
      )
    );
    const countBeforeReplay = FakeElectronNotification.instances.length;
    expect(countBeforeReplay).toBe(1 + 210 + 210);

    // Re-pushing Team A's same turn-a1 must still be deduplicated
    await showNotification({
      title: 'AionUi',
      body: 'Team A backlog turn-a1 again',
      team_id: 'team-a',
      dedupe_key: 'team-backlog:team-a:turn-a1',
      allow_when_focused: true,
    });
    expect(FakeElectronNotification.instances).toHaveLength(countBeforeReplay);

    // Moving Team A to a new turn_id notifies again
    await showNotification({
      title: 'AionUi',
      body: 'Team A backlog turn-a2',
      team_id: 'team-a',
      dedupe_key: 'team-backlog:team-a:turn-a2',
      allow_when_focused: true,
    });
    expect(FakeElectronNotification.instances).toHaveLength(countBeforeReplay + 1);
  });
});
