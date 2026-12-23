/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React from 'react';
import { act, cleanup, render, renderHook } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { TChatConversation } from '@/common/config/storage';

type Deferred<T> = {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (reason?: unknown) => void;
};

const createDeferred = <T>(): Deferred<T> => {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
};

const settleAndFlush = async (settle: () => void) => {
  await act(async () => {
    settle();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
  });
};

const mocks = vi.hoisted(() => {
  // vitest.dom.setup.ts attaches a stub window.electronAPI before tests load.
  // Clear it prior to importing AuthContext so AuthProvider runs in real WebUI mode.
  if (typeof window !== 'undefined') {
    (window as unknown as { electronAPI?: unknown }).electronAPI = undefined;
  }

  const emitterHandlers: Record<string, Array<() => void>> = {};
  const listChangedHandlers: Array<
    (event: { conversation_id: string; action: 'created' | 'updated' | 'deleted' }) => void
  > = [];
  const responseStreamHandlers: Array<
    (message: { conversation_id: string; type: string; data?: unknown; turn_id?: string | null }) => void
  > = [];
  const turnCompletedHandlers: Array<
    (event: {
      session_id: string;
      turn_id: string;
      status: 'pending' | 'running' | 'finished';
      state: 'ai_waiting_input' | 'error' | 'stopped' | 'ai_generating';
    }) => void
  > = [];
  const confirmationRemoveHandlers: Array<(event: { conversation_id: string; id: string }) => void> = [];

  const pendingQueue: Array<Deferred<unknown>> = [];
  let activeInFlight = 0;
  let maxInFlight = 0;
  let totalCalls = 0;

  const resetMockState = () => {
    for (const key of Object.keys(emitterHandlers)) {
      delete emitterHandlers[key];
    }
    listChangedHandlers.length = 0;
    responseStreamHandlers.length = 0;
    turnCompletedHandlers.length = 0;
    confirmationRemoveHandlers.length = 0;
    pendingQueue.length = 0;
    activeInFlight = 0;
    maxInFlight = 0;
    totalCalls = 0;
  };

  const invokeGetUserConversations = vi.fn(() => {
    const deferred = createDeferred<unknown>();
    pendingQueue.push(deferred);
    totalCalls += 1;
    activeInFlight += 1;
    if (activeInFlight > maxInFlight) {
      maxInFlight = activeInFlight;
    }
    return deferred.promise.finally(() => {
      activeInFlight -= 1;
    });
  });

  return {
    emitterHandlers,
    listChangedHandlers,
    responseStreamHandlers,
    turnCompletedHandlers,
    confirmationRemoveHandlers,
    pendingQueue,
    invokeGetUserConversations,
    resetMockState,
    getMetrics: () => ({ activeInFlight, maxInFlight, totalCalls }),
    emitHistoryRefresh: () => {
      for (const fn of (emitterHandlers['chat.history.refresh'] ?? []).slice()) {
        fn();
      }
    },
    emitListChanged: (event: { conversation_id: string; action: 'created' | 'updated' | 'deleted' }) => {
      for (const fn of listChangedHandlers.slice()) {
        fn(event);
      }
    },
    emitResponseStream: (message: {
      conversation_id: string;
      type: string;
      data?: unknown;
      turn_id?: string | null;
    }) => {
      for (const fn of responseStreamHandlers.slice()) {
        fn(message);
      }
    },
    emitTurnCompleted: (event: {
      session_id: string;
      turn_id: string;
      status: 'pending' | 'running' | 'finished';
      state: 'ai_waiting_input' | 'error' | 'stopped' | 'ai_generating';
    }) => {
      for (const fn of turnCompletedHandlers.slice()) {
        fn(event);
      }
    },
    emitConfirmationRemove: (event: { conversation_id: string; id: string }) => {
      for (const fn of confirmationRemoveHandlers.slice()) {
        fn(event);
      }
    },
  };
});

vi.mock('@/renderer/utils/emitter', () => ({
  addEventListener: vi.fn((event: string, fn: () => void) => {
    mocks.emitterHandlers[event] = mocks.emitterHandlers[event] ?? [];
    mocks.emitterHandlers[event].push(fn);
    return () => {
      mocks.emitterHandlers[event] = (mocks.emitterHandlers[event] ?? []).filter((h) => h !== fn);
    };
  }),
}));

vi.mock('@/common/adapter/sessionRefresh', () => ({
  refreshSession: vi.fn().mockResolvedValue(false),
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    database: {
      getUserConversations: {
        invoke: mocks.invokeGetUserConversations,
      },
    },
    conversation: {
      listChanged: {
        on: vi.fn((cb: (event: { conversation_id: string; action: 'created' | 'updated' | 'deleted' }) => void) => {
          mocks.listChangedHandlers.push(cb);
          return () => {
            const idx = mocks.listChangedHandlers.indexOf(cb);
            if (idx >= 0) mocks.listChangedHandlers.splice(idx, 1);
          };
        }),
      },
      responseStream: {
        on: vi.fn(
          (
            cb: (message: { conversation_id: string; type: string; data?: unknown; turn_id?: string | null }) => void
          ) => {
            mocks.responseStreamHandlers.push(cb);
            return () => {
              const idx = mocks.responseStreamHandlers.indexOf(cb);
              if (idx >= 0) mocks.responseStreamHandlers.splice(idx, 1);
            };
          }
        ),
      },
      turnCompleted: {
        on: vi.fn(
          (
            cb: (event: {
              session_id: string;
              turn_id: string;
              status: 'pending' | 'running' | 'finished';
              state: 'ai_waiting_input' | 'error' | 'stopped' | 'ai_generating';
            }) => void
          ) => {
            mocks.turnCompletedHandlers.push(cb);
            return () => {
              const idx = mocks.turnCompletedHandlers.indexOf(cb);
              if (idx >= 0) mocks.turnCompletedHandlers.splice(idx, 1);
            };
          }
        ),
      },
      confirmation: {
        remove: {
          on: vi.fn((cb: (event: { conversation_id: string; id: string }) => void) => {
            mocks.confirmationRemoveHandlers.push(cb);
            return () => {
              const idx = mocks.confirmationRemoveHandlers.indexOf(cb);
              if (idx >= 0) mocks.confirmationRemoveHandlers.splice(idx, 1);
            };
          }),
        },
      },
    },
    application: {
      writeRendererLog: {
        invoke: vi.fn().mockResolvedValue(undefined),
      },
    },
  },
}));

import { AuthProvider, useAuth, type AuthUser } from '@/renderer/hooks/context/AuthContext';
import {
  getSnapshotConversationName,
  getSnapshotConversationProjectId,
  isSnapshotTeamConversation,
  resetConversationListSyncStore,
  resetConversationListSyncStoreForTest,
  useConversationListSync,
} from '@/renderer/pages/conversation/GroupedHistory/hooks/useConversationListSync';

const flushMicrotasks = async () => {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
  });
};

const installMockAuthFetch = (initialUser: AuthUser | null, extraUsers: AuthUser[] = []) => {
  let activeUser: AuthUser | null = initialUser;
  const usersByUsername = new Map<string, AuthUser>();
  if (initialUser) {
    usersByUsername.set(initialUser.username, initialUser);
  }
  for (const user of extraUsers) {
    usersByUsername.set(user.username, user);
  }

  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url;

    if (url === '/api/auth/user') {
      if (activeUser) {
        return {
          ok: true,
          status: 200,
          json: async () => ({ success: true, user: activeUser }),
        } as Response;
      }
      return {
        ok: false,
        status: 401,
        json: async () => ({ success: false }),
      } as Response;
    }

    if (url === '/login') {
      const body = JSON.parse(String(init?.body ?? '{}')) as { username?: string };
      const matched = (body.username && usersByUsername.get(body.username)) || null;
      if (!matched) {
        return {
          ok: false,
          status: 401,
          json: async () => ({ success: false, message: 'Invalid credentials' }),
        } as Response;
      }
      activeUser = matched;
      return {
        ok: true,
        status: 200,
        json: async () => ({ success: true, user: matched }),
      } as Response;
    }

    if (url === '/logout') {
      activeUser = null;
      return {
        ok: true,
        status: 200,
        json: async () => ({ success: true }),
      } as Response;
    }

    throw new Error(`Unexpected fetch URL in conversationListSyncSingleFlight test: ${url}`);
  });

  vi.stubGlobal('fetch', fetchMock);

  return {
    setServerUser: (user: AuthUser | null) => {
      activeUser = user;
    },
    fetchMock,
  };
};

const renderWithRealAuth = (options?: {
  unmountWhenUnauthenticated?: boolean;
  strictMode?: boolean;
  consumerCount?: number;
}) => {
  const unmountWhenUnauthenticated = options?.unmountWhenUnauthenticated ?? true;
  const consumerCount = options?.consumerCount ?? 1;
  let latestAuth!: ReturnType<typeof useAuth>;
  let latestListSync: ReturnType<typeof useConversationListSync> | null = null;
  let mountCount = 0;
  let unmountCount = 0;

  const ListSyncConsumer: React.FC = () => {
    latestListSync = useConversationListSync();
    React.useEffect(() => {
      mountCount += 1;
      return () => {
        unmountCount += 1;
        latestListSync = null;
      };
    }, []);
    return null;
  };

  const ProtectedShell: React.FC = () => {
    const auth = useAuth();
    latestAuth = auth;
    if (unmountWhenUnauthenticated && auth.status !== 'authenticated') {
      return null;
    }
    return React.createElement(
      React.Fragment,
      null,
      ...Array.from({ length: consumerCount }, (_, index) => React.createElement(ListSyncConsumer, { key: index }))
    );
  };

  const tree = React.createElement(AuthProvider, null, React.createElement(ProtectedShell));
  const rendered = render(options?.strictMode ? React.createElement(React.StrictMode, null, tree) : tree);

  return {
    ...rendered,
    getAuth: () => latestAuth,
    getListSync: () => latestListSync,
    getMountMetrics: () => ({ mountCount, unmountCount }),
  };
};

const makeConv = (
  id: string,
  overrides: Partial<TChatConversation> & { project_id?: string | null } = {}
): TChatConversation =>
  ({
    id,
    name: `Chat ${id}`,
    type: 'gemini',
    extra: {},
    createTime: 1000,
    modifyTime: 1000,
    ...overrides,
  }) as TChatConversation;

describe('useConversationListSync single-flight, unknown-id dedupe, snapshot protection, and epoch isolation', () => {
  beforeEach(() => {
    localStorage.clear();
    mocks.resetMockState();
    mocks.invokeGetUserConversations.mockClear();
  });

  afterEach(() => {
    cleanup();
    resetConversationListSyncStoreForTest();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('caps in-flight concurrency at 1 during event bursts and issues exactly 1 trailing refresh', async () => {
    const { result } = renderHook(() => useConversationListSync());

    expect(mocks.getMetrics()).toEqual({ activeInFlight: 1, maxInFlight: 1, totalCalls: 1 });

    // Burst 100 unknown-conversation stream frames plus authoritative refresh triggers while req #1 is pending.
    act(() => {
      for (let i = 0; i < 100; i++) {
        mocks.emitResponseStream({ conversation_id: 'unknown-conv', type: 'content', data: `chunk-${i}` });
      }
      mocks.emitListChanged({ conversation_id: 'conv-created', action: 'created' });
      mocks.emitTurnCompleted({
        session_id: 'conv-turn',
        turn_id: 'turn-1',
        status: 'finished',
        state: 'ai_waiting_input',
      });
      mocks.emitHistoryRefresh();
    });

    expect(mocks.getMetrics()).toEqual({ activeInFlight: 1, maxInFlight: 1, totalCalls: 1 });

    // Resolve initial request with older snapshot; store must launch exactly 1 trailing refresh.
    await settleAndFlush(() => {
      mocks.pendingQueue[0].resolve({ items: [makeConv('conv-old', { name: 'Old' })] });
    });

    expect(mocks.getMetrics()).toEqual({ activeInFlight: 1, maxInFlight: 1, totalCalls: 2 });
    expect(result.current.conversations.map((c) => c.id)).toEqual(['conv-old']);

    // Resolve trailing request with latest snapshot; no further refresh should fire.
    await settleAndFlush(() => {
      mocks.pendingQueue[1].resolve({
        items: [makeConv('conv-created', { name: 'Latest' }), makeConv('unknown-conv', { name: 'Streamed' })],
      });
    });

    expect(mocks.getMetrics()).toEqual({ activeInFlight: 0, maxInFlight: 1, totalCalls: 2 });
    expect(result.current.conversations.map((c) => c.id)).toEqual(['conv-created', 'unknown-conv']);
    expect(getSnapshotConversationName('conv-created')).toBe('Latest');
  });

  it('queues another trailing refresh when a secondary listChanged arrives while the trailing refresh is in flight', async () => {
    const { result } = renderHook(() => useConversationListSync());

    act(() => {
      mocks.emitListChanged({ conversation_id: 'conv-2', action: 'created' });
    });

    await settleAndFlush(() => {
      mocks.pendingQueue[0].resolve({ items: [makeConv('conv-1')] });
    });
    expect(mocks.getMetrics()).toEqual({ activeInFlight: 1, maxInFlight: 1, totalCalls: 2 });

    // Secondary change arrives while trailing request #2 is still in flight.
    act(() => {
      mocks.emitListChanged({ conversation_id: 'conv-3', action: 'created' });
    });
    expect(mocks.getMetrics()).toEqual({ activeInFlight: 1, maxInFlight: 1, totalCalls: 2 });

    // Resolving request #2 must kick off request #3.
    await settleAndFlush(() => {
      mocks.pendingQueue[1].resolve({ items: [makeConv('conv-1'), makeConv('conv-2')] });
    });
    expect(mocks.getMetrics()).toEqual({ activeInFlight: 1, maxInFlight: 1, totalCalls: 3 });

    await settleAndFlush(() => {
      mocks.pendingQueue[2].resolve({ items: [makeConv('conv-1'), makeConv('conv-2'), makeConv('conv-3')] });
    });

    expect(mocks.getMetrics()).toEqual({ activeInFlight: 0, maxInFlight: 1, totalCalls: 3 });
    expect(result.current.conversations.map((c) => c.id)).toEqual(['conv-1', 'conv-2', 'conv-3']);
  });

  it('does not repeatedly refresh for archived/absent unknown stream frames and re-checks after authoritative events', async () => {
    const { result } = renderHook(() => useConversationListSync());

    await settleAndFlush(() => {
      mocks.pendingQueue[0].resolve({ items: [makeConv('conv-1')] });
    });
    expect(mocks.getMetrics().totalCalls).toBe(1);

    // First stream frame for an archived conversation triggers 1 check, without spoofing known/team state.
    act(() => {
      mocks.emitResponseStream({ conversation_id: 'archived-conv', type: 'content', data: 'frame-0' });
    });
    expect(mocks.getMetrics().totalCalls).toBe(2);
    expect(isSnapshotTeamConversation('archived-conv')).toBe(false);
    expect(getSnapshotConversationName('archived-conv')).toBeUndefined();
    expect(getSnapshotConversationProjectId('archived-conv')).toBeUndefined();

    // Server returns list still omitting `archived-conv`.
    await settleAndFlush(() => {
      mocks.pendingQueue[1].resolve({ items: [makeConv('conv-1')] });
    });
    expect(mocks.getMetrics()).toEqual({ activeInFlight: 0, maxInFlight: 1, totalCalls: 2 });

    // 50 subsequent stream frames for `archived-conv` must NOT trigger any further list fetches.
    act(() => {
      for (let i = 1; i <= 50; i++) {
        mocks.emitResponseStream({ conversation_id: 'archived-conv', type: 'content', data: `frame-${i}` });
      }
    });
    expect(mocks.getMetrics().totalCalls).toBe(2);
    expect(isSnapshotTeamConversation('archived-conv')).toBe(false);
    expect(getSnapshotConversationProjectId('archived-conv')).toBeUndefined();

    // Unrelated listChanged refreshes the list without lifting suppression on `archived-conv`.
    act(() => {
      mocks.emitListChanged({ conversation_id: 'conv-other', action: 'created' });
    });
    await settleAndFlush(() => {
      mocks.pendingQueue[2].resolve({ items: [makeConv('conv-1'), makeConv('conv-other')] });
    });
    expect(mocks.getMetrics().totalCalls).toBe(3);

    act(() => {
      mocks.emitResponseStream({ conversation_id: 'archived-conv', type: 'content', data: 'still-archived' });
    });
    expect(mocks.getMetrics().totalCalls).toBe(3);

    // Authoritative listChanged for `archived-conv` clears suppression and refreshes.
    act(() => {
      mocks.emitListChanged({ conversation_id: 'archived-conv', action: 'updated' });
    });
    expect(mocks.getMetrics().totalCalls).toBe(4);

    // Even if that response still missed it, suppression was lifted so a follow-up frame can re-check once.
    await settleAndFlush(() => {
      mocks.pendingQueue[3].resolve({ items: [makeConv('conv-1'), makeConv('conv-other')] });
    });

    act(() => {
      mocks.emitResponseStream({ conversation_id: 'archived-conv', type: 'content', data: 'restored-frame' });
    });
    expect(mocks.getMetrics().totalCalls).toBe(5);

    await settleAndFlush(() => {
      mocks.pendingQueue[4].resolve({
        items: [makeConv('conv-1'), makeConv('conv-other'), makeConv('archived-conv', { name: 'Restored' })],
      });
    });

    expect(result.current.conversations.map((c) => c.id)).toContain('archived-conv');
    expect(getSnapshotConversationName('archived-conv')).toBe('Restored');

    // Now that it is known, further stream frames do not trigger refreshes.
    act(() => {
      mocks.emitResponseStream({ conversation_id: 'archived-conv', type: 'content', data: 'known-frame' });
    });
    expect(mocks.getMetrics().totalCalls).toBe(5);

    // Verify `chat.history.refresh` and `turnCompleted` also lift suppression for absent IDs.
    act(() => {
      mocks.emitResponseStream({ conversation_id: 'beyond-limit-conv', type: 'content', data: 'first' });
    });
    await settleAndFlush(() => {
      mocks.pendingQueue[5].resolve({ items: [makeConv('conv-1')] });
    });
    expect(mocks.getMetrics().totalCalls).toBe(6);

    act(() => {
      mocks.emitResponseStream({ conversation_id: 'beyond-limit-conv', type: 'content', data: 'suppressed' });
    });
    expect(mocks.getMetrics().totalCalls).toBe(6);

    act(() => {
      mocks.emitHistoryRefresh();
    });
    await settleAndFlush(() => {
      mocks.pendingQueue[6].resolve({ items: [makeConv('conv-1')] });
    });
    expect(mocks.getMetrics().totalCalls).toBe(7);

    act(() => {
      mocks.emitResponseStream({ conversation_id: 'beyond-limit-conv', type: 'content', data: 're-checked' });
    });
    await settleAndFlush(() => {
      mocks.pendingQueue[7].resolve({ items: [makeConv('conv-1')] });
    });
    expect(mocks.getMetrics().totalCalls).toBe(8);

    act(() => {
      mocks.emitTurnCompleted({
        session_id: 'beyond-limit-conv',
        turn_id: 'turn-b',
        status: 'finished',
        state: 'ai_waiting_input',
      });
    });
    await settleAndFlush(() => {
      mocks.pendingQueue[8].resolve({ items: [makeConv('conv-1')] });
    });
    expect(mocks.getMetrics().totalCalls).toBe(9);

    act(() => {
      mocks.emitResponseStream({ conversation_id: 'beyond-limit-conv', type: 'content', data: 'after-turn' });
    });
    expect(mocks.getMetrics().totalCalls).toBe(10);
  });

  it('preserves all four snapshot states on transient errors and malformed payloads, and clears on legal empty items', async () => {
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const { result } = renderHook(() => useConversationListSync());

    await settleAndFlush(() => {
      mocks.pendingQueue[0].resolve({
        items: [
          makeConv('single-1', { name: 'Single Chat', project_id: 'proj-1' }),
          makeConv('team-1', { name: 'Team Slot', project_id: 'proj-team', extra: { team_id: 't-1' } as never }),
          makeConv('health-1', { name: 'Health Check', project_id: null, extra: { is_health_check: true } as never }),
        ],
      });
    });

    expect(result.current.conversations.map((c) => c.id)).toEqual(['single-1']);
    expect(getSnapshotConversationName('single-1')).toBe('Single Chat');
    expect(isSnapshotTeamConversation('team-1')).toBe(true);
    expect(isSnapshotTeamConversation('single-1')).toBe(false);
    expect(getSnapshotConversationProjectId('single-1')).toBe('proj-1');
    expect(getSnapshotConversationProjectId('team-1')).toBe('proj-team');
    expect(getSnapshotConversationProjectId('health-1')).toBeNull();

    // 1. Transient rejection must preserve all four states and keep known IDs recognised.
    act(() => {
      mocks.emitHistoryRefresh();
    });
    await settleAndFlush(() => {
      mocks.pendingQueue[1].reject(new Error('503 service unavailable'));
    });

    expect(errorSpy).toHaveBeenCalledTimes(1);
    expect(result.current.conversations.map((c) => c.id)).toEqual(['single-1']);
    expect(getSnapshotConversationName('single-1')).toBe('Single Chat');
    expect(isSnapshotTeamConversation('team-1')).toBe(true);
    expect(getSnapshotConversationProjectId('single-1')).toBe('proj-1');
    expect(getSnapshotConversationProjectId('team-1')).toBe('proj-team');
    expect(getSnapshotConversationProjectId('health-1')).toBeNull();

    const callsAfterReject = mocks.getMetrics().totalCalls;
    act(() => {
      mocks.emitResponseStream({ conversation_id: 'single-1', type: 'content', data: 'known-after-reject' });
      mocks.emitResponseStream({ conversation_id: 'team-1', type: 'content', data: 'team-after-reject' });
      mocks.emitResponseStream({ conversation_id: 'health-1', type: 'content', data: 'health-after-reject' });
    });
    expect(mocks.getMetrics().totalCalls).toBe(callsAfterReject);

    // 2. Malformed responses (null and non-array items) must also preserve all four states.
    const assertMalformedPreservesSnapshot = async (malformed: unknown) => {
      act(() => {
        mocks.emitHistoryRefresh();
      });
      await settleAndFlush(() => {
        mocks.pendingQueue[mocks.pendingQueue.length - 1].resolve(malformed);
      });

      expect(result.current.conversations.map((c) => c.id)).toEqual(['single-1']);
      expect(isSnapshotTeamConversation('team-1')).toBe(true);
      expect(getSnapshotConversationProjectId('single-1')).toBe('proj-1');
      expect(getSnapshotConversationProjectId('team-1')).toBe('proj-team');
    };

    await assertMalformedPreservesSnapshot(null);
    await assertMalformedPreservesSnapshot({});
    await assertMalformedPreservesSnapshot({ items: null });
    await assertMalformedPreservesSnapshot({ items: 'not-an-array' });

    const callsAfterMalformed = mocks.getMetrics().totalCalls;
    act(() => {
      mocks.emitResponseStream({ conversation_id: 'single-1', type: 'content', data: 'known-after-malformed' });
      mocks.emitResponseStream({ conversation_id: 'team-1', type: 'content', data: 'team-after-malformed' });
    });
    expect(mocks.getMetrics().totalCalls).toBe(callsAfterMalformed);
    expect(errorSpy).toHaveBeenCalledTimes(5);

    // 3. Legal empty `{ items: [] }` must clear all four states cleanly.
    act(() => {
      mocks.emitHistoryRefresh();
    });
    await settleAndFlush(() => {
      mocks.pendingQueue[mocks.pendingQueue.length - 1].resolve({ items: [] });
    });

    expect(result.current.conversations).toEqual([]);
    expect(getSnapshotConversationName('single-1')).toBeUndefined();
    expect(isSnapshotTeamConversation('team-1')).toBe(false);
    expect(getSnapshotConversationProjectId('single-1')).toBeUndefined();
    expect(getSnapshotConversationProjectId('team-1')).toBeUndefined();
    expect(getSnapshotConversationProjectId('health-1')).toBeUndefined();

    // Since `conversation_idsState` was legally emptied, a stream frame for `single-1` now triggers a fresh fetch.
    const callsAfterEmpty = mocks.getMetrics().totalCalls;
    act(() => {
      mocks.emitResponseStream({ conversation_id: 'single-1', type: 'content', data: 'after-empty' });
    });
    expect(mocks.getMetrics().totalCalls).toBe(callsAfterEmpty + 1);
  });

  it('drops stale responses and pending trailing refreshes after an explicit store reset', async () => {
    const { result } = renderHook(() => useConversationListSync());

    // Queue a trailing refresh on epoch N before resetting.
    act(() => {
      mocks.emitListChanged({ conversation_id: 'stale-conv', action: 'created' });
    });
    expect(mocks.getMetrics().totalCalls).toBe(1);

    act(() => {
      resetConversationListSyncStore();
    });

    // Late response from pre-reset epoch must be completely ignored and must NOT schedule a trailing request.
    await settleAndFlush(() => {
      mocks.pendingQueue[0].resolve({
        items: [
          makeConv('stale-conv', { name: 'Stale', project_id: 'proj-stale' }),
          makeConv('stale-team', { project_id: 'proj-team', extra: { team_id: 't-stale' } as never }),
        ],
      });
    });

    expect(result.current.conversations).toEqual([]);
    expect(getSnapshotConversationName('stale-conv')).toBeUndefined();
    expect(isSnapshotTeamConversation('stale-team')).toBe(false);
    expect(getSnapshotConversationProjectId('stale-conv')).toBeUndefined();
    expect(mocks.getMetrics().totalCalls).toBe(1);
  });

  it('isolates epochs across WebUI user switches and logout so previous user responses never pollute the next user', async () => {
    const alice: AuthUser = { id: 'alice', username: 'alice' };
    const bob: AuthUser = { id: 'bob', username: 'bob' };
    installMockAuthFetch(alice, [bob]);

    const harness = renderWithRealAuth({ unmountWhenUnauthenticated: false });
    await flushMicrotasks();

    expect(harness.getAuth().status).toBe('authenticated');
    expect(harness.getAuth().user?.id).toBe('alice');
    expect(mocks.getMetrics().totalCalls).toBe(1);

    // Dirty Alice's epoch while Alice's request #1 is still in flight.
    act(() => {
      mocks.emitListChanged({ conversation_id: 'alice-conv', action: 'created' });
    });

    // Switch authenticated user directly to Bob before Alice's request settles.
    await act(async () => {
      await harness.getAuth().login({ username: 'bob', password: 'pw' });
    });
    await flushMicrotasks();

    expect(harness.getAuth().user?.id).toBe('bob');
    expect(mocks.getMetrics().totalCalls).toBe(2);
    expect(harness.getListSync()?.conversations).toEqual([]);

    // Alice's stale request #1 arrives while Bob's request #2 is still in flight.
    await settleAndFlush(() => {
      mocks.pendingQueue[0].resolve({
        items: [
          makeConv('alice-conv', { name: 'Alice Secret', project_id: 'proj-alice' }),
          makeConv('alice-team', { project_id: 'proj-alice-team', extra: { team_id: 'team-alice' } as never }),
        ],
      });
    });

    // Alice's snapshot must be dropped, and Alice's .finally must NOT clear Bob's inFlightRefresh or spawn a 3rd call.
    expect(harness.getListSync()?.conversations).toEqual([]);
    expect(getSnapshotConversationName('alice-conv')).toBeUndefined();
    expect(isSnapshotTeamConversation('alice-team')).toBe(false);
    expect(getSnapshotConversationProjectId('alice-conv')).toBeUndefined();
    expect(mocks.getMetrics().totalCalls).toBe(2);

    // Verify Bob's in-flight slot is still intact: triggering listChanged queues trailing refresh rather than firing concurrently.
    act(() => {
      mocks.emitListChanged({ conversation_id: 'bob-conv-2', action: 'created' });
    });
    expect(mocks.getMetrics().totalCalls).toBe(2);

    // Bob's request #2 settles -> applies Bob's snapshot and launches Bob's trailing request #3.
    await settleAndFlush(() => {
      mocks.pendingQueue[1].resolve({ items: [makeConv('bob-conv-1', { name: 'Bob 1', project_id: 'proj-bob' })] });
    });

    expect(harness.getListSync()?.conversations.map((c) => c.id)).toEqual(['bob-conv-1']);
    expect(getSnapshotConversationProjectId('bob-conv-1')).toBe('proj-bob');
    expect(mocks.getMetrics().totalCalls).toBe(3);

    await settleAndFlush(() => {
      mocks.pendingQueue[2].resolve({
        items: [makeConv('bob-conv-1', { name: 'Bob 1' }), makeConv('bob-conv-2', { name: 'Bob 2' })],
      });
    });
    expect(harness.getListSync()?.conversations.map((c) => c.id)).toEqual(['bob-conv-1', 'bob-conv-2']);

    // Logout clears state immediately and suppresses refreshes while unauthenticated.
    await act(async () => {
      await harness.getAuth().logout();
    });
    await flushMicrotasks();

    expect(harness.getAuth().status).toBe('unauthenticated');
    expect(harness.getListSync()?.conversations).toEqual([]);
    expect(getSnapshotConversationName('bob-conv-1')).toBeUndefined();
    expect(mocks.getMetrics().totalCalls).toBe(3);

    act(() => {
      mocks.emitHistoryRefresh();
    });
    expect(mocks.getMetrics().totalCalls).toBe(3);
  });

  it('resets epoch on real WebUI logout even when ProtectedLayout unmounts the hook, and refetches when the same account logs back in', async () => {
    const alice: AuthUser = { id: 'alice', username: 'alice' };
    installMockAuthFetch(alice);

    const harness = renderWithRealAuth({ unmountWhenUnauthenticated: true });
    await flushMicrotasks();

    expect(harness.getAuth().status).toBe('authenticated');
    expect(harness.getMountMetrics()).toEqual({ mountCount: 1, unmountCount: 0 });
    expect(mocks.getMetrics()).toEqual({ activeInFlight: 1, maxInFlight: 1, totalCalls: 1 });

    // Arm pendingRefresh while Alice's initial request is still in flight.
    act(() => {
      mocks.emitListChanged({ conversation_id: 'alice-secret', action: 'created' });
    });

    // Real logout causes ProtectedLayout to immediately unmount useConversationListSync.
    await act(async () => {
      await harness.getAuth().logout();
    });
    await flushMicrotasks();

    expect(harness.getAuth().status).toBe('unauthenticated');
    expect(harness.getListSync()).toBeNull();
    expect(harness.getMountMetrics()).toEqual({ mountCount: 1, unmountCount: 1 });

    // Late response from pre-logout epoch arrives after unmount: must be dropped with zero trailing refresh.
    await settleAndFlush(() => {
      mocks.pendingQueue[0].resolve({
        items: [
          makeConv('alice-secret', { name: 'Alice Secret', project_id: 'proj-alice' }),
          makeConv('alice-team', { project_id: 'proj-alice-team', extra: { team_id: 'team-alice' } as never }),
        ],
      });
    });

    expect(getSnapshotConversationName('alice-secret')).toBeUndefined();
    expect(getSnapshotConversationProjectId('alice-secret')).toBeUndefined();
    expect(isSnapshotTeamConversation('alice-team')).toBe(false);
    expect(mocks.getMetrics().totalCalls).toBe(1);

    // Same account (Alice) logs back in and ProtectedLayout remounts the hook -> must trigger a fresh initial read.
    await act(async () => {
      await harness.getAuth().login({ username: 'alice', password: 'pw' });
    });
    await flushMicrotasks();

    expect(harness.getAuth().status).toBe('authenticated');
    expect(harness.getMountMetrics()).toEqual({ mountCount: 2, unmountCount: 1 });
    expect(mocks.getMetrics().totalCalls).toBe(2);
    expect(harness.getListSync()?.conversations).toEqual([]);

    await settleAndFlush(() => {
      mocks.pendingQueue[1].resolve({
        items: [makeConv('alice-fresh', { name: 'Alice Fresh', project_id: 'proj-alice-2' })],
      });
    });

    expect(harness.getListSync()?.conversations.map((c) => c.id)).toEqual(['alice-fresh']);
    expect(getSnapshotConversationName('alice-fresh')).toBe('Alice Fresh');
    expect(getSnapshotConversationProjectId('alice-fresh')).toBe('proj-alice-2');
    expect(mocks.getMetrics()).toEqual({ activeInFlight: 0, maxInFlight: 1, totalCalls: 2 });
  });

  it('resets epoch when session expires via refresh() 401 and ProtectedLayout unmounts the hook', async () => {
    const alice: AuthUser = { id: 'alice', username: 'alice' };
    const server = installMockAuthFetch(alice);

    const harness = renderWithRealAuth({ unmountWhenUnauthenticated: true });
    await flushMicrotasks();

    expect(mocks.getMetrics().totalCalls).toBe(1);
    act(() => {
      mocks.emitListChanged({ conversation_id: 'alice-expired', action: 'created' });
    });

    // Session becomes invalid on backend; refresh() drops to checking -> unauthenticated and unmounts child.
    server.setServerUser(null);
    await act(async () => {
      await harness.getAuth().refresh();
    });
    await flushMicrotasks();

    expect(harness.getAuth().status).toBe('unauthenticated');
    expect(harness.getListSync()).toBeNull();

    await settleAndFlush(() => {
      mocks.pendingQueue[0].resolve({
        items: [makeConv('alice-expired', { name: 'Expired Secret', project_id: 'proj-exp' })],
      });
    });

    expect(getSnapshotConversationName('alice-expired')).toBeUndefined();
    expect(mocks.getMetrics().totalCalls).toBe(1);
  });

  it('isolates manual unread state across WebUI accounts while preserving per-account persistence across re-login', async () => {
    const alice: AuthUser = { id: 'alice', username: 'alice' };
    const bob: AuthUser = { id: 'bob', username: 'bob' };
    installMockAuthFetch(alice, [bob]);

    let latestAuth!: ReturnType<typeof useAuth>;
    let latestListSync: ReturnType<typeof useConversationListSync> | null = null;
    let showLoggedOutProbe = false;
    let loggedOutRenderManualUnread: boolean | null = null;
    let latestProbeSync: ReturnType<typeof useConversationListSync> | null = null;

    const ListSyncConsumer: React.FC = () => {
      latestListSync = useConversationListSync();
      React.useEffect(() => {
        return () => {
          latestListSync = null;
        };
      }, []);
      return null;
    };

    const LoggedOutProbe: React.FC = () => {
      const sync = useConversationListSync();
      if (loggedOutRenderManualUnread === null) {
        // Capture during render BEFORE LoggedOutProbe's own useLayoutEffect runs,
        // proving logout itself cleared manualUnreadConversationIdsState on unmount.
        loggedOutRenderManualUnread = sync.isManualUnread('alice-session');
      }
      latestProbeSync = sync;
      return null;
    };

    const ProtectedShell: React.FC<{ probe: boolean }> = ({ probe }) => {
      const auth = useAuth();
      latestAuth = auth;
      if (auth.status !== 'authenticated') {
        return probe ? React.createElement(LoggedOutProbe) : null;
      }
      return React.createElement(ListSyncConsumer);
    };

    const { rerender } = render(
      React.createElement(AuthProvider, null, React.createElement(ProtectedShell, { probe: showLoggedOutProbe }))
    );
    await flushMicrotasks();

    // Alice marks 'alice-session' as manual unread.
    act(() => {
      latestListSync!.markManualUnread('alice-session');
    });
    expect(latestListSync!.isManualUnread('alice-session')).toBe(true);
    expect(localStorage.getItem('conversation-manual-unread-ids:user:alice')).toBe(JSON.stringify(['alice-session']));
    expect(localStorage.getItem('conversation-manual-unread-ids')).toBeNull();

    // Alice logs out -> ProtectedShell unmounts ListSyncConsumer.
    await act(async () => {
      await latestAuth.logout();
    });
    await flushMicrotasks();
    expect(latestListSync).toBeNull();

    // Mount a read probe while logged out and verify snapshot was ALREADY cleared by logout before probe's effect runs.
    showLoggedOutProbe = true;
    rerender(
      React.createElement(AuthProvider, null, React.createElement(ProtectedShell, { probe: showLoggedOutProbe }))
    );
    expect(loggedOutRenderManualUnread).toBe(false);
    expect(latestProbeSync!.isManualUnread('alice-session')).toBe(false);

    // Calling markManualUnread while logged out must not pollute memory or localStorage.
    act(() => {
      latestProbeSync!.markManualUnread('logged-out-session');
    });
    expect(latestProbeSync!.isManualUnread('logged-out-session')).toBe(false);
    expect(localStorage.getItem('conversation-manual-unread-ids')).toBeNull();

    showLoggedOutProbe = false;
    rerender(
      React.createElement(AuthProvider, null, React.createElement(ProtectedShell, { probe: showLoggedOutProbe }))
    );

    // Bob logs in -> must NOT see Alice's manual unread.
    await act(async () => {
      await latestAuth.login({ username: 'bob', password: 'pw' });
    });
    await flushMicrotasks();

    expect(latestListSync!.isManualUnread('alice-session')).toBe(false);

    // Bob marks 'bob-session' as manual unread without affecting Alice's persisted state.
    act(() => {
      latestListSync!.markManualUnread('bob-session');
    });
    expect(latestListSync!.isManualUnread('bob-session')).toBe(true);
    expect(latestListSync!.isManualUnread('alice-session')).toBe(false);
    expect(localStorage.getItem('conversation-manual-unread-ids:user:bob')).toBe(JSON.stringify(['bob-session']));
    expect(localStorage.getItem('conversation-manual-unread-ids:user:alice')).toBe(JSON.stringify(['alice-session']));

    // Bob logs out and Alice logs back in -> Alice's persisted manual unread returns, Bob's does not leak.
    await act(async () => {
      await latestAuth.logout();
    });
    await flushMicrotasks();

    await act(async () => {
      await latestAuth.login({ username: 'alice', password: 'pw' });
    });
    await flushMicrotasks();

    expect(latestListSync!.isManualUnread('alice-session')).toBe(true);
    expect(latestListSync!.isManualUnread('bob-session')).toBe(false);
  });

  it('applies local generating, waiting, completionUnread, manualUnread, and deleted transitions immediately while GET is pending', () => {
    const { result } = renderHook(() => useConversationListSync());

    // Request #1 is intentionally left unresolved for the entire test.
    expect(mocks.getMetrics().activeInFlight).toBe(1);

    act(() => {
      mocks.emitResponseStream({ conversation_id: 'live-1', type: 'content', data: 'working' });
    });
    expect(result.current.isConversationGenerating('live-1')).toBe(true);

    act(() => {
      mocks.emitResponseStream({
        conversation_id: 'live-1',
        type: 'permission',
        data: { call_id: 'call-1' },
      });
    });
    expect(result.current.isConversationWaitingConfirmation('live-1')).toBe(true);

    act(() => {
      mocks.emitConfirmationRemove({ conversation_id: 'live-1', id: 'call-1' });
    });
    expect(result.current.isConversationWaitingConfirmation('live-1')).toBe(false);

    act(() => {
      mocks.emitTurnCompleted({
        session_id: 'live-1',
        turn_id: 'turn-1',
        status: 'finished',
        state: 'ai_waiting_input',
      });
    });
    expect(result.current.isConversationGenerating('live-1')).toBe(false);
    expect(result.current.hasCompletionUnread('live-1')).toBe(true);

    act(() => {
      result.current.markManualUnread('live-1');
    });
    expect(result.current.isManualUnread('live-1')).toBe(true);

    act(() => {
      mocks.emitListChanged({ conversation_id: 'live-1', action: 'deleted' });
    });
    expect(result.current.isConversationGenerating('live-1')).toBe(false);
    expect(result.current.isConversationWaitingConfirmation('live-1')).toBe(false);
    expect(result.current.hasCompletionUnread('live-1')).toBe(false);
    expect(result.current.isManualUnread('live-1')).toBe(false);
  });

  it('works cleanly outside real AuthProvider without Hook errors and issues a single request', async () => {
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});

    const { result } = renderHook(() => useConversationListSync());
    expect(mocks.getMetrics()).toEqual({ activeInFlight: 1, maxInFlight: 1, totalCalls: 1 });

    await settleAndFlush(() => {
      mocks.pendingQueue[0].resolve({ items: [makeConv('no-auth-conv', { name: 'Isolated' })] });
    });

    expect(result.current.conversations.map((c) => c.id)).toEqual(['no-auth-conv']);
    expect(getSnapshotConversationName('no-auth-conv')).toBe('Isolated');
    expect(errorSpy).not.toHaveBeenCalled();
  });

  it('keeps initial fetch single-flight across StrictMode multi-consumer and mixed Provider/no-Provider mounts', async () => {
    const alice: AuthUser = { id: 'alice', username: 'alice' };
    installMockAuthFetch(alice);

    // 1. Two consumers under the same real AuthProvider in React.StrictMode.
    const strictHarness = renderWithRealAuth({ strictMode: true, consumerCount: 2 });
    await flushMicrotasks();
    expect(mocks.getMetrics()).toEqual({ activeInFlight: 1, maxInFlight: 1, totalCalls: 1 });

    await settleAndFlush(() => {
      mocks.pendingQueue[0].resolve({ items: [makeConv('strict-1', { name: 'Strict' })] });
    });
    expect(strictHarness.getListSync()?.conversations.map((c) => c.id)).toEqual(['strict-1']);

    // Reset before testing mixed mount (one consumer outside AuthProvider + one inside AuthProvider in same batch).
    strictHarness.unmount();
    resetConversationListSyncStoreForTest();
    mocks.resetMockState();
    mocks.invokeGetUserConversations.mockClear();

    const OutsideConsumer: React.FC = () => {
      useConversationListSync();
      return null;
    };
    const InsideConsumer: React.FC = () => {
      useConversationListSync();
      return null;
    };

    const MixedGate: React.FC<{ mountConsumers: boolean }> = ({ mountConsumers }) => {
      const auth = useAuth();
      if (!mountConsumers || auth.status !== 'authenticated') {
        return null;
      }
      return React.createElement(InsideConsumer);
    };

    const MixedTree: React.FC<{ mountConsumers: boolean }> = ({ mountConsumers }) =>
      React.createElement(
        React.Fragment,
        null,
        mountConsumers ? React.createElement(OutsideConsumer) : null,
        React.createElement(AuthProvider, null, React.createElement(MixedGate, { mountConsumers }))
      );

    const mixed = render(React.createElement(MixedTree, { mountConsumers: false }));
    await flushMicrotasks();
    expect(mocks.getMetrics().totalCalls).toBe(0);

    // Mount both outside-Provider and inside-Provider consumers in the same commit batch.
    mixed.rerender(React.createElement(MixedTree, { mountConsumers: true }));
    await flushMicrotasks();

    expect(mocks.getMetrics()).toEqual({ activeInFlight: 1, maxInFlight: 1, totalCalls: 1 });
  });
});
