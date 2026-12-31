/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */
import { describe, expect, it, vi, beforeEach } from 'vitest';
import { renderHook } from '@testing-library/react';
import type { NotificationNavigationTarget } from '@/common/adapter/ipcBridge';

const navigate = vi.fn();
const clickedHandlers: Array<(payload: NotificationNavigationTarget) => void> = [];
const markTeamViewed = vi.fn();

const { FakeElectronNotification } = vi.hoisted(() => {
  class MockElectronNotification {
    static instances: MockElectronNotification[] = [];
    static isSupported = vi.fn(() => true);
    handlers: Record<string, () => void> = {};
    show = vi.fn();
    constructor(public options: { title: string; body: string; icon?: string }) {
      MockElectronNotification.instances.push(this);
    }
    on(event: string, cb: () => void): this {
      this.handlers[event] = cb;
      return this;
    }
  }
  return { FakeElectronNotification: MockElectronNotification };
});

vi.mock('react-router-dom', () => ({
  useNavigate: () => navigate,
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    notification: {
      show: { provider: vi.fn() },
      clicked: {
        on: (handler: (payload: NotificationNavigationTarget) => void) => {
          clickedHandlers.push(handler);
          return () => {
            const idx = clickedHandlers.indexOf(handler);
            if (idx >= 0) clickedHandlers.splice(idx, 1);
          };
        },
        emit: (payload: NotificationNavigationTarget) => {
          for (const handler of clickedHandlers) {
            handler(payload);
          }
        },
      },
    },
  },
}));

vi.mock('@/common/platform', () => ({
  getPlatformServices: () => ({
    paths: { isPackaged: () => false },
    notification: { send: vi.fn() },
  }),
}));

vi.mock('@process/utils/initStorage', () => ({
  ProcessConfig: { get: vi.fn(async () => true) },
}));

vi.mock('@/common/electronSafe', () => ({
  electronNotification: FakeElectronNotification,
}));

vi.mock('fs', () => ({ default: { existsSync: () => false }, existsSync: () => false }));

vi.mock('@/renderer/pages/team/hooks/useTeamCompletionStore', () => ({
  markTeamCompletionViewedAction: (...args: unknown[]) => markTeamViewed(...args),
}));

import {
  resetNotificationDedupeForTest,
  setNotificationMainWindow,
  showNotification,
} from '@/process/bridge/notificationBridge';
import { useNotificationClick } from '@/renderer/hooks/system/notification/useNotificationClick';

describe('useNotificationClick', () => {
  beforeEach(() => {
    navigate.mockClear();
    markTeamViewed.mockClear();
    clickedHandlers.length = 0;
    FakeElectronNotification.instances.length = 0;
    resetNotificationDedupeForTest();
    setNotificationMainWindow({
      isDestroyed: () => false,
      isFocused: () => false,
      isMinimized: () => false,
      restore: vi.fn(),
      show: vi.fn(),
      focus: vi.fn(),
    } as never);
  });

  it('navigates to team route and marks completion viewed when team_id is provided', () => {
    renderHook(() => useNotificationClick());
    expect(clickedHandlers).toHaveLength(1);

    clickedHandlers[0]({ team_id: 'team-42' });

    expect(navigate).toHaveBeenCalledWith('/team/team-42');
    expect(markTeamViewed).toHaveBeenCalledWith('team-42');
  });

  it('navigates to conversation route when only conversation_id is provided', () => {
    renderHook(() => useNotificationClick());

    clickedHandlers[0]({ conversation_id: 'conv-7' });

    expect(navigate).toHaveBeenCalledWith('/conversation/conv-7');
    expect(markTeamViewed).not.toHaveBeenCalled();
  });

  it('prioritizes team_id when both team_id and conversation_id are present', () => {
    renderHook(() => useNotificationClick());

    clickedHandlers[0]({ team_id: 'team-9', conversation_id: 'conv-lead' });

    expect(navigate).toHaveBeenCalledWith('/team/team-9');
    expect(markTeamViewed).toHaveBeenCalledWith('team-9');
  });

  it('navigates to team route without clearing 035 completion unread when clicking a team_backlog notification', async () => {
    renderHook(() => useNotificationClick());

    // End-to-end: main-process showNotification -> ipcBridge.notification.clicked -> useNotificationClick
    await showNotification({
      title: 'AionUi',
      body: 'Leader busy: 2 waiting',
      team_id: 'team-backlog-1',
      dedupe_key: 'team-backlog:team-backlog-1:turn-1',
      allow_when_focused: true,
    });
    expect(FakeElectronNotification.instances).toHaveLength(1);

    FakeElectronNotification.instances[0].handlers.click?.();

    expect(navigate).toHaveBeenCalledWith('/team/team-backlog-1');
    expect(markTeamViewed).not.toHaveBeenCalled();

    // Verify 035 team-completion notification still marks completion viewed on click
    navigate.mockClear();
    await showNotification({
      title: 'AionUi',
      body: 'Team finished',
      team_id: 'team-done-1',
      dedupe_key: 'team-completion:team-done-1:run-1',
      allow_when_focused: true,
    });
    expect(FakeElectronNotification.instances).toHaveLength(2);

    FakeElectronNotification.instances[1].handlers.click?.();

    expect(navigate).toHaveBeenCalledWith('/team/team-done-1');
    expect(markTeamViewed).toHaveBeenCalledWith('team-done-1');
  });
});
