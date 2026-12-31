import React from 'react';
import { act, fireEvent, render, screen } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { TeamAssistant } from '@/common/types/team/teamTypes';

vi.mock('@/renderer/pages/team/components/AgentStatusBadge', () => ({
  default: ({ testId }: { testId: string }) => <span data-testid={testId} />,
}));

vi.mock('@/renderer/pages/team/components/TeamAgentIdentity', () => ({
  default: ({
    assistant_name,
    nameTestId,
    isLeader,
    isDeputy,
  }: {
    assistant_name: string;
    nameTestId?: string;
    isLeader?: boolean;
    isDeputy?: boolean;
  }) => (
    <>
      <span data-testid={nameTestId}>{assistant_name}</span>
      {!isLeader && isDeputy && <span data-testid='team-deputy-badge'>Deputy</span>}
    </>
  ),
}));

vi.mock('@/renderer/pages/team/components/memberPicker/TeamAddMemberPopover', () => ({
  default: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}));

import TeamTabs from '@/renderer/pages/team/components/TeamTabs';
import { TeamTabsProvider } from '@/renderer/pages/team/hooks/TeamTabsContext';

const renameAssistantMock = vi.fn();
const addAssistantMock = vi.fn();

const assistants: TeamAssistant[] = [
  {
    slot_id: 'lead-slot',
    conversation_id: 'lead-conv',
    role: 'leader',
    assistant_backend: 'claude',
    assistant_name: 'Lead',
    status: 'idle',
  },
  {
    slot_id: 'worker-slot',
    conversation_id: 'worker-conv',
    role: 'teammate',
    assistant_backend: 'claude',
    assistant_name: 'Worker',
    status: 'idle',
  },
  {
    slot_id: 'worker-2-slot',
    conversation_id: 'worker-2-conv',
    role: 'teammate',
    assistant_backend: 'claude',
    assistant_name: 'Worker 2',
    status: 'idle',
  },
];

const renderTabs = (warmingUp: boolean, withAddButton = false) =>
  render(
    <TeamTabsProvider
      assistants={assistants}
      statusMap={new Map()}
      defaultActiveSlotId='lead-slot'
      team_id='team-1'
      renameAssistant={renameAssistantMock}
      addAssistant={withAddButton ? addAssistantMock : undefined}
    >
      <TeamTabs warmingUp={warmingUp} />
    </TeamTabsProvider>
  );

function mockScrollMetrics(
  element: HTMLElement,
  metrics: { clientWidth: number; scrollWidth: number; initialScrollLeft?: number }
) {
  let currentScrollLeft = metrics.initialScrollLeft ?? 0;
  Object.defineProperty(element, 'clientWidth', {
    configurable: true,
    get: () => metrics.clientWidth,
  });
  Object.defineProperty(element, 'scrollWidth', {
    configurable: true,
    get: () => metrics.scrollWidth,
  });
  Object.defineProperty(element, 'scrollLeft', {
    configurable: true,
    get: () => currentScrollLeft,
    set: (next: number) => {
      currentScrollLeft = next;
    },
  });
}

function dispatchWheel(element: HTMLElement, init: WheelEventInit): WheelEvent {
  const event = new WheelEvent('wheel', {
    bubbles: true,
    cancelable: true,
    ...init,
  });
  act(() => {
    element.dispatchEvent(event);
  });
  return event;
}

describe('TeamTabs', () => {
  beforeEach(() => {
    renameAssistantMock.mockReset();
    addAssistantMock.mockReset();
    localStorage.clear();
  });

  it('does not allow tab rename while the team is still warming up', () => {
    renderTabs(true);

    fireEvent.doubleClick(screen.getByTestId('team-tab-worker-slot'));

    expect(screen.queryByTestId('team-tab-edit-worker-slot')).not.toBeInTheDocument();
    expect(screen.queryByDisplayValue('Worker')).not.toBeInTheDocument();
    expect(renameAssistantMock).not.toHaveBeenCalled();
  });

  it('allows member ops once warmup has ended (ready or failed)', () => {
    renderTabs(false);

    // hover reveals the rename affordance and double-click enters edit mode
    fireEvent.mouseEnter(screen.getByTestId('team-tab-worker-slot'));
    fireEvent.doubleClick(screen.getByTestId('team-tab-worker-slot'));

    expect(screen.getByDisplayValue('Worker')).toBeInTheDocument();
  });

  it('reveals a drag handle on teammate hover but never on the leader', () => {
    renderTabs(false);

    fireEvent.mouseEnter(screen.getByTestId('team-tab-worker-slot'));
    expect(screen.getByTestId('team-tab-drag-worker-slot')).toBeInTheDocument();

    fireEvent.mouseEnter(screen.getByTestId('team-tab-lead-slot'));
    expect(screen.queryByTestId('team-tab-drag-lead-slot')).not.toBeInTheDocument();
  });

  it('does not switch tabs when the drag handle is clicked', () => {
    renderTabs(false);

    // Active tab starts as the leader
    expect(screen.getByTestId('team-tab-lead-slot')).toHaveAttribute('data-active', 'true');

    fireEvent.mouseEnter(screen.getByTestId('team-tab-worker-slot'));
    fireEvent.click(screen.getByTestId('team-tab-drag-worker-slot'));

    expect(screen.getByTestId('team-tab-lead-slot')).toHaveAttribute('data-active', 'true');
    expect(screen.getByTestId('team-tab-worker-slot')).toHaveAttribute('data-active', 'false');
  });

  describe('horizontal wheel scrolling', () => {
    it('converts vertical wheel deltaY to horizontal scrollLeft and prevents default when overflowing, clearing right fade at end', () => {
      renderTabs(false, true);
      const container = screen.getByTestId('team-tabs-scroll-container');
      mockScrollMetrics(container, { clientWidth: 200, scrollWidth: 500, initialScrollLeft: 0 });
      act(() => {
        window.dispatchEvent(new Event('resize'));
      });
      expect(screen.getByTestId('team-tabs-fade-right')).toBeInTheDocument();
      expect(screen.queryByTestId('team-tabs-fade-left')).not.toBeInTheDocument();

      const downEvent = dispatchWheel(container, { deltaY: 120, deltaX: 0 });
      expect(downEvent.defaultPrevented).toBe(true);
      expect(container.scrollLeft).toBe(120);
      expect(screen.getByTestId('team-tabs-fade-left')).toBeInTheDocument();

      // Scroll all the way to the rightmost edge: right fade disappears so the last pill is unobstructed
      const toEndEvent = dispatchWheel(container, { deltaY: 400, deltaX: 0 });
      expect(toEndEvent.defaultPrevented).toBe(true);
      expect(container.scrollLeft).toBe(300);
      expect(screen.queryByTestId('team-tabs-fade-right')).not.toBeInTheDocument();
      expect(screen.getByTestId('team-tab-add-member')).toBeInTheDocument();
    });

    it('does not intercept or change scrollLeft when there is no horizontal overflow', () => {
      renderTabs(false);
      const container = screen.getByTestId('team-tabs-scroll-container');
      mockScrollMetrics(container, { clientWidth: 400, scrollWidth: 400, initialScrollLeft: 0 });

      const equalEvent = dispatchWheel(container, { deltaY: 100, deltaX: 0 });
      expect(equalEvent.defaultPrevented).toBe(false);
      expect(container.scrollLeft).toBe(0);

      mockScrollMetrics(container, { clientWidth: 500, scrollWidth: 320, initialScrollLeft: 0 });
      const widerEvent = dispatchWheel(container, { deltaY: -80, deltaX: 0 });
      expect(widerEvent.defaultPrevented).toBe(false);
      expect(container.scrollLeft).toBe(0);
    });

    it('keeps scrollLeft clamped at boundaries while still calling preventDefault when overflowing', () => {
      renderTabs(false);
      const container = screen.getByTestId('team-tabs-scroll-container');
      mockScrollMetrics(container, { clientWidth: 200, scrollWidth: 500, initialScrollLeft: 0 });

      // Already at left boundary (0), scrolling further up
      const upAtLeft = dispatchWheel(container, { deltaY: -90, deltaX: 0 });
      expect(upAtLeft.defaultPrevented).toBe(true);
      expect(container.scrollLeft).toBe(0);

      // Move to right boundary (300), scrolling further down
      container.scrollLeft = 300;
      const downAtRight = dispatchWheel(container, { deltaY: 90, deltaX: 0 });
      expect(downAtRight.defaultPrevented).toBe(true);
      expect(container.scrollLeft).toBe(300);
    });

    it('scrolls to both ends even when overflowing by only 1 pixel', () => {
      renderTabs(false);
      const container = screen.getByTestId('team-tabs-scroll-container');
      mockScrollMetrics(container, { clientWidth: 300, scrollWidth: 301, initialScrollLeft: 0 });

      const downEvent = dispatchWheel(container, { deltaY: 50, deltaX: 0 });
      expect(downEvent.defaultPrevented).toBe(true);
      expect(container.scrollLeft).toBe(1);

      const upEvent = dispatchWheel(container, { deltaY: -50, deltaX: 0 });
      expect(upEvent.defaultPrevented).toBe(true);
      expect(container.scrollLeft).toBe(0);
    });

    it('handles mixed deltaX/deltaY axes and leaves horizontal or modifier-key gestures untouched', () => {
      renderTabs(false);
      const container = screen.getByTestId('team-tabs-scroll-container');
      mockScrollMetrics(container, { clientWidth: 200, scrollWidth: 600, initialScrollLeft: 100 });

      // Pure horizontal deltaX -> pass through
      const pureHorizontal = dispatchWheel(container, { deltaX: 60, deltaY: 0 });
      expect(pureHorizontal.defaultPrevented).toBe(false);
      expect(container.scrollLeft).toBe(100);

      // Mixed non-zero with |deltaX| >= |deltaY| -> pass through
      const horizontalDominant = dispatchWheel(container, { deltaX: 80, deltaY: 50 });
      expect(horizontalDominant.defaultPrevented).toBe(false);
      expect(container.scrollLeft).toBe(100);

      const equalAxes = dispatchWheel(container, { deltaX: -40, deltaY: 40 });
      expect(equalAxes.defaultPrevented).toBe(false);
      expect(container.scrollLeft).toBe(100);

      // Mixed non-zero with |deltaY| > |deltaX| -> intercept
      const verticalDominant = dispatchWheel(container, { deltaX: 25, deltaY: 75 });
      expect(verticalDominant.defaultPrevented).toBe(true);
      expect(container.scrollLeft).toBe(175);

      // Modifier keys (Shift / Ctrl / Alt / Meta) -> pass through
      for (const modifier of [
        { shiftKey: true },
        { ctrlKey: true },
        { altKey: true },
        { metaKey: true },
      ] satisfies WheelEventInit[]) {
        const modEvent = dispatchWheel(container, { deltaY: 60, deltaX: 0, ...modifier });
        expect(modEvent.defaultPrevented).toBe(false);
        expect(container.scrollLeft).toBe(175);
      }
    });

    it('converts line and page deltaMode values into pixels', () => {
      renderTabs(false);
      const container = screen.getByTestId('team-tabs-scroll-container');
      mockScrollMetrics(container, { clientWidth: 240, scrollWidth: 1000, initialScrollLeft: 0 });

      // DOM_DELTA_LINE (1): falls back to 16px per line when computed lineHeight is non-numeric
      const lineEvent = dispatchWheel(container, { deltaY: 3, deltaX: 0, deltaMode: 1 });
      expect(lineEvent.defaultPrevented).toBe(true);
      expect(container.scrollLeft).toBe(48);

      // DOM_DELTA_PAGE (2): uses clientWidth (240px) per page
      const pageEvent = dispatchWheel(container, { deltaY: 1, deltaX: 0, deltaMode: 2 });
      expect(pageEvent.defaultPrevented).toBe(true);
      expect(container.scrollLeft).toBe(288);
    });

    it('does not intercept wheel events while a tab drag is active', () => {
      renderTabs(false);
      const container = screen.getByTestId('team-tabs-scroll-container');
      mockScrollMetrics(container, { clientWidth: 200, scrollWidth: 600, initialScrollLeft: 50 });

      fireEvent.mouseEnter(screen.getByTestId('team-tab-worker-slot'));
      const dragHandle = screen.getByTestId('team-tab-drag-worker-slot');

      fireEvent.pointerDown(dragHandle, {
        button: 0,
        buttons: 1,
        pointerId: 1,
        isPrimary: true,
        clientX: 10,
        clientY: 10,
      });
      fireEvent.pointerMove(document, {
        pointerId: 1,
        isPrimary: true,
        buttons: 1,
        clientX: 30,
        clientY: 10,
      });

      // Verify dragActive is genuinely true (hovering another teammate does not reveal its drag handle)
      fireEvent.mouseEnter(screen.getByTestId('team-tab-worker-2-slot'));
      expect(screen.queryByTestId('team-tab-drag-worker-2-slot')).not.toBeInTheDocument();

      const wheelDuringDrag = dispatchWheel(container, { deltaY: 80, deltaX: 0 });
      expect(wheelDuringDrag.defaultPrevented).toBe(false);
      expect(container.scrollLeft).toBe(50);

      fireEvent.pointerUp(document, { pointerId: 1, isPrimary: true, clientX: 30, clientY: 10 });

      const wheelAfterDrag = dispatchWheel(container, { deltaY: 80, deltaX: 0 });
      expect(wheelAfterDrag.defaultPrevented).toBe(true);
      expect(container.scrollLeft).toBe(130);
    });

    it('removes the native wheel listener on unmount', () => {
      const addSpy = vi.spyOn(HTMLElement.prototype, 'addEventListener');
      const removeSpy = vi.spyOn(HTMLElement.prototype, 'removeEventListener');

      try {
        const { unmount } = renderTabs(false);
        const container = screen.getByTestId('team-tabs-scroll-container');
        mockScrollMetrics(container, { clientWidth: 200, scrollWidth: 600, initialScrollLeft: 0 });

        const wheelAddIndex = addSpy.mock.calls.findIndex(
          ([type], index) => type === 'wheel' && addSpy.mock.instances[index] === container
        );
        expect(wheelAddIndex).toBeGreaterThanOrEqual(0);
        const wheelAddCall = addSpy.mock.calls[wheelAddIndex];
        expect(wheelAddCall?.[2]).toEqual({ passive: false });

        unmount();

        const wheelRemoveIndex = removeSpy.mock.calls.findIndex(
          ([type, listener], index) =>
            type === 'wheel' && listener === wheelAddCall?.[1] && removeSpy.mock.instances[index] === container
        );
        expect(wheelRemoveIndex).toBeGreaterThanOrEqual(0);

        const postUnmountEvent = dispatchWheel(container, { deltaY: 100, deltaX: 0 });
        expect(postUnmountEvent.defaultPrevented).toBe(false);
        expect(container.scrollLeft).toBe(0);
      } finally {
        addSpy.mockRestore();
        removeSpy.mockRestore();
      }
    });

    it('attaches and detaches wheel listeners cleanly across empty -> non-empty -> empty transitions (Y2)', () => {
      const renderWithList = (list: TeamAssistant[]) => (
        <TeamTabsProvider
          assistants={list}
          statusMap={new Map()}
          defaultActiveSlotId='lead-slot'
          team_id='team-1'
          renameAssistant={renameAssistantMock}
        >
          <TeamTabs warmingUp={false} />
        </TeamTabsProvider>
      );

      const { rerender, queryByTestId } = render(renderWithList([]));
      expect(queryByTestId('team-tabs-scroll-container')).toBeNull();

      rerender(renderWithList(assistants));
      const container = screen.getByTestId('team-tabs-scroll-container');
      mockScrollMetrics(container, { clientWidth: 200, scrollWidth: 500, initialScrollLeft: 0 });

      const activeEvent = dispatchWheel(container, { deltaY: 80, deltaX: 0 });
      expect(activeEvent.defaultPrevented).toBe(true);
      expect(container.scrollLeft).toBe(80);

      rerender(renderWithList([]));
      expect(queryByTestId('team-tabs-scroll-container')).toBeNull();

      const detachedEvent = dispatchWheel(container, { deltaY: 80, deltaX: 0 });
      expect(detachedEvent.defaultPrevented).toBe(false);
    });

    it('recomputes fade indicators when member additions/removals or renames change scrollWidth without viewport resize (Y2)', async () => {
      let currentScrollWidth = 200;
      const renderWithList = (list: TeamAssistant[]) => (
        <TeamTabsProvider
          assistants={list}
          statusMap={new Map()}
          defaultActiveSlotId='lead-slot'
          team_id='team-1'
          renameAssistant={renameAssistantMock}
        >
          <TeamTabs warmingUp={false} />
        </TeamTabsProvider>
      );

      const { rerender, queryByTestId } = render(renderWithList(assistants.slice(0, 2)));
      const container = screen.getByTestId('team-tabs-scroll-container');
      Object.defineProperty(container, 'clientWidth', { configurable: true, get: () => 200 });
      Object.defineProperty(container, 'scrollWidth', { configurable: true, get: () => currentScrollWidth });
      let currentScrollLeft = 0;
      Object.defineProperty(container, 'scrollLeft', {
        configurable: true,
        get: () => currentScrollLeft,
        set: (val: number) => {
          currentScrollLeft = val;
        },
      });

      expect(queryByTestId('team-tabs-fade-right')).toBeNull();

      // Add members -> scrollWidth grows while clientWidth stays 200 (no resize event)
      currentScrollWidth = 520;
      rerender(renderWithList(assistants));
      expect(queryByTestId('team-tabs-fade-right')).not.toBeNull();

      // Rename/remove members -> scrollWidth shrinks back to fit viewport without resize event
      currentScrollWidth = 190;
      const renamed: TeamAssistant[] = [
        { ...assistants[0]!, assistant_name: 'S' },
        { ...assistants[1]!, assistant_name: 'S2' },
      ];
      rerender(renderWithList(renamed));
      expect(queryByTestId('team-tabs-fade-right')).toBeNull();
    });
  });

  describe('awaiting context reset badge (Ticket 03)', () => {
    it('shows lightweight indicator on teammates awaiting context reset and never on the leader', () => {
      const governanceAssistants: TeamAssistant[] = [
        { ...assistants[0]!, awaiting_context_reset: true },
        { ...assistants[1]!, awaiting_context_reset: true },
        { ...assistants[2]!, awaiting_context_reset: false },
      ];

      render(
        <TeamTabsProvider
          assistants={governanceAssistants}
          statusMap={new Map()}
          defaultActiveSlotId='lead-slot'
          team_id='team-1'
          renameAssistant={renameAssistantMock}
        >
          <TeamTabs warmingUp={false} />
        </TeamTabsProvider>
      );

      expect(screen.queryByTestId('team-tab-awaiting-reset-lead-slot')).not.toBeInTheDocument();
      expect(screen.getByTestId('team-tab-awaiting-reset-worker-slot')).toBeInTheDocument();
      expect(screen.queryByTestId('team-tab-awaiting-reset-worker-2-slot')).not.toBeInTheDocument();
    });
  });

  describe('compaction yellow indicator (Ticket 04)', () => {
    it('shows gentle amber dot when compaction_count >= 2 or context_warning is yellow, and prioritizes awaiting-reset badge', () => {
      const governanceAssistants: TeamAssistant[] = [
        {
          ...assistants[0]!,
          awaiting_context_reset: false,
          compaction_count: 2,
          context_warning: 'yellow',
        },
        {
          ...assistants[1]!,
          awaiting_context_reset: true,
          compaction_count: 3,
          context_warning: 'yellow',
        },
        {
          ...assistants[2]!,
          awaiting_context_reset: false,
          compaction_count: 1,
          context_warning: 'none',
        },
      ];

      const { rerender } = render(
        <TeamTabsProvider
          assistants={governanceAssistants}
          statusMap={new Map()}
          defaultActiveSlotId='lead-slot'
          team_id='team-1'
          renameAssistant={renameAssistantMock}
        >
          <TeamTabs warmingUp={false} />
        </TeamTabsProvider>
      );

      // Leader with >= 2 compactions and not awaiting reset shows gentle amber dot
      const leadYellowDot = screen.getByTestId('team-tab-compaction-yellow-lead-slot');
      expect(leadYellowDot).toBeInTheDocument();
      expect(leadYellowDot).toHaveClass('bg-warning');

      // Teammate with BOTH awaiting_context_reset and yellow warning shows ONLY awaiting-reset dot (higher priority)
      expect(screen.getByTestId('team-tab-awaiting-reset-worker-slot')).toBeInTheDocument();
      expect(screen.queryByTestId('team-tab-compaction-yellow-worker-slot')).not.toBeInTheDocument();

      // Teammate with 1 compaction and no warning shows neither dot
      expect(screen.queryByTestId('team-tab-awaiting-reset-worker-2-slot')).not.toBeInTheDocument();
      expect(screen.queryByTestId('team-tab-compaction-yellow-worker-2-slot')).not.toBeInTheDocument();

      // When worker-2 reaches context_warning='yellow' (even before awaiting reset), amber dot appears
      rerender(
        <TeamTabsProvider
          assistants={[
            governanceAssistants[0]!,
            governanceAssistants[1]!,
            { ...assistants[2]!, awaiting_context_reset: false, compaction_count: 2, context_warning: 'yellow' },
          ]}
          statusMap={new Map()}
          defaultActiveSlotId='lead-slot'
          team_id='team-1'
          renameAssistant={renameAssistantMock}
        >
          <TeamTabs warmingUp={false} />
        </TeamTabsProvider>
      );
      expect(screen.getByTestId('team-tab-compaction-yellow-worker-2-slot')).toBeInTheDocument();
      expect(screen.queryByTestId('team-tab-awaiting-reset-worker-2-slot')).not.toBeInTheDocument();
    });

    it('uses role-specific compaction yellow tooltip keys for leader, deputy, and regular teammate (025)', () => {
      const roleAssistants: TeamAssistant[] = [
        {
          ...assistants[0]!,
          // Even if a leader defensively carries deputy: true, leader copy must win.
          deputy: true,
          awaiting_context_reset: false,
          compaction_count: 2,
          context_warning: 'yellow',
        },
        {
          ...assistants[1]!,
          deputy: true,
          awaiting_context_reset: false,
          compaction_count: 3,
          context_warning: 'yellow',
        },
        {
          ...assistants[2]!,
          deputy: false,
          awaiting_context_reset: false,
          compaction_count: 2,
          context_warning: 'yellow',
        },
      ];

      render(
        <TeamTabsProvider
          assistants={roleAssistants}
          statusMap={new Map()}
          defaultActiveSlotId='lead-slot'
          team_id='team-1'
          renameAssistant={renameAssistantMock}
        >
          <TeamTabs warmingUp={false} />
        </TeamTabsProvider>
      );

      expect(screen.getByTestId('team-tab-compaction-yellow-lead-slot')).toHaveAttribute(
        'aria-label',
        'team.contextGovernance.tabCompactionYellowTooltipLeader'
      );
      expect(screen.getByTestId('team-tab-compaction-yellow-worker-slot')).toHaveAttribute(
        'aria-label',
        'team.contextGovernance.tabCompactionYellowTooltipDeputy'
      );
      expect(screen.getByTestId('team-tab-compaction-yellow-worker-2-slot')).toHaveAttribute(
        'aria-label',
        'team.contextGovernance.tabCompactionYellowTooltip'
      );
    });
  });

  describe('deputy leader tab attributes and visual badge (022)', () => {
    it('keeps data-team-tab-role="teammate" on deputy tab, adds data-team-tab-duty="deputy" and badge, and stays draggable', () => {
      const deputyAssistants: TeamAssistant[] = [
        { ...assistants[0]!, deputy: true },
        { ...assistants[1]!, deputy: true },
        { ...assistants[2]!, deputy: false },
      ];

      render(
        <TeamTabsProvider
          assistants={deputyAssistants}
          statusMap={new Map()}
          defaultActiveSlotId='lead-slot'
          team_id='team-1'
          renameAssistant={renameAssistantMock}
        >
          <TeamTabs warmingUp={false} />
        </TeamTabsProvider>
      );

      const leadTab = screen.getByTestId('team-tab-lead-slot');
      expect(leadTab).toHaveAttribute('data-team-tab-role', 'leader');
      expect(leadTab).not.toHaveAttribute('data-team-tab-duty');
      expect(leadTab.querySelector('[data-testid="team-deputy-badge"]')).toBeNull();

      const deputyTab = screen.getByTestId('team-tab-worker-slot');
      expect(deputyTab).toHaveAttribute('data-team-tab-role', 'teammate');
      expect(deputyTab).toHaveAttribute('data-team-tab-duty', 'deputy');
      expect(deputyTab.querySelector('[data-testid="team-deputy-badge"]')).not.toBeNull();

      // Deputy remains draggable like any teammate.
      fireEvent.mouseEnter(deputyTab);
      expect(screen.getByTestId('team-tab-drag-worker-slot')).toBeInTheDocument();

      const regularTab = screen.getByTestId('team-tab-worker-2-slot');
      expect(regularTab).toHaveAttribute('data-team-tab-role', 'teammate');
      expect(regularTab).not.toHaveAttribute('data-team-tab-duty');
      expect(regularTab.querySelector('[data-testid="team-deputy-badge"]')).toBeNull();
    });
  });

  describe('long-running tool and quiet activity dots (046)', () => {
    it('shows lightweight dots without extra text for tool_running and quiet phases, prioritizing quiet over governance dots', () => {
      const governanceAssistants: TeamAssistant[] = [
        { ...assistants[0]!, awaiting_context_reset: false, compaction_count: 2, context_warning: 'yellow' },
        { ...assistants[1]!, awaiting_context_reset: true, compaction_count: 2, context_warning: 'yellow' },
        { ...assistants[2]!, awaiting_context_reset: false, compaction_count: 0, context_warning: 'none' },
      ];

      render(
        <TeamTabsProvider
          assistants={governanceAssistants}
          statusMap={new Map()}
          defaultActiveSlotId='lead-slot'
          team_id='team-1'
          renameAssistant={renameAssistantMock}
        >
          <TeamTabs
            warmingUp={false}
            slotWorkBySlot={{
              'lead-slot': {
                slot_id: 'lead-slot',
                role: 'lead',
                state: 'running',
                queued_foreground_count: 0,
                queued_background_count: 0,
                active_turn_id: 'turn-lead',
                active_turn_started_at_ms: 1_000,
                active_turn_elapsed_ms: null,
                active_turn_slow: null,
                active_turn_slow_threshold_ms: null,
                blocked_reason: null,
                team_run_id: 'run-1',
                active_turn_activity: {
                  phase: 'tool_running',
                  tool_name: 'run_command',
                  tool_count: 1,
                  since_ms: 1_000,
                },
              },
              'worker-slot': {
                slot_id: 'worker-slot',
                role: 'teammate',
                state: 'running',
                queued_foreground_count: 0,
                queued_background_count: 0,
                active_turn_id: 'turn-worker',
                active_turn_started_at_ms: 1_000,
                active_turn_elapsed_ms: null,
                active_turn_slow: null,
                active_turn_slow_threshold_ms: null,
                blocked_reason: null,
                team_run_id: 'run-1',
                active_turn_activity: {
                  phase: 'quiet',
                  tool_count: 0,
                  since_ms: 1_000,
                  auto_stop_at_ms: 900_000,
                },
              },
              // Legacy payload without active_turn_activity should not error or show activity dot
              'worker-2-slot': {
                slot_id: 'worker-2-slot',
                role: 'teammate',
                state: 'running',
                queued_foreground_count: 0,
                queued_background_count: 0,
                active_turn_id: 'turn-worker-2',
                active_turn_started_at_ms: 1_000,
                active_turn_elapsed_ms: null,
                active_turn_slow: null,
                active_turn_slow_threshold_ms: null,
                blocked_reason: null,
                team_run_id: 'run-1',
              },
            }}
          />
        </TeamTabsProvider>
      );

      // Lead shows lightweight tool_running dot with no stacked text inside pill
      const toolDot = screen.getByTestId('team-tab-activity-tool-lead-slot');
      expect(toolDot).toBeInTheDocument();
      expect(toolDot).toHaveTextContent('');
      expect(screen.getByTestId('team-tab-lead-slot')).toHaveTextContent('Lead');
      expect(screen.queryByTestId('team-tab-compaction-yellow-lead-slot')).not.toBeInTheDocument();

      // Worker shows quiet warning dot taking priority over awaiting_context_reset (scenario 046)
      const quietDot = screen.getByTestId('team-tab-activity-quiet-worker-slot');
      expect(quietDot).toBeInTheDocument();
      expect(quietDot).toHaveClass('bg-warning');
      expect(quietDot).toHaveTextContent('');
      expect(screen.queryByTestId('team-tab-awaiting-reset-worker-slot')).not.toBeInTheDocument();

      // Worker 2 with legacy payload shows no activity dot
      expect(screen.queryByTestId('team-tab-activity-tool-worker-2-slot')).not.toBeInTheDocument();
      expect(screen.queryByTestId('team-tab-activity-quiet-worker-2-slot')).not.toBeInTheDocument();
    });
  });

  describe('leader active-turn backlog prominent alert (06-ui)', () => {
    it('highlights leader tab in warning style with pulsing count badge, prioritizes over activity dots, and ignores teammate/legacy payloads', () => {
      const nowMs = Date.now();
      render(
        <TeamTabsProvider
          assistants={assistants}
          statusMap={new Map()}
          defaultActiveSlotId='worker-slot'
          team_id='team-1'
          renameAssistant={renameAssistantMock}
        >
          <TeamTabs
            warmingUp={false}
            slotWorkBySlot={{
              'lead-slot': {
                slot_id: 'lead-slot',
                role: 'lead',
                state: 'running',
                queued_foreground_count: 3,
                queued_background_count: 0,
                active_turn_id: 'turn-lead',
                active_turn_started_at_ms: nowMs - 300_000,
                active_turn_elapsed_ms: null,
                active_turn_slow: null,
                active_turn_slow_threshold_ms: null,
                blocked_reason: null,
                team_run_id: 'run-1',
                active_turn_activity: {
                  phase: 'tool_running',
                  tool_name: 'run_command',
                  tool_count: 1,
                  since_ms: nowMs - 240_000,
                },
                active_turn_backlog: {
                  oldest_queued_at_ms: nowMs - 190_000,
                  count: 3,
                },
              },
              // Defensive: teammate slot carrying active_turn_backlog must not show backlog alert
              'worker-slot': {
                slot_id: 'worker-slot',
                role: 'teammate',
                state: 'running',
                queued_foreground_count: 2,
                queued_background_count: 0,
                active_turn_id: 'turn-worker',
                active_turn_started_at_ms: nowMs - 300_000,
                active_turn_elapsed_ms: null,
                active_turn_slow: null,
                active_turn_slow_threshold_ms: null,
                blocked_reason: null,
                team_run_id: 'run-1',
                active_turn_backlog: {
                  oldest_queued_at_ms: nowMs - 190_000,
                  count: 2,
                },
              },
              // Legacy payload without active_turn_backlog
              'worker-2-slot': {
                slot_id: 'worker-2-slot',
                role: 'teammate',
                state: 'running',
                queued_foreground_count: 0,
                queued_background_count: 0,
                active_turn_id: 'turn-worker-2',
                active_turn_started_at_ms: nowMs - 10_000,
                active_turn_elapsed_ms: null,
                active_turn_slow: null,
                active_turn_slow_threshold_ms: null,
                blocked_reason: null,
                team_run_id: 'run-1',
              },
            }}
          />
        </TeamTabsProvider>
      );

      const leadTab = screen.getByTestId('team-tab-lead-slot');
      expect(leadTab).toHaveAttribute('data-backlog-alert', 'true');
      const backlogBadge = screen.getByTestId('team-tab-backlog-alert-lead-slot');
      expect(backlogBadge).toBeInTheDocument();
      expect(backlogBadge).toHaveAttribute('data-backlog-count', '3');
      expect(backlogBadge).toHaveTextContent('3');
      expect(backlogBadge).toHaveClass('bg-warning');
      expect(screen.queryByTestId('team-tab-activity-tool-lead-slot')).not.toBeInTheDocument();

      // Teammate & legacy tabs never render backlog alert
      expect(screen.getByTestId('team-tab-worker-slot')).not.toHaveAttribute('data-backlog-alert');
      expect(screen.queryByTestId('team-tab-backlog-alert-worker-slot')).not.toBeInTheDocument();
      expect(screen.getByTestId('team-tab-worker-2-slot')).not.toHaveAttribute('data-backlog-alert');
      expect(screen.queryByTestId('team-tab-backlog-alert-worker-2-slot')).not.toBeInTheDocument();
    });
  });
});
