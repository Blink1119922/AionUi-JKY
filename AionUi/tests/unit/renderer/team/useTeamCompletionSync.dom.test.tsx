/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */
import { act, renderHook } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type {
  ITeamChildTurnEvent,
  ITeamRunEvent,
  ITeamSlotWorkChangedEvent,
  TTeam,
} from '@/common/types/team/teamTypes';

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
    list: vi.fn(),
    stream: makeOn('stream'),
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
      childTurnStarted: makeOn('childTurnStarted'),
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

const routerState = vi.hoisted(() => ({
  userId: 'system_default_user',
  authStatus: 'authenticated' as 'authenticated' | 'unauthenticated' | 'checking',
  pathname: '/guid',
  navigate: vi.fn(),
}));

const platformState = vi.hoisted(() => ({
  isDesktop: true,
  notificationEnabled: true,
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    notification: {
      show: { invoke: (...args: unknown[]) => bridgeMocks.notificationShow(...args) },
    },
    conversation: { responseStream: { on: bridgeMocks.stream } },
    team: {
      list: { invoke: bridgeMocks.list },
      get: { invoke: (...args: unknown[]) => bridgeMocks.teamGet(...args) },
      getRunState: { invoke: (...args: unknown[]) => bridgeMocks.teamGetRunState(...args) },
      runAccepted: { on: bridgeMocks.on.runAccepted },
      runStarted: { on: bridgeMocks.on.runStarted },
      runUpdated: { on: bridgeMocks.on.runUpdated },
      runCompleted: { on: bridgeMocks.on.runCompleted },
      runCancelled: { on: bridgeMocks.on.runCancelled },
      runFailed: { on: bridgeMocks.on.runFailed },
      slotWorkChanged: { on: bridgeMocks.on.slotWorkChanged },
      childTurnStarted: { on: bridgeMocks.on.childTurnStarted },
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

vi.mock('@renderer/hooks/context/AuthContext', () => ({
  useAuth: () => ({
    user: routerState.authStatus === 'authenticated' ? { id: routerState.userId } : null,
    status: routerState.authStatus,
  }),
}));
vi.mock('@/renderer/pages/conversation/GroupedHistory/hooks/useConversationListSync', () => ({
  getSnapshotConversationName: () => undefined,
  isSnapshotTeamConversation: () => false,
}));
import { useDesktopTurnNotification } from '@/renderer/hooks/system/notification/useDesktopTurnNotification';
import { useBrowserNotification } from '@/renderer/hooks/system/notification/useBrowserNotification';
vi.mock('react-router-dom', () => ({
  useLocation: () => ({ pathname: routerState.pathname }),
  useNavigate: () => routerState.navigate,
}));

vi.mock('@/renderer/utils/platform', () => ({
  isElectronDesktop: () => platformState.isDesktop,
}));

vi.mock('@/common/config/configService', () => ({
  configService: {
    get: () => platformState.notificationEnabled,
  },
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

import {
  isKnownTeamAssistantConversation,
  resetTeamCompletionStoreForTest,
  syncTeamCompletionRegistry,
  useTeamCompletionSync,
  useTeamCompletionUnread,
} from '@/renderer/pages/team/hooks/useTeamCompletionStore';
import { observeTeamSlotWorkForBacklog } from '@/renderer/pages/team/utils/teamBacklogNotificationCore';

const makeTeam = (id: string, name: string, convIds: string[] = []): TTeam => ({
  id,
  user_id: 'u1',
  name,
  workspace: '/tmp',
  workspace_mode: 'shared',
  leader_assistant_id: `${id}-lead`,
  assistants: convIds.map((cid, idx) => ({
    slot_id: `${id}-slot-${idx}`,
    conversation_id: cid,
    role: idx === 0 ? 'leader' : 'teammate',
    assistant_backend: 'claude',
    assistant_name: `Agent ${idx}`,
    status: 'idle',
    context_reset: { supported: false, availability: 'unsupported' },
  })),
  created_at: 1,
  updated_at: 1,
});

const runEvent = (overrides: Partial<ITeamRunEvent> = {}): ITeamRunEvent => ({
  team_id: 'team-1',
  team_run_id: 'run-1',
  source: 'user_message',
  has_user_intervention: false,
  target_slot_id: 'slot-1',
  target_role: 'lead',
  status: 'completed',
  queued_intent_count: 0,
  starting_batch_count: 0,
  running_batch_count: 0,
  active_enqueue_lease_count: 0,
  slot_work: [],
  ...overrides,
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

describe('useTeamCompletionSync & store', () => {
  beforeEach(() => {
    routerState.userId = 'system_default_user';
    routerState.authStatus = 'authenticated';
    bridgeMocks.list.mockReset();
    localStorage.clear();
    resetTeamCompletionStoreForTest();
    Object.keys(bridgeMocks.handlers).forEach((k) => delete bridgeMocks.handlers[k]);
    bridgeMocks.notificationShow.mockReset();
    bridgeMocks.teamGet.mockReset();
    bridgeMocks.teamGetRunState.mockReset();
    bridgeMocks.teamGetRunState.mockResolvedValue({ active_run: null, slot_work: [] });
    routerState.pathname = '/guid';
    routerState.navigate.mockClear();
    platformState.isDesktop = true;
    platformState.notificationEnabled = true;
    FakeBrowserNotification.instances.length = 0;
    (globalThis as unknown as { Notification: unknown }).Notification = FakeBrowserNotification;
    window.focus = vi.fn();
    Object.defineProperty(window, 'isSecureContext', { value: true, configurable: true });
    Object.defineProperty(document, 'hidden', { value: false, configurable: true });
    vi.spyOn(document, 'hasFocus').mockReturnValue(true);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  const mount = () =>
    renderHook(() => {
      useTeamCompletionSync();
      return useTeamCompletionUnread();
    });
  it('switches account memory before list load and preserves the original user after pruning', () => {
    routerState.userId = 'a';
    const { result, rerender } = mount();
    act(() => {
      syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha', ['a-member'])]);
      bridgeMocks.emit('runCompleted', runEvent());
    });
    expect(result.current.unreadByTeam['team-1']?.runId).toBe('run-1');
    routerState.userId = 'b';
    rerender();
    expect(result.current.unreadByTeam).toEqual({});
    expect(isKnownTeamAssistantConversation('a-member')).toBe(false);
    act(() => syncTeamCompletionRegistry([]));
    routerState.userId = 'a';
    rerender();
    expect(result.current.unreadByTeam['team-1']?.runId).toBe('run-1');
  });
  it('discards late running snapshots and requests fresh state after a live completion', async () => {
    syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha')]);
    const { result } = mount();
    let resolve!: (x: unknown) => void;
    bridgeMocks.teamGetRunState.mockImplementationOnce(
      () =>
        new Promise((r) => {
          resolve = r;
        })
    );
    act(() => {
      bridgeMocks.emit('runStarted', runEvent({ status: 'running' }));
      bridgeMocks.emit('reconnected', {});
      bridgeMocks.emit('runCompleted', runEvent());
    });
    await act(async () => {
      resolve({ active_run: runEvent({ status: 'running' }) });
    });
    expect(result.current.unreadByTeam['team-1']?.runId).toBe('run-1');
    expect(bridgeMocks.teamGetRunState).toHaveBeenCalledTimes(2);
    expect(bridgeMocks.notificationShow).toHaveBeenCalledTimes(1);
  });
  it('does not invalidate another team snapshot or retry settled teams on ordinary events', async () => {
    syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha'), makeTeam('team-2', 'Beta')]);
    const { result } = mount();
    bridgeMocks.teamGetRunState.mockResolvedValueOnce({
      active_run: runEvent({ status: 'running', team_run_id: 'new' }),
    });
    await act(async () => {
      bridgeMocks.emit('runCompleted', runEvent());
      bridgeMocks.emit('reconnected', {});
      bridgeMocks.emit('runCompleted', runEvent({ team_id: 'team-2' }));
    });
    expect(result.current.unreadByTeam['team-1']).toBeUndefined();
    expect(result.current.unreadByTeam['team-2']?.runId).toBe('run-1');
    expect(bridgeMocks.teamGetRunState).toHaveBeenCalledTimes(1);
  });
  it('rechecks pending failures only until the missing slot settles', async () => {
    vi.useFakeTimers();
    syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha')]);
    const { result } = mount();
    bridgeMocks.teamGetRunState.mockRejectedValueOnce(new Error('offline'));
    bridgeMocks.teamGetRunState.mockResolvedValueOnce({
      active_run: null,
      slot_work: [{ slot_id: 's', state: 'running' }],
    });
    act(() => bridgeMocks.emit('runFailed', runEvent({ status: 'failed', running_batch_count: 1 })));
    await act(() => vi.advanceTimersByTimeAsync(500));
    expect(bridgeMocks.teamGetRunState).toHaveBeenCalledTimes(1);
    expect(result.current.unreadByTeam).toEqual({});
    await act(() => vi.advanceTimersByTimeAsync(500));
    expect(result.current.unreadByTeam).toEqual({});
    await act(() => vi.advanceTimersByTimeAsync(2000));
    expect(result.current.unreadByTeam['team-1']?.outcome).toBe('failed');
    expect(bridgeMocks.teamGetRunState).toHaveBeenCalledTimes(3);
    expect(bridgeMocks.notificationShow).toHaveBeenCalledTimes(1);
  });
  it.each([true, false])('defers cold member finishes but never confirmations (desktop %s)', async (desktop) => {
    platformState.isDesktop = desktop;
    Object.defineProperty(document, 'hidden', { value: true, configurable: true });
    const count = () =>
      desktop ? bridgeMocks.notificationShow.mock.calls.length : FakeBrowserNotification.instances.length;
    const team = makeTeam('team-1', 'Alpha', ['member']);
    bridgeMocks.list.mockResolvedValue([team]);
    bridgeMocks.teamGet.mockResolvedValue(team);
    renderHook(() => {
      useTeamCompletionSync();
      useDesktopTurnNotification();
      useBrowserNotification();
    });
    bridgeMocks.emit('stream', { type: 'finish', conversation_id: 'member', turn_id: 't' });
    expect(count()).toBe(0);
    bridgeMocks.emit('stream', { type: 'ask', conversation_id: 'member' });
    expect(count()).toBe(1);
    await act(async () => {
      bridgeMocks.emit('runCompleted', runEvent());
    });
    expect(count()).toBe(2);
  });
  it.each([true, false])('delivers cold solo finishes even on lookup failure (%s)', async (failed) => {
    if (failed) bridgeMocks.list.mockRejectedValue(new Error('offline'));
    else bridgeMocks.list.mockResolvedValue([]);
    renderHook(() => useDesktopTurnNotification());
    await act(async () => {
      bridgeMocks.emit('stream', { type: 'finish', conversation_id: 'solo', turn_id: 't' });
      expect(bridgeMocks.notificationShow).not.toHaveBeenCalled();
    });
    expect(bridgeMocks.notificationShow).toHaveBeenCalledTimes(1);
  });
  it('notifies only for the other team in a visible focused browser', () => {
    platformState.isDesktop = false;
    routerState.pathname = '/team/team-2';
    syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha'), makeTeam('team-2', 'Beta')]);
    mount();
    act(() => {
      bridgeMocks.emit('runCompleted', runEvent({ team_id: 'team-2' }));
      bridgeMocks.emit('runCompleted', runEvent());
    });
    expect(FakeBrowserNotification.instances.map((n) => n.options.tag)).toEqual(['team-completion:team-1:run-1']);
  });

  it('tracks team member conversation IDs for per-member finish suppression', () => {
    syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha', ['conv-lead', 'conv-w1'])]);
    expect(isKnownTeamAssistantConversation('conv-lead')).toBe(true);
    expect(isKnownTeamAssistantConversation('conv-w1')).toBe(true);
    expect(isKnownTeamAssistantConversation('conv-solo')).toBe(false);
  });

  it('sends one desktop notification with team name, team_id and dedupe_key on whole-team completion', () => {
    syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha Team', ['conv-lead'])]);
    const { result } = renderHook(() => {
      useTeamCompletionSync();
      return useTeamCompletionUnread();
    });

    act(() => {
      bridgeMocks.emit('runStarted', runEvent({ status: 'running', running_batch_count: 1 }));
      bridgeMocks.emit('runCompleted', runEvent({ status: 'completed', running_batch_count: 0 }));
    });

    expect(result.current.unreadByTeam['team-1']?.outcome).toBe('completed');
    expect(bridgeMocks.notificationShow).toHaveBeenCalledTimes(1);
    expect(bridgeMocks.notificationShow).toHaveBeenCalledWith({
      title: 'AionUi',
      body: 'team.notification.runCompletedNamed::Alpha Team',
      team_id: 'team-1',
      allow_when_focused: true,
      dedupe_key: 'team-completion:team-1:run-1',
    });
  });

  it('respects notification setting off while still marking sidebar unread', () => {
    platformState.notificationEnabled = false;
    syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha Team')]);
    const { result } = renderHook(() => {
      useTeamCompletionSync();
      return useTeamCompletionUnread();
    });

    act(() => {
      bridgeMocks.emit('runStarted', runEvent({ status: 'running', running_batch_count: 1 }));
      bridgeMocks.emit('runCompleted', runEvent({ status: 'completed', running_batch_count: 0 }));
    });

    expect(result.current.unreadByTeam['team-1']?.outcome).toBe('completed');
    expect(bridgeMocks.notificationShow).not.toHaveBeenCalled();
  });

  it('shows WebUI browser notification when tab is hidden and navigates to team on click', () => {
    platformState.isDesktop = false;
    Object.defineProperty(document, 'hidden', { value: true, configurable: true });
    syncTeamCompletionRegistry([makeTeam('team-1', 'Web Team')]);

    renderHook(() => useTeamCompletionSync());

    act(() => {
      bridgeMocks.emit('runStarted', runEvent({ status: 'running', running_batch_count: 1 }));
      bridgeMocks.emit('runCompleted', runEvent({ status: 'completed', running_batch_count: 0 }));
    });

    expect(FakeBrowserNotification.instances).toHaveLength(1);
    expect(FakeBrowserNotification.instances[0].options.body).toBe('team.notification.runCompletedNamed::Web Team');
    expect(FakeBrowserNotification.instances[0].options.tag).toBe('team-completion:team-1:run-1');

    FakeBrowserNotification.instances[0].handlers.click?.();
    expect(routerState.navigate).toHaveBeenCalledWith('/team/team-1');
  });

  it('clears active team unread mark when route enters the team or window regains focus', () => {
    syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha')]);
    routerState.pathname = '/team/team-1';
    vi.spyOn(document, 'hasFocus').mockReturnValue(false);

    const { result, rerender } = renderHook(() => {
      useTeamCompletionSync();
      return useTeamCompletionUnread();
    });

    act(() => {
      bridgeMocks.emit('runStarted', runEvent({ status: 'running', running_batch_count: 1 }));
      bridgeMocks.emit('runCompleted', runEvent({ status: 'completed', running_batch_count: 0 }));
    });

    // Window was unfocused -> marked unread even though pathname is /team/team-1
    expect(result.current.unreadByTeam['team-1']?.outcome).toBe('completed');

    // Window regains focus -> clears unread automatically
    vi.spyOn(document, 'hasFocus').mockReturnValue(true);
    act(() => {
      window.dispatchEvent(new Event('focus'));
    });
    expect(result.current.unreadByTeam['team-1']).toBeUndefined();

    // Another completion while on /guid, then navigate to /team/team-1 -> clears unread
    routerState.pathname = '/guid';
    rerender();
    act(() => {
      bridgeMocks.emit('runStarted', runEvent({ team_run_id: 'run-2', status: 'running', running_batch_count: 1 }));
      bridgeMocks.emit('runCompleted', runEvent({ team_run_id: 'run-2', status: 'completed', running_batch_count: 0 }));
    });
    expect(result.current.unreadByTeam['team-1']?.runId).toBe('run-2');

    routerState.pathname = '/team/team-1';
    rerender();
    expect(result.current.unreadByTeam['team-1']).toBeUndefined();
  });

  it('persists unread marks in localStorage across store reinitialization and clears when team starts running again', () => {
    syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha')]);
    const { result, unmount } = renderHook(() => {
      useTeamCompletionSync();
      return useTeamCompletionUnread();
    });

    act(() => {
      bridgeMocks.emit('runStarted', runEvent({ status: 'running', running_batch_count: 1 }));
      bridgeMocks.emit('runCompleted', runEvent({ status: 'completed', running_batch_count: 0 }));
    });
    expect(result.current.unreadByTeam['team-1']?.outcome).toBe('completed');
    unmount();

    // Simulate app restart (reset in-memory store, keep localStorage)
    resetTeamCompletionStoreForTest({ preserveStorage: true });
    const restarted = renderHook(() => {
      useTeamCompletionSync();
      return useTeamCompletionUnread();
    });
    expect(restarted.result.current.unreadByTeam['team-1']?.outcome).toBe('completed');

    // Team starts running again -> unread mark yields immediately
    act(() => {
      bridgeMocks.emit('runAccepted', runEvent({ team_run_id: 'run-new', status: 'accepted', queued_intent_count: 1 }));
    });
    expect(restarted.result.current.unreadByTeam['team-1']).toBeUndefined();
  });

  it('defers early runFailed until remaining active slot settles via slotWorkChanged and handles childTurnCancelled', () => {
    syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha')]);
    const { result } = renderHook(() => {
      useTeamCompletionSync();
      return useTeamCompletionUnread();
    });

    const leadRunning = {
      slot_id: 'lead-1',
      role: 'lead' as const,
      state: 'running' as const,
      queued_foreground_count: 0,
      queued_background_count: 0,
      active_turn_id: 't1',
      active_turn_started_at_ms: 1,
      active_turn_elapsed_ms: null,
      active_turn_slow: null,
      active_turn_slow_threshold_ms: null,
      blocked_reason: null,
      team_run_id: 'run-fail',
    };

    act(() => {
      bridgeMocks.emit(
        'runFailed',
        runEvent({
          team_run_id: 'run-fail',
          status: 'failed',
          running_batch_count: 1,
          slot_work: [leadRunning],
        })
      );
    });
    expect(result.current.unreadByTeam['team-1']).toBeUndefined();
    expect(bridgeMocks.notificationShow).not.toHaveBeenCalled();

    const settledEvent: ITeamSlotWorkChangedEvent = {
      team_id: 'team-1',
      slot_work: { ...leadRunning, state: 'idle', active_turn_id: null },
    };
    act(() => {
      bridgeMocks.emit('slotWorkChanged', settledEvent);
    });
    expect(result.current.unreadByTeam['team-1']?.outcome).toBe('failed');
    expect(bridgeMocks.notificationShow).toHaveBeenCalledTimes(1);

    // Child turn cancel ends a subsequent run -> classified as cancelled
    const cancelChild: ITeamChildTurnEvent = {
      team_id: 'team-1',
      team_run_id: 'run-cancel',
      slot_id: 'lead-1',
      role: 'lead',
      conversation_id: 'conv-lead',
      turn_id: 't2',
      status: 'cancelled',
    };
    act(() => {
      bridgeMocks.emit(
        'runStarted',
        runEvent({ team_run_id: 'run-cancel', status: 'running', running_batch_count: 1 })
      );
      bridgeMocks.emit('childTurnCancelled', cancelChild);
      bridgeMocks.emit(
        'runCompleted',
        runEvent({ team_run_id: 'run-cancel', status: 'completed', running_batch_count: 0 })
      );
    });
    expect(result.current.unreadByTeam['team-1']?.outcome).toBe('cancelled');
  });

  it('uses updated team_name from team.renamed events in completion notifications', () => {
    syncTeamCompletionRegistry([makeTeam('team-1', 'Old Name')]);
    renderHook(() => useTeamCompletionSync());

    act(() => {
      bridgeMocks.emit('renamed', { team_id: 'team-1', team_name: 'Renamed Squad' });
      bridgeMocks.emit(
        'runStarted',
        runEvent({ team_run_id: 'run-renamed', status: 'running', running_batch_count: 1 })
      );
      bridgeMocks.emit(
        'runCompleted',
        runEvent({ team_run_id: 'run-renamed', status: 'completed', running_batch_count: 0 })
      );
    });

    expect(bridgeMocks.notificationShow).toHaveBeenCalledWith({
      title: 'AionUi',
      body: 'team.notification.runCompletedNamed::Renamed Squad',
      team_id: 'team-1',
      allow_when_focused: true,
      dedupe_key: 'team-completion:team-1:run-renamed',
    });
  });

  describe('leader active_turn_backlog desktop notification (06-ui)', () => {
    it('fires at most once per turn_id via slotWorkChanged, re-notifies on a new turn_id, and never writes or clears 035 unread markers', () => {
      vi.useFakeTimers();
      const now = 1_798_687_800_000;
      vi.setSystemTime(now);
      syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha Team'), makeTeam('team-2', 'Beta Team')]);
      const { result } = mount();

      // Pre-populate an existing 035 unread mark on team-2 to verify zero interference
      act(() => {
        bridgeMocks.emit(
          'runCompleted',
          runEvent({ team_id: 'team-2', team_run_id: 'run-beta', status: 'completed', running_batch_count: 0 })
        );
      });
      expect(result.current.unreadByTeam['team-2']?.runId).toBe('run-beta');
      bridgeMocks.notificationShow.mockClear();

      // First backlog push for team-1 turn-1 -> triggers 1 desktop notification
      act(() => {
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: makeLeadBacklogSlotWork({
            active_turn_id: 'turn-1',
            active_turn_backlog: { oldest_queued_at_ms: now - 180_000, count: 2 },
          }),
        });
      });

      expect(bridgeMocks.notificationShow).toHaveBeenCalledTimes(1);
      expect(bridgeMocks.notificationShow).toHaveBeenCalledWith({
        title: 'AionUi',
        body: 'team.notification.leadBacklogNamed::Alpha Team::count=2::minutes=3',
        team_id: 'team-1',
        allow_when_focused: true,
        dedupe_key: 'team-backlog:team-1:turn-1',
        kind: 'team_backlog',
      });
      // Must NOT write a 035 unread mark for team-1 and must NOT clear team-2's 035 unread mark
      expect(result.current.unreadByTeam['team-1']).toBeUndefined();
      expect(result.current.unreadByTeam['team-2']?.runId).toBe('run-beta');

      // Repeated pushes for the same turn_id (even with growing backlog count) -> still only 1 notification
      act(() => {
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: makeLeadBacklogSlotWork({
            active_turn_id: 'turn-1',
            active_turn_backlog: { oldest_queued_at_ms: now - 180_000, count: 4 },
          }),
        });
      });
      expect(bridgeMocks.notificationShow).toHaveBeenCalledTimes(1);

      // Turn completes and a new turn_id hits backlog -> notifies again
      act(() => {
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: makeLeadBacklogSlotWork({
            state: 'idle',
            active_turn_id: null,
            active_turn_activity: null,
            active_turn_backlog: null,
          }),
        });
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: makeLeadBacklogSlotWork({
            active_turn_id: 'turn-2',
            active_turn_backlog: { oldest_queued_at_ms: now - 240_000, count: 1 },
          }),
        });
      });

      expect(bridgeMocks.notificationShow).toHaveBeenCalledTimes(2);
      expect(bridgeMocks.notificationShow).toHaveBeenLastCalledWith({
        title: 'AionUi',
        body: 'team.notification.leadBacklogNamed::Alpha Team::count=1::minutes=4',
        team_id: 'team-1',
        allow_when_focused: true,
        dedupe_key: 'team-backlog:team-1:turn-2',
        kind: 'team_backlog',
      });
      expect(result.current.unreadByTeam['team-1']).toBeUndefined();
      expect(result.current.unreadByTeam['team-2']?.runId).toBe('run-beta');
    });

    it('triggers deduplicated backlog notification from reconcile run-state when a live WS push was missed', async () => {
      vi.useFakeTimers();
      const now = 1_798_687_800_000;
      vi.setSystemTime(now);
      syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha Team')]);
      const { result } = mount();

      // Lead starts a run-less turn without backlog yet
      act(() => {
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: makeLeadBacklogSlotWork({
            active_turn_id: 'turn-missed-ws',
            active_turn_backlog: null,
          }),
        });
      });
      expect(bridgeMocks.notificationShow).not.toHaveBeenCalled();

      // Reconnect triggers getRunState returning active_turn_backlog
      const backlogSlot = makeLeadBacklogSlotWork({
        active_turn_id: 'turn-missed-ws',
        active_turn_backlog: { oldest_queued_at_ms: now - 300_000, count: 3 },
      });
      bridgeMocks.teamGetRunState.mockResolvedValueOnce({
        active_run: null,
        slot_work: [backlogSlot],
      });

      await act(async () => {
        bridgeMocks.emit('reconnected', {});
        await Promise.resolve();
      });

      expect(bridgeMocks.notificationShow).toHaveBeenCalledTimes(1);
      expect(bridgeMocks.notificationShow).toHaveBeenCalledWith({
        title: 'AionUi',
        body: 'team.notification.leadBacklogNamed::Alpha Team::count=3::minutes=5',
        team_id: 'team-1',
        allow_when_focused: true,
        dedupe_key: 'team-backlog:team-1:turn-missed-ws',
        kind: 'team_backlog',
      });
      expect(result.current.unreadByTeam['team-1']).toBeUndefined();

      // A subsequent live WS slotWorkChanged for the same turn_id is deduplicated
      act(() => {
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: backlogSlot,
        });
      });
      expect(bridgeMocks.notificationShow).toHaveBeenCalledTimes(1);
    });

    it('ignores legacy payloads without active_turn_backlog, non-lead slots, and preserves existing 035 unread on the same team', () => {
      syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha Team')]);
      const { result } = mount();

      // Existing 035 unread mark on team-1
      act(() => {
        bridgeMocks.emit('runCompleted', runEvent({ team_id: 'team-1', team_run_id: 'run-prev', status: 'completed' }));
      });
      expect(result.current.unreadByTeam['team-1']?.runId).toBe('run-prev');
      bridgeMocks.notificationShow.mockClear();

      // Legacy slotWorkChanged omitting active_turn_backlog + teammate carrying active_turn_backlog
      act(() => {
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: makeLeadBacklogSlotWork({ active_turn_backlog: undefined }),
        });
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: makeLeadBacklogSlotWork({ slot_id: 'w-1', role: 'teammate' }),
        });
      });

      expect(bridgeMocks.notificationShow).not.toHaveBeenCalled();
      expect(result.current.unreadByTeam['team-1']?.runId).toBe('run-prev');

      // Run-less lead backlog notification on team-1 does not clear team-1's 035 unread mark
      act(() => {
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: makeLeadBacklogSlotWork({ active_turn_id: 'turn-lead-bg' }),
        });
      });
      expect(bridgeMocks.notificationShow).toHaveBeenCalledTimes(1);
      expect(result.current.unreadByTeam['team-1']?.runId).toBe('run-prev');
    });

    it('shows WebUI browser notification on backlog and navigates to /team/:id on click without touching 035 unread', () => {
      platformState.isDesktop = false;
      routerState.pathname = '/guid';
      syncTeamCompletionRegistry([makeTeam('team-1', 'Web Squad')]);
      const { result } = mount();

      act(() => {
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: makeLeadBacklogSlotWork({ active_turn_id: 'turn-web' }),
        });
      });

      expect(FakeBrowserNotification.instances).toHaveLength(1);
      expect(FakeBrowserNotification.instances[0].options.tag).toBe('team-backlog:team-1:turn-web');
      expect(FakeBrowserNotification.instances[0].options.body).toContain(
        'team.notification.leadBacklogNamed::Web Squad'
      );
      expect(result.current.unreadByTeam['team-1']).toBeUndefined();

      FakeBrowserNotification.instances[0].handlers.click?.();
      expect(routerState.navigate).toHaveBeenCalledWith('/team/team-1');
    });

    it('suppresses backlog notification while actively viewing the team in foreground without burning dedupe, then notifies once when away', () => {
      routerState.pathname = '/team/team-1';
      syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha Team')]);
      const { rerender } = mount();

      act(() => {
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: makeLeadBacklogSlotWork({ active_turn_id: 'turn-fg' }),
        });
      });
      expect(bridgeMocks.notificationShow).not.toHaveBeenCalled();

      // Navigate away to /guid and receive next backlog tick -> notifies once
      routerState.pathname = '/guid';
      rerender();
      act(() => {
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: makeLeadBacklogSlotWork({ active_turn_id: 'turn-fg' }),
        });
      });
      expect(bridgeMocks.notificationShow).toHaveBeenCalledTimes(1);
      expect(bridgeMocks.notificationShow).toHaveBeenCalledWith(
        expect.objectContaining({
          team_id: 'team-1',
          dedupe_key: 'team-backlog:team-1:turn-fg',
          allow_when_focused: true,
        })
      );
    });

    it('delivers deduplicated backlog notification when observed from team run-view reconcile while window is unfocused', () => {
      routerState.pathname = '/team/team-1';
      vi.spyOn(document, 'hasFocus').mockReturnValue(false);
      syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha Team')]);
      mount();

      const slot = makeLeadBacklogSlotWork({ active_turn_id: 'turn-runview-reconcile' });
      act(() => {
        observeTeamSlotWorkForBacklog('team-1', [slot]);
        observeTeamSlotWorkForBacklog('team-1', [slot]);
      });

      expect(bridgeMocks.notificationShow).toHaveBeenCalledTimes(1);
      expect(bridgeMocks.notificationShow).toHaveBeenCalledWith(
        expect.objectContaining({
          team_id: 'team-1',
          dedupe_key: 'team-backlog:team-1:turn-runview-reconcile',
          allow_when_focused: false,
        })
      );
    });

    it('invalidates in-flight team.get lookups, closes active browser notifications, and ignores stale clicks on unmount (logout)', async () => {
      platformState.isDesktop = false;
      routerState.pathname = '/guid';
      syncTeamCompletionRegistry([makeTeam('team-cached', 'Cached Squad')]);

      let resolveWebTeamGet!: (team: TTeam) => void;
      bridgeMocks.teamGet.mockImplementationOnce(
        () =>
          new Promise<TTeam>((resolve) => {
            resolveWebTeamGet = resolve;
          })
      );

      const { unmount } = mount();

      // 1. Cached team creates a browser notification immediately; uncached team starts an in-flight team.get
      act(() => {
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-cached',
          slot_work: makeLeadBacklogSlotWork({ active_turn_id: 'turn-cached' }),
        });
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-pending',
          slot_work: makeLeadBacklogSlotWork({ active_turn_id: 'turn-pending' }),
        });
      });

      expect(FakeBrowserNotification.instances).toHaveLength(1);
      expect(bridgeMocks.teamGet).toHaveBeenCalledWith({ id: 'team-pending' });

      // 2. Simulate logout unmounting Layout without a subsequent userId rerender
      unmount();

      // Old browser notification must be closed and its click handler neutralized
      expect(FakeBrowserNotification.instances[0].close).toHaveBeenCalledTimes(1);
      FakeBrowserNotification.instances[0].handlers.click?.();
      expect(window.focus).not.toHaveBeenCalled();
      expect(routerState.navigate).not.toHaveBeenCalled();

      // 3. Late team.get resolution after unmount must not deliver or poison caches
      await act(async () => {
        resolveWebTeamGet(makeTeam('team-pending', 'Secret Alpha', ['conv-secret']));
        await Promise.resolve();
      });

      expect(FakeBrowserNotification.instances).toHaveLength(1);
      expect(bridgeMocks.notificationShow).not.toHaveBeenCalled();
      expect(isKnownTeamAssistantConversation('conv-secret')).toBe(false);

      // 4. Desktop mode unmount also cancels in-flight team.get notification delivery
      platformState.isDesktop = true;
      let resolveDesktopTeamGet!: (team: TTeam) => void;
      bridgeMocks.teamGet.mockImplementationOnce(
        () =>
          new Promise<TTeam>((resolve) => {
            resolveDesktopTeamGet = resolve;
          })
      );

      const desktopMount = mount();
      act(() => {
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-desktop',
          slot_work: makeLeadBacklogSlotWork({ active_turn_id: 'turn-desktop' }),
        });
      });
      desktopMount.unmount();

      await act(async () => {
        resolveDesktopTeamGet(makeTeam('team-desktop', 'Desktop Secret'));
        await Promise.resolve();
      });

      expect(bridgeMocks.notificationShow).not.toHaveBeenCalled();
    });

    it('closes previous-account browser notifications and cancels in-flight team.get (resolve & reject) on account switch', async () => {
      platformState.isDesktop = false;
      routerState.userId = 'user-a';
      routerState.pathname = '/guid';

      let resolvePending!: (team: TTeam) => void;
      let rejectPending!: (error: Error) => void;
      bridgeMocks.teamGet
        .mockImplementationOnce(
          () =>
            new Promise<TTeam>((resolve) => {
              resolvePending = resolve;
            })
        )
        .mockImplementationOnce(
          () =>
            new Promise<TTeam>((_resolve, reject) => {
              rejectPending = reject;
            })
        );

      const { rerender } = mount();
      act(() => {
        syncTeamCompletionRegistry([makeTeam('team-a-cached', 'User A Squad')], 'user-a');
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-a-cached',
          slot_work: makeLeadBacklogSlotWork({ active_turn_id: 'turn-a-cached' }),
        });
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-a-resolve',
          slot_work: makeLeadBacklogSlotWork({ active_turn_id: 'turn-a-resolve' }),
        });
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-a-reject',
          slot_work: makeLeadBacklogSlotWork({ active_turn_id: 'turn-a-reject' }),
        });
      });

      expect(FakeBrowserNotification.instances).toHaveLength(1);

      // Switch to user-b
      routerState.userId = 'user-b';
      rerender();

      expect(FakeBrowserNotification.instances[0].close).toHaveBeenCalledTimes(1);
      FakeBrowserNotification.instances[0].handlers.click?.();
      expect(window.focus).not.toHaveBeenCalled();
      expect(routerState.navigate).not.toHaveBeenCalled();

      await act(async () => {
        resolvePending(makeTeam('team-a-resolve', 'User A Secret', ['conv-a-secret']));
        rejectPending(new Error('network error'));
        await Promise.resolve();
      });

      expect(FakeBrowserNotification.instances).toHaveLength(1);
      expect(bridgeMocks.notificationShow).not.toHaveBeenCalled();
      expect(isKnownTeamAssistantConversation('conv-a-secret')).toBe(false);
    });

    it('deduplicates same-account unmount and remount reconcile while still clearing delivered state on logout, account switch, or team removal', async () => {
      platformState.isDesktop = false;
      routerState.userId = 'user-same';
      routerState.authStatus = 'authenticated';
      routerState.pathname = '/guid';

      const backlogSlot = makeLeadBacklogSlotWork({ active_turn_id: 'turn-1' });
      const firstMount = mount();

      act(() => {
        syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha Squad')], 'user-same');
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: backlogSlot,
        });
      });

      expect(FakeBrowserNotification.instances).toHaveLength(1);
      expect(FakeBrowserNotification.instances[0].options.tag).toBe('team-backlog:team-1:turn-1');

      // Same authenticated user unmounts Layout (e.g., WebUI route bounce #/guid -> #/login -> #/guid)
      firstMount.unmount();

      // Active browser notification is still closed and its click handler neutralized
      expect(FakeBrowserNotification.instances[0].close).toHaveBeenCalledTimes(1);
      FakeBrowserNotification.instances[0].handlers.click?.();
      expect(window.focus).not.toHaveBeenCalled();
      expect(routerState.navigate).not.toHaveBeenCalled();

      // Same authenticated user remounts and reconcile pulls back the same (team-1, turn-1) backlog snapshot
      bridgeMocks.teamGetRunState.mockResolvedValueOnce({
        active_run: null,
        slot_work: [backlogSlot],
      });

      let secondMount!: ReturnType<typeof mount>;
      await act(async () => {
        secondMount = mount();
        await Promise.resolve();
      });

      expect(bridgeMocks.teamGetRunState).toHaveBeenCalledWith({ team_id: 'team-1' });
      expect(FakeBrowserNotification.instances).toHaveLength(1);

      // A new turn_id on the same team notifies once
      act(() => {
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: makeLeadBacklogSlotWork({ active_turn_id: 'turn-2' }),
        });
      });
      expect(FakeBrowserNotification.instances).toHaveLength(2);
      expect(FakeBrowserNotification.instances[1].options.tag).toBe('team-backlog:team-1:turn-2');

      // Deleting the team clears its delivered turn record
      act(() => {
        bridgeMocks.emit('removed', { team_id: 'team-1' });
        syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha Squad')], 'user-same');
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: makeLeadBacklogSlotWork({ active_turn_id: 'turn-2' }),
        });
      });
      expect(FakeBrowserNotification.instances).toHaveLength(3);

      // Logging out (!isAuthenticated) clears all delivered turn records for the account
      routerState.authStatus = 'unauthenticated';
      secondMount.rerender();
      routerState.authStatus = 'authenticated';
      secondMount.rerender();
      act(() => {
        syncTeamCompletionRegistry([makeTeam('team-1', 'Alpha Squad')], 'user-same');
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: makeLeadBacklogSlotWork({ active_turn_id: 'turn-2' }),
        });
      });
      expect(FakeBrowserNotification.instances).toHaveLength(4);

      // Switching accounts clears all delivered turn records
      routerState.userId = 'user-other';
      secondMount.rerender();
      act(() => {
        syncTeamCompletionRegistry([makeTeam('team-1', 'Other Squad')], 'user-other');
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: makeLeadBacklogSlotWork({ active_turn_id: 'turn-2' }),
        });
      });
      expect(FakeBrowserNotification.instances).toHaveLength(5);
    });

    it('allows first backlog delivery after an in-flight team.get lookup is invalidated by same-account unmount and remount', async () => {
      platformState.isDesktop = false;
      routerState.userId = 'user-same';
      routerState.authStatus = 'authenticated';
      routerState.pathname = '/guid';

      let resolveStaleTeamGet!: (team: TTeam) => void;
      bridgeMocks.teamGet
        .mockImplementationOnce(
          () =>
            new Promise<TTeam>((resolve) => {
              resolveStaleTeamGet = resolve;
            })
        )
        .mockResolvedValueOnce(makeTeam('team-1', 'Alpha Squad'));

      const backlogSlot = makeLeadBacklogSlotWork({ active_turn_id: 'turn-1' });
      const firstMount = mount();

      // Uncached team triggers async team.get
      act(() => {
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: backlogSlot,
        });
      });
      expect(bridgeMocks.teamGet).toHaveBeenCalledTimes(1);
      expect(FakeBrowserNotification.instances).toHaveLength(0);

      // Unmount before team.get settles; late resolution must be ignored (0 deliveries, no fake dedupe)
      firstMount.unmount();

      await act(async () => {
        resolveStaleTeamGet(makeTeam('team-1', 'Stale Squad', ['conv-stale']));
        await Promise.resolve();
      });

      expect(FakeBrowserNotification.instances).toHaveLength(0);
      expect(isKnownTeamAssistantConversation('conv-stale')).toBe(false);

      // Same account remounts and reconcile pulls back the same (team-1, turn-1) backlog snapshot -> delivers once
      bridgeMocks.teamGetRunState.mockResolvedValueOnce({
        active_run: null,
        slot_work: [backlogSlot],
      });

      await act(async () => {
        mount();
        await Promise.resolve();
        await Promise.resolve();
      });

      expect(bridgeMocks.teamGetRunState).toHaveBeenCalledWith({ team_id: 'team-1' });
      expect(bridgeMocks.teamGet).toHaveBeenCalledTimes(2);
      expect(FakeBrowserNotification.instances).toHaveLength(1);
      expect(FakeBrowserNotification.instances[0].options.tag).toBe('team-backlog:team-1:turn-1');
      expect(FakeBrowserNotification.instances[0].options.body).toContain(
        'team.notification.leadBacklogNamed::Alpha Squad'
      );

      // Subsequent updates for the same turn remain deduplicated
      act(() => {
        bridgeMocks.emit('slotWorkChanged', {
          team_id: 'team-1',
          slot_work: backlogSlot,
        });
      });
      expect(FakeBrowserNotification.instances).toHaveLength(1);
    });
  });
});
