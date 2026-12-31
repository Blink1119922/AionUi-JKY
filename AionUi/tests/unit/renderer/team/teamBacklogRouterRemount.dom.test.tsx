/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { useEffect } from 'react';
import { act, cleanup, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ITeamSlotWorkChangedEvent, TTeam } from '@/common/types/team/teamTypes';

const bridgeMocks = vi.hoisted(() => {
  const handlers: Record<string, Array<(payload: unknown) => void>> = {};
  const makeOn = (name: string) =>
    vi.fn((cb: (payload: unknown) => void) => {
      handlers[name] = handlers[name] ?? [];
      handlers[name].push(cb);
      return () => {
        handlers[name] = (handlers[name] ?? []).filter((h) => h !== cb);
      };
    });

  return {
    handlers,
    emit: (name: string, payload: unknown) => {
      for (const h of handlers[name] ?? []) h(payload);
    },
    notificationShow: vi.fn(),
    teamGet: vi.fn(),
    teamGetRunState: vi.fn(),
    on: {
      runAccepted: makeOn('runAccepted'),
      runStarted: makeOn('runStarted'),
      runUpdated: makeOn('runUpdated'),
      runCompleted: makeOn('runCompleted'),
      runCancelled: makeOn('runCancelled'),
      runFailed: makeOn('runFailed'),
      slotWorkChanged: makeOn('slotWorkChanged'),
      childTurnCompleted: makeOn('childTurnCompleted'),
      childTurnCancelled: makeOn('childTurnCancelled'),
      created: makeOn('created'),
      renamed: makeOn('renamed'),
      removed: makeOn('removed'),
      agentSpawned: makeOn('agentSpawned'),
      reconnected: makeOn('reconnected'),
    },
  };
});

vi.mock('@/common', () => ({
  ipcBridge: {
    notification: {
      show: { invoke: (...args: unknown[]) => bridgeMocks.notificationShow(...args) },
    },
    team: {
      get: { invoke: (...args: unknown[]) => bridgeMocks.teamGet(...args) },
      getRunState: { invoke: (...args: unknown[]) => bridgeMocks.teamGetRunState(...args) },
      runAccepted: { on: bridgeMocks.on.runAccepted },
      runStarted: { on: bridgeMocks.on.runStarted },
      runUpdated: { on: bridgeMocks.on.runUpdated },
      runCompleted: { on: bridgeMocks.on.runCompleted },
      runCancelled: { on: bridgeMocks.on.runCancelled },
      runFailed: { on: bridgeMocks.on.runFailed },
      slotWorkChanged: { on: bridgeMocks.on.slotWorkChanged },
      childTurnCompleted: { on: bridgeMocks.on.childTurnCompleted },
      childTurnCancelled: { on: bridgeMocks.on.childTurnCancelled },
      created: { on: bridgeMocks.on.created },
      renamed: { on: bridgeMocks.on.renamed },
      removed: { on: bridgeMocks.on.removed },
      agentSpawned: { on: bridgeMocks.on.agentSpawned },
    },
    realtime: {
      reconnected: { on: bridgeMocks.on.reconnected },
    },
  },
}));

vi.mock('@/renderer/utils/platform', () => ({
  isElectronDesktop: () => false,
}));

vi.mock('@/common/config/configService', () => ({
  configService: {
    get: () => true,
  },
}));

vi.mock('@/common/adapter/sessionRefresh', () => ({
  refreshSession: vi.fn().mockResolvedValue(false),
}));

vi.mock('@/renderer/hooks/system/useCrossSessionRateLimitNotice', () => ({
  useCrossSessionRateLimitNotice: () => {},
}));

vi.mock('@renderer/components/layout/AppLoader', () => ({
  default: () => <div data-testid='app-loader' />,
}));

vi.mock('@renderer/components/layout/DocumentTitle', () => ({
  default: () => null,
}));

vi.mock('@renderer/pages/guid', () => ({
  default: () => <div data-testid='guid-page'>Guid</div>,
}));

vi.mock('@renderer/pages/login', () => ({
  default: () => <div data-testid='login-page'>Login</div>,
}));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (k: string, params?: { name?: string; count?: number; minutes?: number }) => {
      const parts = [k];
      if (params?.name) parts.push(params.name);
      if (params?.count !== undefined) parts.push(`count=${params.count}`);
      if (params?.minutes !== undefined) parts.push(`minutes=${params.minutes}`);
      return parts.join('::');
    },
  }),
}));

import { Outlet } from 'react-router-dom';
import PanelRoute from '@renderer/components/layout/Router';
import { AuthProvider, useAuth } from '@renderer/hooks/context/AuthContext';
import {
  resetTeamCompletionStoreForTest,
  syncTeamCompletionRegistry,
  useTeamCompletionSync,
} from '@renderer/pages/team/hooks/useTeamCompletionStore';

const makeTeam = (id: string, name: string): TTeam => ({
  id,
  user_id: 'user-1',
  name,
  workspace: '/tmp',
  workspace_mode: 'shared',
  leader_assistant_id: `${id}-lead`,
  assistants: [],
  created_at: 1,
  updated_at: 1,
});

const makeLeadBacklogSlotWork = (
  overrides: Partial<ITeamSlotWorkChangedEvent['slot_work']> = {}
): ITeamSlotWorkChangedEvent['slot_work'] => ({
  slot_id: 'lead-1',
  role: 'lead',
  state: 'running',
  queued_foreground_count: 2,
  queued_background_count: 0,
  active_turn_id: 'turn-1',
  active_turn_started_at_ms: Date.now() - 300_000,
  active_turn_elapsed_ms: null,
  active_turn_slow: null,
  active_turn_slow_threshold_ms: null,
  blocked_reason: null,
  team_run_id: null,
  active_turn_activity: {
    phase: 'tool_running',
    tool_name: 'run_command',
    tool_count: 1,
    since_ms: Date.now() - 240_000,
  },
  active_turn_backlog: {
    oldest_queued_at_ms: Date.now() - 180_000,
    count: 2,
  },
  ...overrides,
});

class FakeBrowserNotification {
  static permission = 'granted';
  static instances: FakeBrowserNotification[] = [];
  handlers: Record<string, () => void> = {};
  close = vi.fn();
  constructor(
    public title: string,
    public options: { body: string; tag?: string }
  ) {
    FakeBrowserNotification.instances.push(this);
  }
  addEventListener(event: string, cb: () => void) {
    this.handlers[event] = cb;
  }
}

describe('PanelRoute WebUI same-account remount & real AuthProvider logout for lead backlog notifications', () => {
  const originalElectronApi = window.electronAPI;
  const originalFetch = globalThis.fetch;

  beforeEach(() => {
    delete (window as { electronAPI?: unknown }).electronAPI;
    localStorage.clear();
    resetTeamCompletionStoreForTest();
    Object.keys(bridgeMocks.handlers).forEach((k) => delete bridgeMocks.handlers[k]);
    bridgeMocks.notificationShow.mockReset();
    bridgeMocks.teamGet.mockReset();
    bridgeMocks.teamGetRunState.mockReset();
    bridgeMocks.teamGetRunState.mockResolvedValue({ active_run: null, slot_work: [] });
    FakeBrowserNotification.instances.length = 0;
    (globalThis as unknown as { Notification: unknown }).Notification = FakeBrowserNotification;
    window.focus = vi.fn();
    Object.defineProperty(window, 'isSecureContext', { value: true, configurable: true });
    Object.defineProperty(document, 'hidden', { value: false, configurable: true });
    vi.spyOn(document, 'hasFocus').mockReturnValue(true);
    window.location.hash = '#/guid';

    globalThis.fetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.endsWith('/api/auth/user')) {
        return new Response(JSON.stringify({ success: true, user: { id: 'user-1', username: 'alice' } }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      }
      if (url.endsWith('/logout')) {
        return new Response(JSON.stringify({ success: true }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      }
      if (url.endsWith('/login')) {
        return new Response(JSON.stringify({ success: true, user: { id: 'user-1', username: 'alice' } }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      }
      return new Response(JSON.stringify({ success: false }), { status: 404 });
    }) as typeof fetch;
  });

  afterEach(() => {
    cleanup();
    window.electronAPI = originalElectronApi;
    globalThis.fetch = originalFetch;
    window.location.hash = '';
    vi.restoreAllMocks();
  });

  it('does not send a duplicate browser notification when an authenticated WebUI user bounces #/guid -> #/login -> #/guid, and clears dedupe on real logout + re-login', async () => {
    let mountCount = 0;
    let unmountCount = 0;
    let authActions!: {
      logout: () => Promise<void>;
      login: (params: { username: string; password: string }) => Promise<{ success: boolean }>;
    };

    const TestLayout: React.FC = () => {
      const { logout, login } = useAuth();
      authActions = { logout, login };
      useTeamCompletionSync();
      useEffect(() => {
        mountCount += 1;
        return () => {
          unmountCount += 1;
        };
      }, []);
      return <Outlet />;
    };

    render(
      <AuthProvider>
        <PanelRoute layout={<TestLayout />} />
      </AuthProvider>
    );

    expect(await screen.findByTestId('guid-page')).toBeVisible();
    expect(mountCount).toBe(1);

    const backlogSlot = makeLeadBacklogSlotWork({ active_turn_id: 'turn-1' });
    act(() => {
      syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha Squad')], 'user-1');
      bridgeMocks.emit('slotWorkChanged', {
        team_id: 'team-1',
        slot_work: backlogSlot,
      });
    });

    expect(FakeBrowserNotification.instances).toHaveLength(1);
    expect(FakeBrowserNotification.instances[0].options.tag).toBe('team-backlog:team-1:turn-1');

    // Manual hash jump to #/login while still authenticated unmounts Layout, then Router redirects back to #/guid
    bridgeMocks.teamGetRunState.mockResolvedValueOnce({
      active_run: null,
      slot_work: [backlogSlot],
    });

    await act(async () => {
      window.location.hash = '#/login';
      window.dispatchEvent(new HashChangeEvent('hashchange'));
    });

    await waitFor(() => {
      expect(mountCount).toBe(2);
      expect(unmountCount).toBe(1);
      expect(bridgeMocks.teamGetRunState).toHaveBeenCalledWith({ team_id: 'team-1' });
    });
    expect(await screen.findByTestId('guid-page')).toBeVisible();

    // Old notification was closed on unmount, and reconcile for the same turn did NOT emit a 2nd notification
    expect(FakeBrowserNotification.instances[0].close).toHaveBeenCalledTimes(1);
    expect(FakeBrowserNotification.instances).toHaveLength(1);

    // Real WebUI logout unmounts ProtectedLayout -> Layout and broadcasts empty auth scope, clearing delivered dedupe
    await act(async () => {
      await authActions.logout();
    });
    expect(await screen.findByTestId('login-page')).toBeVisible();

    // Logging back in as the same user starts a fresh session where backlog can notify again
    await act(async () => {
      await authActions.login({ username: 'alice', password: 'secret' });
    });
    expect(await screen.findByTestId('guid-page')).toBeVisible();

    act(() => {
      syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha Squad')], 'user-1');
      bridgeMocks.emit('slotWorkChanged', {
        team_id: 'team-1',
        slot_work: backlogSlot,
      });
    });
    expect(FakeBrowserNotification.instances).toHaveLength(2);
  });

  it('still completes first backlog delivery after an in-flight team.get is invalidated by #/guid -> #/login -> #/guid bounce', async () => {
    let mountCount = 0;
    let unmountCount = 0;

    const TestLayout: React.FC = () => {
      useTeamCompletionSync();
      useEffect(() => {
        mountCount += 1;
        return () => {
          unmountCount += 1;
        };
      }, []);
      return <Outlet />;
    };

    let resolveStaleTeamGet!: (team: TTeam) => void;
    bridgeMocks.teamGet
      .mockImplementationOnce(
        () =>
          new Promise<TTeam>((resolve) => {
            resolveStaleTeamGet = resolve;
          })
      )
      .mockResolvedValueOnce(makeTeam('team-1', 'Alpha Squad'));

    render(
      <AuthProvider>
        <PanelRoute layout={<TestLayout />} />
      </AuthProvider>
    );

    expect(await screen.findByTestId('guid-page')).toBeVisible();
    expect(mountCount).toBe(1);

    const backlogSlot = makeLeadBacklogSlotWork({ active_turn_id: 'turn-1' });
    act(() => {
      bridgeMocks.emit('slotWorkChanged', {
        team_id: 'team-1',
        slot_work: backlogSlot,
      });
    });
    expect(bridgeMocks.teamGet).toHaveBeenCalledTimes(1);
    expect(FakeBrowserNotification.instances).toHaveLength(0);

    // Bounce #/guid -> #/login -> #/guid while team.get is still in flight
    bridgeMocks.teamGetRunState.mockResolvedValueOnce({
      active_run: null,
      slot_work: [backlogSlot],
    });

    await act(async () => {
      window.location.hash = '#/login';
      window.dispatchEvent(new HashChangeEvent('hashchange'));
    });

    await waitFor(() => {
      expect(mountCount).toBe(2);
      expect(unmountCount).toBe(1);
      expect(FakeBrowserNotification.instances).toHaveLength(1);
    });

    // Late resolution from the invalidated mount must not fire a 2nd notification
    await act(async () => {
      resolveStaleTeamGet(makeTeam('team-1', 'Stale Squad'));
      await Promise.resolve();
    });

    expect(FakeBrowserNotification.instances).toHaveLength(1);
    expect(FakeBrowserNotification.instances[0].options.tag).toBe('team-backlog:team-1:turn-1');
    expect(FakeBrowserNotification.instances[0].options.body).toContain(
      'team.notification.leadBacklogNamed::Alpha Squad'
    );
  });
});
