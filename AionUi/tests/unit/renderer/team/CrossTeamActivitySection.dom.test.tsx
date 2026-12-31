/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import React from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { CrossTeamInboxSnapshot, CrossTeamNoticeItem } from '@/common/types/team/crossTeamInbox';
import type { TTeam } from '@/common/types/team/teamTypes';

const mocks = vi.hoisted(() => ({
  isElectron: false,
  markRead: vi.fn<(p: { notice_id: string }) => Promise<CrossTeamInboxSnapshot>>(),
  desktopRefresh: vi.fn(),
  desktopMarkRead: vi.fn(),
  messageError: vi.fn(),
  translate: vi.fn<(key: string, opts?: Record<string, unknown>) => string | undefined>(),
}));

vi.mock('@/renderer/utils/platform', () => ({
  isElectronDesktop: () => mocks.isElectron,
}));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, opts?: Record<string, unknown>) => {
      const overridden = mocks.translate(key, opts);
      if (typeof overridden === 'string') return overridden;
      if (typeof opts?.defaultValue === 'string') return opts.defaultValue;
      return key;
    },
  }),
}));

vi.mock('@arco-design/web-react', async () => {
  const actual = await vi.importActual<typeof import('@arco-design/web-react')>('@arco-design/web-react');
  return {
    ...actual,
    Message: {
      error: (...args: unknown[]) => mocks.messageError(...args),
      success: vi.fn(),
      warning: vi.fn(),
      info: vi.fn(),
    },
  };
});

vi.mock('@/common', () => ({
  ipcBridge: {
    crossTeamInbox: {
      markRead: { invoke: (p: { notice_id: string }) => mocks.markRead(p) },
      desktopRefresh: { invoke: () => mocks.desktopRefresh() },
      desktopMarkRead: { invoke: (p: { notice_id: string }) => mocks.desktopMarkRead(p) },
    },
  },
}));

import CrossTeamActivitySection from '@/renderer/pages/team/activity/CrossTeamActivitySection';
import {
  resetCrossTeamInboxStoreForTest,
  setCrossTeamInboxStateForTest,
  syncCrossTeamNames,
} from '@/renderer/pages/team/hooks/useCrossTeamInboxStore';

const makeItem = (over: Partial<CrossTeamNoticeItem> = {}): CrossTeamNoticeItem => ({
  notice_id: 'n1',
  source_team_id: 'team-a',
  source_slot_id: 's1',
  target_team_id: 'team-b',
  target_slot_id: 's2',
  reason: 'exception',
  summary: '<script>alert("xss")</script> 申请特批借用构建锁 10 分钟',
  resource: 'build',
  coord_msg_id: '42',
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

describe('CrossTeamActivitySection & CrossTeamNoticeCard', () => {
  beforeEach(() => {
    resetCrossTeamInboxStoreForTest();
    mocks.isElectron = false;
    mocks.markRead.mockReset();
    mocks.desktopRefresh.mockReset();
    mocks.desktopMarkRead.mockReset();
    mocks.messageError.mockReset();
    mocks.translate.mockReset();
    syncCrossTeamNames([
      {
        id: 'team-a',
        user_id: 'u1',
        name: 'Alpha Team',
        workspace: '/tmp/a',
        workspace_mode: 'shared',
        leader_assistant_id: 'l1',
        assistants: [],
        created_at: 1,
        updated_at: 1,
      } satisfies TTeam,
    ]);
  });

  afterEach(() => {
    cleanup();
    resetCrossTeamInboxStoreForTest();
  });

  it('renders nothing when the team has no cross-team notices and inbox is fresh', () => {
    const { container } = render(<CrossTeamActivitySection teamId='team-b' />);
    expect(container.firstChild).toBeNull();
  });

  it('removes the read failure card and badge together when the same revision expires', () => {
    const publish = (stateSeq: number, snapshot: CrossTeamInboxSnapshot) =>
      setCrossTeamInboxStateForTest({
        userKey: 'local',
        stateSeq,
        snapshot,
        stale: false,
        errorCode: null,
        lastSuccessAt: 1797942820000 + stateSeq * 15000,
        lastErrorAt: null,
        hasLoadedOnce: true,
      });
    publish(1, {
      revision: 1,
      counts: { 'team-b': { unread: 0, pending: 0, failed: 1 } },
      items: [makeItem({ status: 'failed', read_at: 1797942820000 })],
    });
    const { container } = render(<CrossTeamActivitySection teamId='team-b' />);
    expect(screen.getByTestId('cross-team-notice-card')).toBeInTheDocument();
    expect(screen.getByTestId('cross-team-section-failed-count')).toHaveTextContent('1 failed');

    act(() => publish(2, { revision: 1, counts: {}, items: [] }));
    expect(screen.queryByTestId('cross-team-notice-card')).not.toBeInTheDocument();
    expect(screen.queryByTestId('cross-team-section-failed-count')).not.toBeInTheDocument();
    expect(container.firstChild).toBeNull();
  });

  it('renders directly expanded with persisted/status/error_code/execution_error/counts and escapes summary as plain text', () => {
    const items: CrossTeamNoticeItem[] = [
      makeItem({ notice_id: 'n1', status: 'queued_dormant', read_at: null }),
      makeItem({
        notice_id: 'n2',
        status: 'woken',
        started_at: 1797942810000,
        read_at: 1797942820000,
        execution_error: 'downstream tool timed out',
      }),
      makeItem({
        notice_id: 'n3',
        reason: 'urgent',
        status: 'failed',
        error_code: 'LEAD_CHANGED',
        read_at: null,
      }),
    ];

    setCrossTeamInboxStateForTest({
      userKey: 'local',
      stateSeq: 1,
      snapshot: {
        revision: 3,
        counts: { 'team-b': { unread: 2, pending: 1, failed: 1 } },
        items,
      },
      stale: false,
      errorCode: null,
      lastSuccessAt: 1797942830000,
      lastErrorAt: null,
      hasLoadedOnce: true,
    });

    render(<CrossTeamActivitySection teamId='team-b' />);

    // Directly visible (expanded by default) without any click
    expect(screen.getByTestId('cross-team-activity-section')).toHaveAttribute('data-expanded', 'true');
    expect(screen.getByTestId('cross-team-section-unread-count')).toHaveTextContent('2 unread');
    expect(screen.getByTestId('cross-team-section-pending-count')).toHaveTextContent('1 pending');
    expect(screen.getByTestId('cross-team-section-failed-count')).toHaveTextContent('1 failed');

    const cards = screen.getAllByTestId('cross-team-notice-card');
    expect(cards).toHaveLength(3);

    // Card 1: [cross-team], persisted, queued_dormant, source team resolved, plain-text escaped summary
    expect(within(cards[0]).getByTestId('cross-team-origin-tag')).toHaveTextContent('[cross-team]');
    expect(within(cards[0]).getByTestId('cross-team-persisted-tag')).toBeInTheDocument();
    expect(within(cards[0]).getByTestId('cross-team-status-tag')).toHaveAttribute('data-status', 'queued_dormant');
    expect(within(cards[0]).getByTestId('cross-team-source-team')).toHaveTextContent('Alpha Team');
    expect(within(cards[0]).getByTestId('cross-team-summary').textContent).toContain('<script>alert("xss")</script>');
    expect(cards[0].querySelector('script')).toBeNull();
    expect(within(cards[0]).getByTestId('cross-team-mark-read-n1')).toBeInTheDocument();

    // Card 2: woken status preserved alongside execution_error; already read has no mark-read button
    expect(within(cards[1]).getByTestId('cross-team-status-tag')).toHaveAttribute('data-status', 'woken');
    expect(within(cards[1]).getByTestId('cross-team-execution-error')).toHaveTextContent('downstream tool timed out');
    expect(within(cards[1]).getByTestId('cross-team-started-at')).toBeInTheDocument();
    expect(within(cards[1]).getByTestId('cross-team-read-at')).toBeInTheDocument();
    expect(within(cards[1]).queryByTestId('cross-team-mark-read-n2')).not.toBeInTheDocument();

    // Card 3: failed with error_code
    expect(within(cards[2]).getByTestId('cross-team-status-tag')).toHaveAttribute('data-status', 'failed');
    expect(within(cards[2]).getByTestId('cross-team-error-code')).toHaveAttribute('data-error-code', 'LEAD_CHANGED');
  });

  it('calls explicit markRead only on button click and updates read state from snapshot', async () => {
    const unreadItem = makeItem({ notice_id: 'n1', status: 'queued_busy', read_at: null });
    const readItem = makeItem({ notice_id: 'n1', status: 'queued_busy', read_at: 1797942900000, revision: 2 });

    setCrossTeamInboxStateForTest({
      userKey: 'local',
      stateSeq: 1,
      snapshot: {
        revision: 1,
        counts: { 'team-b': { unread: 1, pending: 1, failed: 0 } },
        items: [unreadItem],
      },
      stale: false,
      errorCode: null,
      lastSuccessAt: 1000,
      lastErrorAt: null,
      hasLoadedOnce: true,
    });

    mocks.markRead.mockResolvedValueOnce({
      revision: 2,
      counts: { 'team-b': { unread: 0, pending: 1, failed: 0 } },
      items: [readItem],
    });

    render(<CrossTeamActivitySection teamId='team-b' />);

    // Viewing the card alone must NOT trigger markRead
    expect(mocks.markRead).not.toHaveBeenCalled();

    fireEvent.click(screen.getByTestId('cross-team-mark-read-n1'));

    await waitFor(() => {
      expect(mocks.markRead).toHaveBeenCalledWith({ notice_id: 'n1' });
      expect(screen.queryByTestId('cross-team-mark-read-n1')).not.toBeInTheDocument();
    });
    expect(screen.queryByTestId('cross-team-section-unread-count')).not.toBeInTheDocument();
    expect(screen.getByTestId('cross-team-section-pending-count')).toHaveTextContent('1 pending');
  });

  it('preserves cached cards, displays stale warning banner on failure, and retries when clicked', async () => {
    mocks.isElectron = true;
    mocks.desktopRefresh.mockResolvedValue({
      userKey: 'local',
      stateSeq: 3,
      snapshot: {
        revision: 1,
        counts: { 'team-b': { unread: 1, pending: 1, failed: 0 } },
        items: [makeItem()],
      },
      stale: false,
      errorCode: null,
      lastSuccessAt: 2000,
      lastErrorAt: 1500,
      hasLoadedOnce: true,
    });

    setCrossTeamInboxStateForTest({
      userKey: 'local',
      stateSeq: 2,
      snapshot: {
        revision: 1,
        counts: { 'team-b': { unread: 1, pending: 1, failed: 0 } },
        items: [makeItem()],
      },
      stale: true,
      errorCode: 'STORE_UNAVAILABLE',
      lastSuccessAt: 1000,
      lastErrorAt: 1500,
      hasLoadedOnce: true,
    });

    render(<CrossTeamActivitySection teamId='team-b' />);

    expect(screen.getByTestId('cross-team-activity-section')).toHaveAttribute('data-stale', 'true');
    expect(screen.getByTestId('cross-team-stale-banner')).toHaveTextContent('STORE_UNAVAILABLE');
    // Cached notice card remains visible
    expect(screen.getByTestId('cross-team-notice-card')).toBeInTheDocument();

    fireEvent.click(screen.getByTestId('cross-team-retry-btn'));
    await waitFor(() => {
      expect(mocks.desktopRefresh).toHaveBeenCalledTimes(1);
      expect(screen.getByTestId('cross-team-activity-section')).toHaveAttribute('data-stale', 'false');
    });
  });

  it('renders localized reason labels, semantic tag colors, and falls back for unknown reasons', () => {
    mocks.translate.mockImplementation((key: string) => {
      if (key === 'team.crossTeam.reason.handoff') return '协作交棒';
      return undefined;
    });

    const items: CrossTeamNoticeItem[] = [
      makeItem({ notice_id: 'n-urgent', reason: 'urgent' }),
      makeItem({ notice_id: 'n-exception', reason: 'exception' }),
      makeItem({ notice_id: 'n-handoff', reason: 'handoff' }),
      makeItem({ notice_id: 'n-unknown', reason: 'custom_signal' }),
      makeItem({ notice_id: 'n-proto', reason: 'toString' }),
    ];

    setCrossTeamInboxStateForTest({
      userKey: 'local',
      stateSeq: 1,
      snapshot: {
        revision: 1,
        counts: { 'team-b': { unread: 5, pending: 5, failed: 0 } },
        items,
      },
      stale: false,
      errorCode: null,
      lastSuccessAt: 1797942830000,
      lastErrorAt: null,
      hasLoadedOnce: true,
    });

    render(<CrossTeamActivitySection teamId='team-b' />);

    const cards = screen.getAllByTestId('cross-team-notice-card');
    expect(cards).toHaveLength(5);

    const urgentTag = within(cards[0]).getByTestId('cross-team-reason-tag');
    expect(urgentTag).toHaveAttribute('data-reason', 'urgent');
    expect(urgentTag).toHaveTextContent('Urgent');
    expect(urgentTag).toHaveClass('arco-tag-orangered');

    const exceptionTag = within(cards[1]).getByTestId('cross-team-reason-tag');
    expect(exceptionTag).toHaveAttribute('data-reason', 'exception');
    expect(exceptionTag).toHaveTextContent('Exception');
    expect(exceptionTag).toHaveClass('arco-tag-purple');

    const handoffTag = within(cards[2]).getByTestId('cross-team-reason-tag');
    expect(handoffTag).toHaveAttribute('data-reason', 'handoff');
    expect(handoffTag).toHaveTextContent('协作交棒');
    expect(handoffTag).toHaveClass('arco-tag-cyan');
    expect(mocks.translate).toHaveBeenCalledWith('team.crossTeam.reason.handoff', { defaultValue: 'Handoff' });

    const unknownTag = within(cards[3]).getByTestId('cross-team-reason-tag');
    expect(unknownTag).toHaveAttribute('data-reason', 'custom_signal');
    expect(unknownTag).toHaveTextContent('custom_signal');
    expect(unknownTag).toHaveClass('arco-tag-purple');

    const protoTag = within(cards[4]).getByTestId('cross-team-reason-tag');
    expect(protoTag).toHaveAttribute('data-reason', 'toString');
    expect(protoTag).toHaveTextContent('toString');
    expect(protoTag).toHaveClass('arco-tag-purple');
  });
});
