/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import React from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { CrossTeamInboxState } from '@/common/types/team/crossTeamInbox';
import type { TTeam } from '@/common/types/team/teamTypes';
import { LayoutContext } from '@/renderer/hooks/context/LayoutContext';
import SiderItem from '@/renderer/components/layout/Sider/SiderItem';
import TeamSiderSection from '@/renderer/components/layout/Sider/TeamSiderSection';

const fixtures = vi.hoisted(() => ({
  runningTeamIds: new Set<string>(),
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
  navigate: vi.fn(),
  globalMutate: vi.fn(),
}));

const teamFixtures: TTeam[] = [
  {
    id: 'team-long',
    user_id: 'user-1',
    name: 'Very Long Team Name That Must Truncate Cleanly Beside Badges And Menu Trigger',
    workspace: '/tmp/team-long',
    workspace_mode: 'shared',
    leader_assistant_id: 'lead-1',
    assistants: [],
    created_at: 1,
    updated_at: 1,
  },
  {
    id: 'team-plain',
    user_id: 'user-1',
    name: 'Plain Team',
    workspace: '/tmp/team-plain',
    workspace_mode: 'shared',
    leader_assistant_id: 'lead-2',
    assistants: [],
    created_at: 2,
    updated_at: 2,
  },
];

vi.mock('@renderer/pages/team/hooks/useTeamList', () => ({
  useTeamList: () => ({
    teams: teamFixtures,
    mutate: fixtures.refreshTeams,
    removeTeam: vi.fn(),
  }),
}));

vi.mock('@renderer/pages/team/hooks/useSiderTeamBadges', () => ({
  useSiderTeamBadges: () => fixtures.teamBadgeCounts,
}));

vi.mock('@renderer/components/layout/Sider/useSiderTeamRunning', () => ({
  useSiderTeamRunning: () => (teamId: string) => fixtures.runningTeamIds.has(teamId),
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

vi.mock('@renderer/pages/team/components/TeamCreateModal', () => ({ default: () => null }));
vi.mock('@renderer/utils/ui/siderTooltip', () => ({ cleanupSiderTooltips: vi.fn() }));
vi.mock('@renderer/utils/ui/focus', () => ({ blurActiveElement: vi.fn() }));
vi.mock('@renderer/utils/ui/clipboard', () => ({ copyText: vi.fn() }));
vi.mock('@renderer/utils/platform', () => ({ isElectronDesktop: () => true }));
vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock('react-router-dom', () => ({ useNavigate: () => fixtures.navigate }));
vi.mock('swr', () => ({ useSWRConfig: () => ({ mutate: fixtures.globalMutate }) }));
vi.mock('@/common', () => ({
  ipcBridge: {
    team: { renameTeam: { invoke: vi.fn() } },
    sidebar: { archive: { invoke: vi.fn() } },
  },
}));

vi.mock('@icon-park/react', async () => {
  const ReactModule = await vi.importActual<typeof import('react')>('react');
  const icon = (name: string) =>
    function MockIcon(props: Record<string, unknown>) {
      return ReactModule.createElement('span', { ...props, 'data-mock-icon': name });
    };

  return {
    CheckOne: icon('CheckOne'),
    EditOne: icon('EditOne'),
    FolderClose: icon('FolderClose'),
    Link: icon('Link'),
    MoreOne: icon('MoreOne'),
    Peoples: icon('Peoples'),
    Plus: icon('Plus'),
    Pushpin: icon('Pushpin'),
    Right: icon('Right'),
  };
});

const renderWithLayout = (ui: React.ReactElement, isMobile = false) =>
  render(
    <LayoutContext.Provider value={{ isMobile, siderCollapsed: false, setSiderCollapsed: vi.fn() }}>
      {ui}
    </LayoutContext.Provider>
  );

describe('Real SiderItem layout slots & hover/menu coexistence', () => {
  beforeEach(() => {
    localStorage.clear();
    fixtures.runningTeamIds.clear();
    fixtures.teamBadgeCounts.clear();
    fixtures.unreadByTeam = {};
    fixtures.markTeamViewed.mockClear();
    fixtures.markAllViewed.mockClear();
    fixtures.navigate.mockClear();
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
  });

  afterEach(() => {
    cleanup();
    vi.clearAllMocks();
  });

  it('stays backward-compatible when leadingStatus and trailingBadge are omitted', () => {
    const { container } = renderWithLayout(<SiderItem icon={<span data-testid='row-icon' />} name='Regular item' />);

    expect(screen.queryByTestId('sider-item-leading-status')).not.toBeInTheDocument();
    expect(screen.queryByTestId('sider-item-trailing-badge')).not.toBeInTheDocument();
    const row = container.querySelector('.group') as HTMLElement;
    expect(row).toHaveClass('ps-10px', 'gap-8px');
  });

  it('places leadingStatus before the 22px icon slot without hiding on hover or colliding with pushpin', () => {
    const onClick = vi.fn();
    const onMenuAction = vi.fn();

    renderWithLayout(
      <SiderItem
        icon={<span data-testid='row-icon' />}
        name='Pinned Row With Very Long Title'
        pinned
        leadingStatus={<span data-testid='status-dot' className='h-8px w-8px rounded-full bg-#2C7FFF' />}
        trailingBadge={<span data-testid='badge-99'>99+</span>}
        menuItems={[
          { key: 'pin', icon: <span />, label: 'Unpin' },
          { key: 'delete', icon: <span />, label: 'Delete', danger: true },
        ]}
        onMenuAction={onMenuAction}
        onClick={onClick}
      />
    );

    const leadingSlot = screen.getByTestId('sider-item-leading-status');
    const dot = screen.getByTestId('status-dot');
    const icon = screen.getByTestId('row-icon');
    const iconSlot = icon.parentElement!.parentElement as HTMLElement;
    const trailingSlot = screen.getByTestId('sider-item-trailing-badge');
    const menuContainer = screen.getByTestId('sider-item-menu-container');
    const row = leadingSlot.parentElement as HTMLElement;

    // Leading status is a fixed 12px non-hover-hiding sibling BEFORE the 22px icon slot
    expect(leadingSlot).toContainElement(dot);
    expect(leadingSlot).toHaveClass('w-12px', 'shrink-0', 'pointer-events-none');
    expect(leadingSlot.className).not.toContain('group-hover:hidden');
    expect(leadingSlot.className).not.toContain('group-hover:opacity-0');
    expect(leadingSlot.compareDocumentPosition(iconSlot) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

    // Pinned pushpin overlay stays strictly inside the 22px icon slot, never touching leadingStatus
    expect(iconSlot).toHaveClass('size-22px', 'relative');
    const pushpin = within(iconSlot).getByText(
      (_content, element) => element?.getAttribute('data-mock-icon') === 'Pushpin'
    );
    expect(leadingSlot.contains(pushpin)).toBe(false);
    expect(icon.parentElement).toHaveClass('group-hover:opacity-0');

    // Trailing badge and three-dot menu both live in normal flex flow (no absolute overlay)
    expect(trailingSlot.parentElement).toBe(row);
    expect(menuContainer.parentElement).toBe(row);
    expect(trailingSlot).toHaveClass('shrink-0', 'flex', 'group-hover:hidden');
    expect(trailingSlot.className).not.toContain('absolute');
    expect(menuContainer).toHaveClass('shrink-0', 'hidden', 'group-hover:flex');
    expect(menuContainer.className).not.toContain('absolute');

    // Name container sits between icon slot and trailing badge with flex-1 min-w-0 truncation
    const nameText = screen.getByText('Pinned Row With Very Long Title');
    const nameWrapper = nameText.parentElement!.parentElement as HTMLElement;
    expect(nameWrapper).toHaveClass('min-w-0', 'flex-1', 'overflow-hidden');
    expect(nameWrapper.compareDocumentPosition(trailingSlot) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

    // Opening the three-dot menu hides trailingBadge, keeps leadingStatus visible, and does NOT trigger row onClick
    fireEvent.click(screen.getByTestId('sider-item-menu-trigger'));
    expect(onClick).not.toHaveBeenCalled();
    expect(trailingSlot).toHaveClass('hidden');
    expect(trailingSlot).not.toHaveClass('flex');
    expect(menuContainer).toHaveClass('flex');
    expect(menuContainer).not.toHaveClass('hidden');
    expect(leadingSlot).toBeVisible();
    expect(dot).toBeVisible();

    // Danger menu item uses valid UnoCSS colour scale class text-warning-6
    const deleteItemLabel = screen.getByText('Delete');
    expect(deleteItemLabel.parentElement).toHaveClass('text-warning-6');
    expect(deleteItemLabel.parentElement?.className).not.toContain('[rgb(var(--');

    // Clicking a menu item fires onMenuAction and still does NOT trigger row onClick
    fireEvent.click(deleteItemLabel);
    expect(onMenuAction).toHaveBeenCalledWith('delete');
    expect(onClick).not.toHaveBeenCalled();
  });

  it('yields trailingBadge to the menu on mobile while keeping leadingStatus visible', () => {
    renderWithLayout(
      <SiderItem
        icon={<span data-testid='row-icon' />}
        name='Mobile Row'
        leadingStatus={<span data-testid='status-dot' />}
        trailingBadge={<span data-testid='badge-mobile'>12</span>}
        menuItems={[{ key: 'rename', icon: <span />, label: 'Rename' }]}
      />,
      true
    );

    expect(screen.getByTestId('sider-item-leading-status')).not.toHaveClass('hidden');
    expect(screen.getByTestId('sider-item-trailing-badge')).toHaveClass('hidden');
    expect(screen.getByTestId('sider-item-menu-container')).toHaveClass('flex');
  });

  it('keeps trailingBadge visible on hover when no menuItems are provided', () => {
    renderWithLayout(
      <SiderItem
        icon={<span data-testid='row-icon' />}
        name='Menu-less Row'
        trailingBadge={<span data-testid='badge-only'>5</span>}
      />
    );

    const trailingSlot = screen.getByTestId('sider-item-trailing-badge');
    expect(trailingSlot).toHaveClass('flex');
    expect(trailingSlot.className).not.toContain('group-hover:hidden');
    expect(screen.queryByTestId('sider-item-menu-container')).not.toBeInTheDocument();
  });

  it('renders TeamSiderSection with real SiderItem: keeps left dot visible across hover/menu, aligns empty rows, and never marks viewed when opening menu', () => {
    localStorage.setItem('team-section-expanded', 'true');
    localStorage.setItem('team-pinned-ids', JSON.stringify(['team-long']));
    fixtures.teamBadgeCounts.set('team-long', 120);
    fixtures.unreadByTeam = {
      'team-long': { outcome: 'completed', runId: 'run-1', completedAt: 10 },
    };
    fixtures.crossTeamState = {
      userKey: 'local',
      stateSeq: 1,
      snapshot: {
        revision: 1,
        counts: {
          'team-long': { unread: 105, pending: 2, failed: 1 },
        },
        items: [],
      },
      stale: false,
      errorCode: null,
      lastSuccessAt: 100,
      lastErrorAt: null,
      hasLoadedOnce: true,
    };

    renderWithLayout(<TeamSiderSection collapsed={false} pathname='/guid' siderTooltipProps={{}} />);

    // Both rows render real leading-status slots (team-long with dot, team-plain with empty 12px placeholder for alignment)
    const leadingSlots = screen.getAllByTestId('sider-item-leading-status');
    expect(leadingSlots).toHaveLength(2);
    expect(within(leadingSlots[0]).getByTestId('team-unread-indicator-team-long')).toHaveClass('bg-#2C7FFF');
    expect(leadingSlots[1].childNodes).toHaveLength(0);

    // team-long row structure: leading dot -> icon -> long title -> trailing badges (all 99+ in normal flow) -> menu
    const longTeamDot = screen.getByTestId('team-unread-indicator-team-long');
    const longTeamIcon = screen.getByTestId('team-icon-team-long');
    const longTeamRow = leadingSlots[0].parentElement as HTMLElement;
    expect(longTeamDot.compareDocumentPosition(longTeamIcon) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

    const trailingSlot = within(longTeamRow).getByTestId('sider-item-trailing-badge');
    expect(within(trailingSlot).getByTestId('team-cross-team-unread-team-long')).toHaveTextContent('99+');
    expect(within(trailingSlot).getByTestId('team-cross-team-pending-team-long')).toHaveTextContent('2');
    expect(within(trailingSlot).getByTestId('team-cross-team-failed-team-long')).toHaveTextContent('!1');
    expect(within(trailingSlot).getByText('99+', { selector: '.bg-danger-6' })).toBeInTheDocument();

    // Opening the three-dot menu must NOT mark team viewed, hides trailing badges, and keeps left dot visible
    const menuTrigger = within(longTeamRow).getByTestId('sider-item-menu-trigger');
    fireEvent.click(menuTrigger);
    expect(fixtures.markTeamViewed).not.toHaveBeenCalled();
    expect(fixtures.navigate).not.toHaveBeenCalled();
    expect(trailingSlot).toHaveClass('hidden');
    expect(longTeamDot).toBeVisible();

    // Clicking a menu action (unpin) must NOT mark team viewed either
    fireEvent.click(screen.getByText('team.sider.unpin'));
    expect(fixtures.markTeamViewed).not.toHaveBeenCalled();

    // Clicking the team row itself marks ONLY that team viewed and navigates
    fireEvent.click(longTeamRow);
    expect(fixtures.markTeamViewed).toHaveBeenCalledWith('team-long');
    expect(fixtures.navigate).toHaveBeenCalledWith('/team/team-long');
  });
});
