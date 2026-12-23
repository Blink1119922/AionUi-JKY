/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import React from 'react';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { CrossTeamInboxSnapshot, CrossTeamNoticeItem } from '@/common/types/team/crossTeamInbox';
import type { ITeamRunEvent } from '@/common/types/team/teamTypes';

const mocks = vi.hoisted(() => {
  const clickedHandlers: Array<(payload: { conversation_id?: string; team_id?: string }) => void> = [];
  const runCompletedHandlers: Array<(event: ITeamRunEvent) => void> = [];
  const reconnectedHandlers: Array<() => void> = [];
  return {
    getSnapshot: vi.fn<() => Promise<CrossTeamInboxSnapshot>>(),
    markRead: vi.fn<(p: { notice_id: string }) => Promise<CrossTeamInboxSnapshot>>(),
    getRunState: vi.fn(async () => ({ session_generation: 1, active_run: null, slot_work: [] })),
    notificationShow: vi.fn(async () => undefined),
    clickedHandlers,
    runCompletedHandlers,
    reconnectedHandlers,
  };
});

vi.mock('@/renderer/utils/platform', () => ({
  isElectronDesktop: () => false,
}));

vi.mock('@/renderer/hooks/context/AuthContext', () => ({
  useAuth: () => ({ user: { id: 'user-1', username: 'owner' }, status: 'authenticated' }),
}));

vi.mock('@/common/config/configService', () => ({
  configService: {
    get: () => true,
  },
}));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (_key: string, opts?: { defaultValue?: string }) => opts?.defaultValue ?? _key,
  }),
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    notification: {
      show: { invoke: (...args: unknown[]) => mocks.notificationShow(...args) },
      clicked: {
        on: (cb: (payload: { conversation_id?: string; team_id?: string }) => void) => {
          mocks.clickedHandlers.push(cb);
          return () => {
            const idx = mocks.clickedHandlers.indexOf(cb);
            if (idx >= 0) mocks.clickedHandlers.splice(idx, 1);
          };
        },
      },
    },
    crossTeamInbox: {
      getSnapshot: { invoke: () => mocks.getSnapshot() },
      markRead: { invoke: (p: { notice_id: string }) => mocks.markRead(p) },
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
      get: { invoke: vi.fn(async () => ({ id: 'team-b', name: 'Beta Team', assistants: [] })) },
      getRunState: { invoke: () => mocks.getRunState() },
      runAccepted: { on: () => () => {} },
      runStarted: { on: () => () => {} },
      runUpdated: { on: () => () => {} },
      runCompleted: {
        on: (cb: (event: ITeamRunEvent) => void) => {
          mocks.runCompletedHandlers.push(cb);
          return () => {
            const idx = mocks.runCompletedHandlers.indexOf(cb);
            if (idx >= 0) mocks.runCompletedHandlers.splice(idx, 1);
          };
        },
      },
      runCancelled: { on: () => () => {} },
      runFailed: { on: () => () => {} },
      slotWorkChanged: { on: () => () => {} },
      childTurnCompleted: { on: () => () => {} },
      childTurnCancelled: { on: () => () => {} },
      created: { on: () => () => {} },
      renamed: { on: () => () => {} },
      removed: { on: () => () => {} },
      agentSpawned: { on: () => () => {} },
    },
  },
}));

import { useNotificationClick } from '@/renderer/hooks/system/notification/useNotificationClick';
import CrossTeamActivitySection from '@/renderer/pages/team/activity/CrossTeamActivitySection';
import {
  markCrossTeamNoticeReadAction,
  resetCrossTeamInboxStoreForTest,
  useCrossTeamInbox,
  useCrossTeamInboxSync,
} from '@/renderer/pages/team/hooks/useCrossTeamInboxStore';
import {
  markAllTeamCompletionsViewedAction,
  resetTeamCompletionStoreForTest,
  useTeamCompletionSync,
  useTeamCompletionUnread,
} from '@/renderer/pages/team/hooks/useTeamCompletionStore';

const makeNotice = (over: Partial<CrossTeamNoticeItem> = {}): CrossTeamNoticeItem => ({
  notice_id: 'n-coexist-1',
  source_team_id: 'team-a',
  source_slot_id: 's1',
  target_team_id: 'team-b',
  target_slot_id: 's2',
  reason: 'urgent',
  summary: 'Need urgent build lock approval',
  resource: 'build',
  coord_msg_id: '88',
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

const CoexistenceHarness: React.FC = () => {
  useNotificationClick();
  useTeamCompletionSync();
  useCrossTeamInboxSync();
  const { unreadByTeam } = useTeamCompletionUnread();
  const { snapshot } = useCrossTeamInbox();
  const teamBCounts = snapshot?.counts['team-b'] ?? { unread: 0, pending: 0, failed: 0 };

  return (
    <div>
      <div data-testid='probe-035'>{unreadByTeam['team-b']?.outcome ?? 'none'}</div>
      <div data-testid='probe-033-unread'>{String(teamBCounts.unread)}</div>
      <div data-testid='probe-033-pending'>{String(teamBCounts.pending)}</div>
      <Routes>
        <Route path='/guid' element={<div data-testid='route-guid'>Guid</div>} />
        <Route
          path='/team/:id'
          element={
            <div data-testid='route-team-b'>
              <CrossTeamActivitySection teamId='team-b' />
            </div>
          }
        />
      </Routes>
    </div>
  );
};

describe('033 cross-team & 035 completion coexistence', () => {
  beforeEach(() => {
    localStorage.clear();
    resetTeamCompletionStoreForTest();
    resetCrossTeamInboxStoreForTest();
    mocks.getSnapshot.mockReset();
    mocks.markRead.mockReset();
    mocks.getRunState.mockClear();
    mocks.clickedHandlers.length = 0;
    mocks.runCompletedHandlers.length = 0;
    mocks.reconnectedHandlers.length = 0;
  });

  afterEach(() => {
    cleanup();
    resetTeamCompletionStoreForTest();
    resetCrossTeamInboxStoreForTest();
  });

  it('Order A (completion first, then cross-team): both stay lit across reconnect; clicking notification opens /team/<id> with activity card directly visible, clears 035 only, and leaves 033 unread until explicit mark-read', async () => {
    const initialSnap = makeSnap(1, [makeNotice()]);
    mocks.getSnapshot.mockResolvedValue(initialSnap);
    mocks.markRead.mockResolvedValue(makeSnap(2, [makeNotice({ read_at: 1797942999000, revision: 2 })]));

    render(
      <MemoryRouter initialEntries={['/guid']}>
        <CoexistenceHarness />
      </MemoryRouter>
    );

    // 1. 035 completion happens while user is on /guid
    act(() => {
      mocks.runCompletedHandlers.forEach((cb) =>
        cb({
          team_id: 'team-b',
          team_run_id: 'run-1',
          status: 'completed',
        })
      );
    });

    // 2. Both 035 and 033 are lit simultaneously
    await waitFor(() => {
      expect(screen.getByTestId('probe-035')).toHaveTextContent('completed');
      expect(screen.getByTestId('probe-033-unread')).toHaveTextContent('1');
      expect(screen.getByTestId('probe-033-pending')).toHaveTextContent('1');
    });

    // 3. Reconnect keeps both 035 and 033 lit simultaneously
    act(() => {
      mocks.reconnectedHandlers.forEach((cb) => cb());
    });
    await waitFor(() => {
      expect(screen.getByTestId('probe-035')).toHaveTextContent('completed');
      expect(screen.getByTestId('probe-033-unread')).toHaveTextContent('1');
    });

    // 4. Clicking notification navigates to /team/team-b -> clears 035 ONLY, activity card is directly visible, 033 NOT marked read
    act(() => {
      mocks.clickedHandlers.forEach((cb) => cb({ team_id: 'team-b' }));
    });

    await waitFor(() => {
      expect(screen.getByTestId('route-team-b')).toBeInTheDocument();
      expect(screen.getByTestId('cross-team-activity-section')).toHaveAttribute('data-expanded', 'true');
      expect(screen.getByTestId('cross-team-notice-card')).toBeInTheDocument();
    });
    expect(screen.getByTestId('probe-035')).toHaveTextContent('none');
    expect(screen.getByTestId('probe-033-unread')).toHaveTextContent('1');
    expect(mocks.markRead).not.toHaveBeenCalled();

    // 5. Explicit click on "Mark as read" clears 033 unread only
    fireEvent.click(screen.getByTestId('cross-team-mark-read-n-coexist-1'));
    await waitFor(() => {
      expect(mocks.markRead).toHaveBeenCalledWith({ notice_id: 'n-coexist-1' });
      expect(screen.getByTestId('probe-033-unread')).toHaveTextContent('0');
    });
  });

  it('Order B (mark 033 read first, then 035 completes; and markAllViewed never clears 033): both clear strictly independently', async () => {
    mocks.getSnapshot.mockResolvedValue(makeSnap(1, [makeNotice()]));
    mocks.markRead.mockResolvedValue(
      makeSnap(2, [makeNotice({ status: 'woken', started_at: 1797942850000, read_at: 1797942900000, revision: 2 })])
    );

    render(
      <MemoryRouter initialEntries={['/guid']}>
        <CoexistenceHarness />
      </MemoryRouter>
    );

    await waitFor(() => {
      expect(screen.getByTestId('probe-033-unread')).toHaveTextContent('1');
    });

    // Marking all 035 viewed does NOT clear 033
    act(() => {
      markAllTeamCompletionsViewedAction();
    });
    expect(screen.getByTestId('probe-033-unread')).toHaveTextContent('1');
    expect(mocks.markRead).not.toHaveBeenCalled();

    // Mark 033 read first -> 033 unread clears while 035 is unaffected
    await act(async () => {
      await markCrossTeamNoticeReadAction('n-coexist-1');
    });
    expect(screen.getByTestId('probe-033-unread')).toHaveTextContent('0');
    expect(screen.getByTestId('probe-035')).toHaveTextContent('none');

    // Then 035 completes -> 035 lights up independently
    act(() => {
      mocks.runCompletedHandlers.forEach((cb) =>
        cb({
          team_id: 'team-b',
          team_run_id: 'run-2',
          status: 'completed',
        })
      );
    });
    expect(screen.getByTestId('probe-035')).toHaveTextContent('completed');

    // Reverse check: if another 033 notice is marked read while 035 is lit, 035 stays lit!
    mocks.markRead.mockResolvedValueOnce(
      makeSnap(3, [makeNotice({ notice_id: 'n-coexist-2', read_at: 1797942999000, revision: 3 })])
    );
    await act(async () => {
      await markCrossTeamNoticeReadAction('n-coexist-2');
    });
    expect(screen.getByTestId('probe-035')).toHaveTextContent('completed');
  });
});
