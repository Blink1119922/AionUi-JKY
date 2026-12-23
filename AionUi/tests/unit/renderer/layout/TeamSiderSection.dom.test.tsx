import userEvent from '@testing-library/user-event';
import { cleanup, fireEvent, waitFor, render, screen, within } from '@testing-library/react';
import React from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { TTeam } from '@/common/types/team/teamTypes';
import type { CrossTeamInboxState } from '@/common/types/team/crossTeamInbox';
import TeamSiderSection from '@/renderer/components/layout/Sider/TeamSiderSection';

const fixtures = vi.hoisted(() => ({
  runningTeamIds: new Set(['running-team']),
  teamBadgeCounts: new Map<string, number>(),
  unreadByTeam: {} as Record<
    string,
    { outcome: 'completed' | 'failed' | 'cancelled'; runId: string; completedAt: number }
  >,
  markTeamViewed: vi.fn(),
  markAllViewed: vi.fn(),
  crossTeamState: {
    userKey: 'local',
    stateSeq: 0,
    snapshot: null,
    stale: false,
    errorCode: null,
    lastSuccessAt: null,
    lastErrorAt: null,
    hasLoadedOnce: false,
  } as CrossTeamInboxState,
  crossTeamRefresh: vi.fn(),
  crossTeamMarkRead: vi.fn(),
  refreshTeams: vi.fn(),
  removeTeam: vi.fn(),
  navigate: vi.fn(),
  globalMutate: vi.fn(),
}));

const teams: TTeam[] = [
  {
    id: 'running-team',
    user_id: 'user-1',
    name: 'Running team',
    workspace: '/tmp/running',
    workspace_mode: 'shared',
    leader_assistant_id: 'running-lead',
    assistants: [],
    created_at: 1,
    updated_at: 1,
  },
  {
    id: 'idle-team',
    user_id: 'user-1',
    name: 'Idle team',
    workspace: '/tmp/idle',
    workspace_mode: 'shared',
    leader_assistant_id: 'idle-lead',
    assistants: [],
    created_at: 1,
    updated_at: 1,
  },
];

vi.mock('@renderer/pages/team/hooks/useTeamList', () => ({
  useTeamList: () => ({
    teams,
    mutate: fixtures.refreshTeams,
    removeTeam: fixtures.removeTeam,
  }),
}));

vi.mock('@renderer/pages/team/hooks/useSiderTeamBadges', () => ({
  useSiderTeamBadges: () => fixtures.teamBadgeCounts,
}));

vi.mock('@renderer/components/layout/Sider/useSiderTeamRunning', () => ({
  useSiderTeamRunning: () => (team_id: string) => fixtures.runningTeamIds.has(team_id),
}));

vi.mock('@renderer/pages/team/hooks/useTeamCompletionStore', () => ({
  useTeamCompletionUnread: () => ({
    unreadByTeam: fixtures.unreadByTeam,
    markTeamViewed: fixtures.markTeamViewed,
    markAllViewed: fixtures.markAllViewed,
  }),
}));

vi.mock('@renderer/pages/team/hooks/useCrossTeamInboxStore', () => ({
  useCrossTeamInbox: () => ({
    state: fixtures.crossTeamState,
    snapshot: fixtures.crossTeamState.snapshot,
    stale: fixtures.crossTeamState.stale,
    errorCode: fixtures.crossTeamState.errorCode,
    lastSuccessAt: fixtures.crossTeamState.lastSuccessAt,
    hasLoadedOnce: fixtures.crossTeamState.hasLoadedOnce,
    markingNoticeIds: new Set<string>(),
    teamNames: new Map<string, string>(),
    refresh: fixtures.crossTeamRefresh,
    markRead: fixtures.crossTeamMarkRead,
  }),
}));

vi.mock('@renderer/components/layout/Sider/SiderItem', async () => {
  const ReactModule = await vi.importActual<typeof import('react')>('react');
  return {
    default: ({
      icon,
      name,
      pinned,
      leadingStatus,
      trailingBadge,
      menuItems,
      onMenuAction,
      onClick,
    }: {
      menuItems: { key: string; label: string }[];
      onMenuAction: (key: string) => void;
      onClick?: () => void;
      icon: React.ReactNode;
      name: string;
      pinned?: boolean;
      leadingStatus?: React.ReactNode;
      trailingBadge?: React.ReactNode;
    }) =>
      ReactModule.createElement(
        'div',
        {
          'data-testid': `sider-item-${name}`,
          'data-pinned': String(Boolean(pinned)),
          'data-has-leading-status': String(leadingStatus !== undefined),
          onClick,
        },
        leadingStatus !== undefined
          ? ReactModule.createElement('span', { 'data-testid': `mock-leading-status-${name}` }, leadingStatus)
          : null,
        icon,
        trailingBadge
          ? ReactModule.createElement('span', { 'data-testid': `mock-trailing-badge-${name}` }, trailingBadge)
          : null,
        ...menuItems.map((item) =>
          ReactModule.createElement('button', { key: item.key, onClick: () => onMenuAction(item.key) }, item.label)
        )
      ),
  };
});

vi.mock('@renderer/pages/team/components/TeamCreateModal', () => ({ default: () => null }));
vi.mock('@renderer/utils/ui/siderTooltip', () => ({ cleanupSiderTooltips: vi.fn() }));
vi.mock('@renderer/utils/ui/focus', () => ({ blurActiveElement: vi.fn() }));
vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock('react-router-dom', () => ({ useNavigate: () => fixtures.navigate }));
vi.mock('swr', () => ({ useSWRConfig: () => ({ mutate: fixtures.globalMutate }) }));
vi.mock('@/common', () => ({
  ipcBridge: {
    team: {
      renameTeam: { invoke: vi.fn() },
    },
  },
}));

vi.mock('@arco-design/web-react', async () => {
  const ReactModule = await vi.importActual<typeof import('react')>('react');
  const Modal = ({ children }: { children?: React.ReactNode }) => ReactModule.createElement('div', null, children);
  Modal.confirm = vi.fn();

  return {
    Button: (await vi.importActual<typeof import('@arco-design/web-react')>('@arco-design/web-react')).Button,
    Input: () => null,
    Message: { success: vi.fn(), error: vi.fn() },
    Modal,
    Spin: ({ size }: { size?: number }) =>
      ReactModule.createElement('span', { 'data-testid': 'spin', 'data-size': String(size) }),
    Tooltip: ({ children }: { children?: React.ReactNode }) =>
      ReactModule.createElement(ReactModule.Fragment, null, children),
  };
});

vi.mock('@icon-park/react', async () => {
  const ReactModule = await vi.importActual<typeof import('react')>('react');
  const icon = (name: string) =>
    function MockIcon(props: Record<string, unknown>) {
      return ReactModule.createElement('span', { ...props, 'data-mock-icon': name });
    };

  return {
    CheckOne: icon('CheckOne'),
    Link: icon('Link'),
    FolderClose: icon('FolderClose'),
    EditOne: icon('EditOne'),
    Peoples: icon('Peoples'),
    Plus: icon('Plus'),
    Pushpin: icon('Pushpin'),
    Right: icon('Right'),
  };
});

const renderSection = (collapsed: boolean) =>
  render(<TeamSiderSection collapsed={collapsed} pathname='/guid' siderTooltipProps={{}} />);

vi.mock('@renderer/utils/ui/clipboard', () => ({ copyText: vi.fn() }));
vi.mock('@renderer/utils/platform', () => ({ isElectronDesktop: () => true }));
describe('TeamSiderSection running state', () => {
  beforeEach(() => {
    localStorage.clear();
    fixtures.runningTeamIds.clear();
    fixtures.runningTeamIds.add('running-team');
    fixtures.teamBadgeCounts.clear();
    fixtures.unreadByTeam = {};
    fixtures.markTeamViewed.mockClear();
    fixtures.markAllViewed.mockClear();
    fixtures.crossTeamRefresh.mockClear();
    fixtures.crossTeamMarkRead.mockClear();
    fixtures.crossTeamState = {
      userKey: 'local',
      stateSeq: 0,
      snapshot: null,
      stale: false,
      errorCode: null,
      lastSuccessAt: null,
      lastErrorAt: null,
      hasLoadedOnce: false,
    };
    localStorage.setItem('team-pinned-ids', JSON.stringify(['running-team', 'idle-team']));
  });

  afterEach(() => {
    cleanup();
    vi.clearAllMocks();
  });

  it('copies only the selected team and reports success and failure', async () => {
    const { copyText } = await import('@renderer/utils/ui/clipboard');
    const { Message } = await import('@arco-design/web-react');
    localStorage.setItem('team-section-expanded', 'true');
    renderSection(false);
    const copy = within(screen.getByTestId('sider-item-Idle team')).getByText('common.copyDeepLink');
    fireEvent.click(copy);
    expect(copyText).toHaveBeenCalledWith('aionui://navigate?route=%2Fteam%2Fidle-team');
    await waitFor(() => expect(Message.success).toHaveBeenCalledWith('common.copySuccess'));
    vi.mocked(copyText).mockRejectedValueOnce(new Error('denied'));
    fireEvent.click(copy);
    await waitFor(() => expect(Message.error).toHaveBeenCalledWith('common.copyFailed'));
  });
  it('shows a spinner for a running team in the expanded section', () => {
    localStorage.setItem('team-section-expanded', 'true');
    renderSection(false);

    const spinnerSlot = screen.getByTestId('team-spinner-running-team');
    expect(within(spinnerSlot).getByTestId('spin')).toHaveAttribute('data-size', '16');
    expect(screen.queryByTestId('team-icon-running-team')).not.toBeInTheDocument();
    expect(screen.getByTestId('sider-item-Running team')).toHaveAttribute('data-pinned', 'false');
  });

  it('keeps the regular team icon for an idle team in the expanded section', () => {
    localStorage.setItem('team-section-expanded', 'true');
    renderSection(false);

    expect(screen.getByTestId('team-icon-idle-team')).toHaveAttribute('data-mock-icon', 'Peoples');
    expect(screen.queryByTestId('team-spinner-idle-team')).not.toBeInTheDocument();
    expect(screen.getByTestId('sider-item-Idle team')).toHaveAttribute('data-pinned', 'true');
  });

  it('keeps an unpinned idle team unpinned', () => {
    localStorage.setItem('team-section-expanded', 'true');
    localStorage.setItem('team-pinned-ids', JSON.stringify(['running-team']));
    renderSection(false);

    expect(screen.getByTestId('sider-item-Idle team')).toHaveAttribute('data-pinned', 'false');
  });

  it('shows a spinner for a running team in collapsed mode', () => {
    fixtures.teamBadgeCounts.set('running-team', 2);
    renderSection(true);

    const spinnerSlot = screen.getByTestId('collapsed-team-spinner-running-team');
    expect(within(spinnerSlot).getByTestId('spin')).toHaveAttribute('data-size', '16');
    expect(screen.queryByTestId('collapsed-team-icon-running-team')).not.toBeInTheDocument();
    expect(screen.getByText('2')).toBeInTheDocument();
  });

  it('keeps the regular team icon for an idle team in collapsed mode', () => {
    renderSection(true);

    expect(screen.getByTestId('collapsed-team-icon-idle-team')).toHaveAttribute('data-mock-icon', 'Peoples');
    expect(screen.queryByTestId('collapsed-team-spinner-idle-team')).not.toBeInTheDocument();
  });

  it('shows distinct left-side unviewed completion indicators, omits header summary count, and keeps mark-all-viewed button in expanded mode', () => {
    localStorage.setItem('team-section-expanded', 'true');
    fixtures.runningTeamIds.clear();
    fixtures.teamBadgeCounts.set('idle-team', 3);
    fixtures.unreadByTeam = {
      'running-team': { outcome: 'completed', runId: 'r1', completedAt: 1 },
      'idle-team': { outcome: 'failed', runId: 'r2', completedAt: 2 },
    };
    renderSection(false);

    // 2A: no header summary counts; keep mark-all-viewed button
    expect(screen.queryByTestId('team-section-unread-count')).not.toBeInTheDocument();
    expect(screen.queryByTestId('team-section-cross-team-count')).not.toBeInTheDocument();

    // 1A + 3A: left-side completion dots rendered through leadingStatus slot with valid classes
    const completedDot = screen.getByTestId('team-unread-indicator-running-team');
    expect(completedDot).toHaveAttribute('data-outcome', 'completed');
    expect(completedDot).toHaveClass('bg-#2C7FFF', 'shadow-[0_0_0_2px_rgba(44,127,255,0.18)]');
    expect(
      within(screen.getByTestId('mock-leading-status-Running team')).getByTestId('team-unread-indicator-running-team')
    ).toBe(completedDot);
    expect(
      completedDot.compareDocumentPosition(screen.getByTestId('team-icon-running-team')) &
        Node.DOCUMENT_POSITION_FOLLOWING
    ).toBeTruthy();

    const failedDot = screen.getByTestId('team-unread-indicator-idle-team');
    expect(failedDot).toHaveAttribute('data-outcome', 'failed');
    expect(failedDot).toHaveClass('bg-danger-6', 'rotate-45');
    expect(
      within(screen.getByTestId('mock-leading-status-Idle team')).getByTestId('team-unread-indicator-idle-team')
    ).toBe(failedDot);

    // Pending confirmation badge sits in trailingBadge without occluding the left indicator
    const trailingIdle = screen.getByTestId('mock-trailing-badge-Idle team');
    expect(within(trailingIdle).getByText('3')).toHaveClass('bg-danger-6');

    // Clicking a team clears only that team
    fireEvent.click(screen.getByTestId('sider-item-Idle team'));
    expect(fixtures.markTeamViewed).toHaveBeenCalledWith('idle-team');

    // Clicking mark-all-viewed clears all without toggling section collapse
    fireEvent.click(screen.getByTestId('team-mark-all-viewed-btn'));
    expect(fixtures.markAllViewed).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId('sider-item-Idle team')).toBeInTheDocument();
  });

  it('uses a focusable Arco button for keyboard mark-all without collapsing', async () => {
    localStorage.setItem('team-section-expanded', 'true');
    fixtures.unreadByTeam = { 'idle-team': { outcome: 'completed', runId: 'r', completedAt: 1 } };
    renderSection(false);
    const button = screen.getByRole('button', { name: 'team.sider.markAllViewed' });
    expect(button).toHaveClass('arco-btn');
    expect(button).toHaveAttribute('title', 'team.sider.markAllViewed');
    button.focus();
    await userEvent.setup().keyboard('{Enter} ');
    expect(fixtures.markAllViewed).toHaveBeenCalledTimes(2);
    expect(screen.getByTestId('sider-item-Idle team')).toBeInTheDocument();
  });

  it('shows bottom-left unread indicator in collapsed mode alongside pending badge and hides it while running', () => {
    fixtures.teamBadgeCounts.set('idle-team', 5);
    fixtures.unreadByTeam = {
      'running-team': { outcome: 'completed', runId: 'r1', completedAt: 1 },
      'idle-team': { outcome: 'cancelled', runId: 'r2', completedAt: 2 },
    };
    renderSection(true);

    // Running team hides unread indicator and shows spinner instead
    expect(screen.getByTestId('collapsed-team-spinner-running-team')).toBeInTheDocument();
    expect(screen.queryByTestId('collapsed-team-unread-running-team')).not.toBeInTheDocument();

    // Idle team shows cancelled unread indicator at bottom-left AND pending confirmation count together
    const collapsedUnread = screen.getByTestId('collapsed-team-unread-idle-team');
    expect(collapsedUnread).toHaveAttribute('data-outcome', 'cancelled');
    expect(collapsedUnread).toHaveClass('bottom-4px', 'start-4px', 'border-warning-6');
    expect(collapsedUnread).not.toHaveClass('end-5px');
    expect(screen.getByText('5')).toBeInTheDocument();
  });

  it('still shows mark-all-viewed (without header summary counts) when the team section list is collapsed', () => {
    localStorage.setItem('team-section-expanded', 'false');
    fixtures.runningTeamIds.clear();
    fixtures.unreadByTeam = {
      'idle-team': { outcome: 'completed', runId: 'r1', completedAt: 1 },
    };
    renderSection(false);

    expect(screen.queryByTestId('sider-item-Idle team')).not.toBeInTheDocument();
    expect(screen.queryByTestId('team-section-unread-count')).not.toBeInTheDocument();
    expect(screen.queryByTestId('team-section-cross-team-count')).not.toBeInTheDocument();
    fireEvent.click(screen.getByTestId('team-mark-all-viewed-btn'));
    expect(fixtures.markAllViewed).toHaveBeenCalledTimes(1);
  });

  it('shows 033 cross-team badges in trailing slot alongside left 035 completion dot and pending confirmations in expanded mode and clears them separately', () => {
    localStorage.setItem('team-section-expanded', 'true');
    fixtures.runningTeamIds.clear();
    fixtures.runningTeamIds.add('running-team');
    fixtures.teamBadgeCounts.set('idle-team', 3);
    fixtures.unreadByTeam = {
      'idle-team': { outcome: 'completed', runId: 'r1', completedAt: 1 },
    };
    fixtures.crossTeamState = {
      userKey: 'local',
      stateSeq: 1,
      snapshot: {
        revision: 2,
        counts: {
          'running-team': { unread: 1, pending: 1, failed: 0 },
          'idle-team': { unread: 2, pending: 1, failed: 1 },
        },
        items: [],
      },
      stale: false,
      errorCode: null,
      lastSuccessAt: 100,
      lastErrorAt: null,
      hasLoadedOnce: true,
    };

    renderSection(false);

    // 2A: header omits both 035 and 033 summary count pills while preserving mark-all-viewed
    expect(screen.queryByTestId('team-section-unread-count')).not.toBeInTheDocument();
    expect(screen.queryByTestId('team-section-cross-team-count')).not.toBeInTheDocument();
    expect(screen.getByTestId('team-mark-all-viewed-btn')).toBeInTheDocument();

    // Running team keeps spinner AND still displays 033 cross-team queued badge
    expect(screen.getByTestId('team-spinner-running-team')).toBeInTheDocument();
    expect(screen.getByTestId('team-cross-team-unread-running-team')).toHaveTextContent('1');
    expect(screen.getByTestId('team-cross-team-unread-running-team')).toHaveClass('bg-primary-6');
    expect(screen.getByTestId('team-cross-team-pending-running-team')).toHaveTextContent('1');
    expect(screen.getByTestId('team-cross-team-pending-running-team')).toHaveClass('text-warning-6');

    // Idle team displays 033 (unread + pending + failed) and pending confirmation in trailing slot, 035 dot in leading slot
    const trailingIdle = screen.getByTestId('mock-trailing-badge-Idle team');
    expect(within(trailingIdle).getByTestId('team-cross-team-unread-idle-team')).toHaveTextContent('2');
    expect(within(trailingIdle).getByTestId('team-cross-team-pending-idle-team')).toHaveTextContent('1');
    expect(within(trailingIdle).getByTestId('team-cross-team-failed-idle-team')).toHaveTextContent('!1');
    expect(within(trailingIdle).getByTestId('team-cross-team-failed-idle-team')).toHaveClass('text-danger-6');
    expect(within(trailingIdle).getByText('3', { selector: '.bg-danger-6' })).toBeInTheDocument();
    expect(
      within(screen.getByTestId('mock-leading-status-Idle team')).getByTestId('team-unread-indicator-idle-team')
    ).toHaveAttribute('data-outcome', 'completed');

    // Opening team clears ONLY 035, NEVER calls 033 markRead
    fireEvent.click(screen.getByTestId('sider-item-Idle team'));
    expect(fixtures.markTeamViewed).toHaveBeenCalledWith('idle-team');
    expect(fixtures.crossTeamMarkRead).not.toHaveBeenCalled();

    // Clicking "mark all viewed" clears ONLY 035, NEVER calls 033 markRead
    fireEvent.click(screen.getByTestId('team-mark-all-viewed-btn'));
    expect(fixtures.markAllViewed).toHaveBeenCalledTimes(1);
    expect(fixtures.crossTeamMarkRead).not.toHaveBeenCalled();
  });

  it('shows 033 cross-team badge alongside bottom-left 035 completion dot, spinner, and pending confirmations in collapsed mode', () => {
    fixtures.teamBadgeCounts.set('idle-team', 4);
    fixtures.unreadByTeam = {
      'idle-team': { outcome: 'completed', runId: 'r1', completedAt: 1 },
    };
    fixtures.crossTeamState = {
      userKey: 'local',
      stateSeq: 1,
      snapshot: {
        revision: 3,
        counts: {
          'running-team': { unread: 0, pending: 2, failed: 0 },
          'idle-team': { unread: 2, pending: 1, failed: 1 },
        },
        items: [],
      },
      stale: false,
      errorCode: null,
      lastSuccessAt: 100,
      lastErrorAt: null,
      hasLoadedOnce: true,
    };

    renderSection(true);

    // Running team shows spinner AND 033 pending badge in collapsed mode
    expect(screen.getByTestId('collapsed-team-spinner-running-team')).toBeInTheDocument();
    expect(screen.getByTestId('collapsed-team-cross-team-running-team')).toHaveTextContent('2');
    expect(screen.getByTestId('collapsed-team-cross-team-running-team')).toHaveAttribute('data-pending', '2');
    expect(screen.getByTestId('collapsed-team-cross-team-running-team')).toHaveClass('bg-warning-6');

    // Idle team shows 033 badge (+ failed dot), bottom-left 035 completion dot, AND red pending confirmation badge together
    expect(screen.getByTestId('collapsed-team-cross-team-idle-team')).toHaveTextContent('2');
    expect(screen.getByTestId('collapsed-team-cross-team-idle-team')).toHaveClass('bg-primary-6');
    expect(screen.getByTestId('collapsed-team-cross-team-failed-dot-idle-team')).toHaveClass('bg-danger-6');
    const collapsedUnread = screen.getByTestId('collapsed-team-unread-idle-team');
    expect(collapsedUnread).toHaveAttribute('data-outcome', 'completed');
    expect(collapsedUnread).toHaveClass('bottom-4px', 'start-4px', 'bg-#2C7FFF');
    expect(screen.getByText('4')).toBeInTheDocument();
  });

  it('retains cached cross-team counts and exposes stale retry badge without collapsing section when inbox fetch fails', () => {
    localStorage.setItem('team-section-expanded', 'true');
    fixtures.crossTeamState = {
      userKey: 'local',
      stateSeq: 2,
      snapshot: {
        revision: 4,
        counts: {
          'idle-team': { unread: 1, pending: 1, failed: 0 },
        },
        items: [],
      },
      stale: true,
      errorCode: 'STORE_UNAVAILABLE',
      lastSuccessAt: 100,
      lastErrorAt: 200,
      hasLoadedOnce: true,
    };

    renderSection(false);

    expect(screen.queryByTestId('team-section-cross-team-count')).not.toBeInTheDocument();
    const staleBtn = screen.getByTestId('team-section-cross-team-stale');
    expect(staleBtn.tagName).toBe('BUTTON');
    expect(staleBtn).not.toHaveAttribute('role', 'button');
    expect(staleBtn).toHaveClass('!text-warning-6');
    expect(screen.getByTestId('team-cross-team-badge-idle-team')).toHaveAttribute('data-stale', 'true');
    expect(screen.getByTestId('team-cross-team-unread-idle-team')).toHaveTextContent('1');

    fireEvent.click(staleBtn);
    expect(fixtures.crossTeamRefresh).toHaveBeenCalledTimes(1);
    // Clicking stale retry must not collapse the team list
    expect(screen.getByTestId('sider-item-Idle team')).toBeInTheDocument();
  });
});
