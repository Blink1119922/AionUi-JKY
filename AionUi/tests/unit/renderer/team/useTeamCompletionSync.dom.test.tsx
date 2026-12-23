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

vi.mock('@renderer/hooks/context/AuthContext', () => ({ useAuth: () => ({ user: { id: routerState.userId } }) }));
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
    t: (k: string, params?: { name?: string }) => (params?.name ? `${k}::${params.name}` : k),
  }),
}));

import {
  isKnownTeamAssistantConversation,
  resetTeamCompletionStoreForTest,
  syncTeamCompletionRegistry,
  useTeamCompletionSync,
  useTeamCompletionUnread,
} from '@/renderer/pages/team/hooks/useTeamCompletionStore';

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
});
