import React from 'react';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { createGenerator } from 'unocss';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { MemoryRouter } from 'react-router-dom';
import type { TChatConversation } from '@/common/config/storage';
import type { TeamAssistant, TTeam } from '@/common/types/team/teamTypes';
import unoConfig from '../../../../uno.config';

const { teamGetMock, addAgentMock, ensureSessionMock, teamEventHandlers, makeTeamEventChannel, latestTabsContextRef } =
  vi.hoisted(() => {
    const handlers: Record<string, Array<(event: unknown) => void>> = {};
    const makeChannel = (name: string) => ({
      on: vi.fn((handler: (event: unknown) => void) => {
        handlers[name] = [...(handlers[name] ?? []), handler];
        return vi.fn();
      }),
    });
    return {
      teamGetMock: vi.fn(),
      addAgentMock: vi.fn(),
      ensureSessionMock: vi.fn(async () => undefined),
      teamEventHandlers: handlers,
      makeTeamEventChannel: makeChannel,
      latestTabsContextRef: {
        current: null as null | {
          switchTab: (slot_id: string) => void;
          addAssistant?: (input: {
            role: 'leader' | 'teammate';
            assistant_name: string;
            assistant_id?: string;
            model?: string;
          }) => Promise<TeamAssistant>;
        },
      },
    };
  });

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: { defaultValue?: string }) => options?.defaultValue ?? key,
    i18n: { language: 'zh-CN' },
  }),
}));

vi.mock('@/renderer/hooks/context/AuthContext', () => ({ useAuth: () => ({ user: { id: 'user-1' } }) }));
vi.mock('@/renderer/hooks/context/LayoutContext', () => ({ useLayoutContext: () => ({ isMobile: false }) }));

vi.mock('@/common', () => ({
  ipcBridge: {
    team: {
      get: { invoke: (...args: unknown[]) => teamGetMock(...args) },
      renameTeam: { invoke: vi.fn() },
      addAgent: { invoke: (...args: unknown[]) => addAgentMock(...args) },
      removeAgent: { invoke: vi.fn() },
      attachAgent: { invoke: vi.fn(async () => undefined) },
      resetAgentContext: { invoke: vi.fn() },
      selfResetAgentContext: { invoke: vi.fn() },
      retryAgentContextHandoff: { invoke: vi.fn() },
      skipAgentContextHandoff: { invoke: vi.fn() },
      pauseSlotWork: { invoke: vi.fn() },
      getRunState: { invoke: vi.fn(async () => ({ session_generation: null, active_run: null, slot_work: [] })) },
      activeLease: { invoke: vi.fn(async () => ({ renewed_count: 4 })) },
      ensureSession: { invoke: (...args: unknown[]) => ensureSessionMock(...args) },
      agentStatusChanged: makeTeamEventChannel('agentStatusChanged'),
      agentSpawned: makeTeamEventChannel('agentSpawned'),
      agentRemoved: makeTeamEventChannel('agentRemoved'),
      agentRenamed: makeTeamEventChannel('agentRenamed'),
      agentRuntimeStatusChanged: makeTeamEventChannel('agentRuntimeStatusChanged'),
      agentGovernanceChanged: makeTeamEventChannel('agentGovernanceChanged'),
      sessionStatusChanged: makeTeamEventChannel('sessionStatusChanged'),
      taskChanged: makeTeamEventChannel('taskChanged'),
      sessionChanged: makeTeamEventChannel('sessionChanged'),
      runAccepted: makeTeamEventChannel('runAccepted'),
      runStarted: makeTeamEventChannel('runStarted'),
      runUpdated: makeTeamEventChannel('runUpdated'),
      runCompleted: makeTeamEventChannel('runCompleted'),
      runCancelled: makeTeamEventChannel('runCancelled'),
      runFailed: makeTeamEventChannel('runFailed'),
      childTurnStarted: makeTeamEventChannel('childTurnStarted'),
      childTurnCompleted: makeTeamEventChannel('childTurnCompleted'),
      childTurnCancelled: makeTeamEventChannel('childTurnCancelled'),
      slotWorkChanged: makeTeamEventChannel('slotWorkChanged'),
      listChanged: makeTeamEventChannel('listChanged'),
    },
    cron: { removeJob: { invoke: vi.fn() } },
    assistant: { list: { invoke: vi.fn(async () => []) } },
    conversation: {
      update: { invoke: vi.fn(async () => undefined) },
      listChanged: makeTeamEventChannel('conversationListChanged'),
      confirmation: {
        list: { invoke: vi.fn(async () => []) },
        add: makeTeamEventChannel('confirmationAdd'),
        remove: makeTeamEventChannel('confirmationRemove'),
      },
    },
    realtime: { reconnected: makeTeamEventChannel('reconnected') },
  },
}));

vi.mock('@/renderer/pages/conversation/utils/conversationCache', () => ({
  getConversationOrNull: vi.fn(async (id: string) => ({
    id,
    type: 'acp',
    name: id,
    created_at: 1,
    updated_at: 1,
    extra: { backend: 'codex' },
  })),
}));

vi.mock('@/renderer/pages/conversation/components/ChatLayout', () => ({
  __esModule: true,
  default: ({ children, tabsSlot }: { children: React.ReactNode; tabsSlot?: React.ReactNode }) => (
    <div>
      <div data-testid='team-tabs-slot'>{tabsSlot}</div>
      <div data-testid='team-chat-layout'>{children}</div>
    </div>
  ),
}));

vi.mock('@/renderer/components/agent/AcpModelSelector', () => ({
  __esModule: true,
  default: ({ conversation_id }: { conversation_id: string }) => <div data-testid={`model-${conversation_id}`} />,
}));

vi.mock('@/renderer/components/agent/AcpRuntimeRestartButton', () => ({
  __esModule: true,
  useAcpRuntimeRestart: () => ({ restart: vi.fn(async () => undefined), restarting: false }),
  default: ({ conversation_id }: { conversation_id: string }) => <div data-testid={`restart-${conversation_id}`} />,
}));

vi.mock('@/renderer/pages/team/components/memberPicker/TeamAddMemberPopover', async () => {
  const { useTeamTabs } = await vi.importActual<typeof import('@/renderer/pages/team/hooks/TeamTabsContext')>(
    '@/renderer/pages/team/hooks/TeamTabsContext'
  );
  const ProbePopover: React.FC<{ children: React.ReactNode }> = ({ children }) => {
    const ctx = useTeamTabs();
    latestTabsContextRef.current = { switchTab: ctx.switchTab, addAssistant: ctx.addAssistant };
    return <>{children}</>;
  };
  return {
    __esModule: true,
    default: ProbePopover,
  };
});

vi.mock('@/renderer/pages/team/components/TeamChatView', async () => {
  const { useTeamTabs } = await vi.importActual<typeof import('@/renderer/pages/team/hooks/TeamTabsContext')>(
    '@/renderer/pages/team/hooks/TeamTabsContext'
  );
  const MockChatView: React.FC<{ conversation: TChatConversation; slot_id?: string }> = ({
    conversation: c,
    slot_id,
  }) => {
    const { switchTab } = useTeamTabs();
    return (
      <div data-testid={`team-chat-view-${c.id}`}>
        <div data-testid={`team-chat-messages-${slot_id ?? c.id}`}>Messages</div>
        <input
          data-testid={`team-sendbox-${slot_id ?? c.id}`}
          onFocus={() => {
            if (slot_id) switchTab(slot_id);
          }}
        />
      </div>
    );
  };
  return {
    __esModule: true,
    default: MockChatView,
  };
});

vi.mock('@renderer/pages/conversation/components/ChatSlider.tsx', () => ({
  __esModule: true,
  default: () => <div data-testid='chat-slider' />,
}));

vi.mock('@/renderer/pages/cron', () => ({
  CronJobManager: () => <div data-testid='cron-manager' />,
}));

vi.mock('@/renderer/pages/conversation/Preview/context/PreviewContext', () => ({
  usePreviewContext: () => ({ closePreview: () => {}, closePreviewIfScopeChanged: () => {} }),
}));

import TeamPage from '@/renderer/pages/team/TeamPage';
import {
  computeArrowStepScrollLeft,
  computeMinimalRevealScrollLeft,
} from '@/renderer/pages/team/utils/horizontalWheelScroll';

function makeSlot(slot_id: string, role: 'leader' | 'teammate' = 'teammate'): TeamAssistant {
  return {
    slot_id,
    conversation_id: `${slot_id}-conv`,
    role,
    assistant_backend: 'codex',
    assistant_name: slot_id,
    status: 'idle',
    context_reset: {
      supported: role !== 'leader',
      availability: role === 'leader' ? 'leader_not_targetable' : 'ready',
    },
    leader_context_reset:
      role === 'leader'
        ? { supported: true, availability: 'ready' }
        : { supported: false, availability: 'leader_not_targetable' },
  };
}

function makeFourSlotTeam(): TTeam {
  return {
    id: 'team-scroll-1',
    user_id: 'user-1',
    name: 'Scroll Team',
    workspace: 'L:/workspace/team-scroll',
    workspace_mode: 'shared',
    leader_assistant_id: 'lead-slot',
    created_at: 1,
    updated_at: 1,
    assistants: [makeSlot('lead-slot', 'leader'), makeSlot('worker-1'), makeSlot('worker-2'), makeSlot('worker-3')],
  };
}

function attachParallelLayoutGeometry(
  scrollContainer: HTMLElement,
  options: { clientWidth: number; columnWidth: number; initialScrollLeft?: number; rtl?: boolean }
) {
  let currentScrollLeft = options.initialScrollLeft ?? 0;
  const getColumns = () => Array.from(scrollContainer.querySelectorAll<HTMLElement>(':scope > [data-slot-id]'));

  Object.defineProperty(scrollContainer, 'clientWidth', {
    configurable: true,
    get: () => options.clientWidth,
  });
  Object.defineProperty(scrollContainer, 'scrollWidth', {
    configurable: true,
    get: () => getColumns().length * options.columnWidth,
  });
  Object.defineProperty(scrollContainer, 'scrollLeft', {
    configurable: true,
    get: () => currentScrollLeft,
    set: (next: number) => {
      if (options.rtl) {
        const maxScroll = Math.max(0, getColumns().length * options.columnWidth - options.clientWidth);
        currentScrollLeft = Math.min(0, Math.max(-maxScroll, next));
        return;
      }
      currentScrollLeft = next;
    },
  });
  scrollContainer.getBoundingClientRect = () =>
    ({
      left: 100,
      top: 0,
      right: 100 + options.clientWidth,
      bottom: 600,
      width: options.clientWidth,
      height: 600,
      x: 100,
      y: 0,
      toJSON: () => ({}),
    }) as DOMRect;

  const bindColumnRects = () => {
    const cols = getColumns();
    cols.forEach((col, index) => {
      col.getBoundingClientRect = () => {
        const initialLeft = options.rtl
          ? 100 + options.clientWidth - (index + 1) * options.columnWidth
          : 100 + index * options.columnWidth;
        const left = initialLeft - currentScrollLeft;
        return {
          left,
          top: 0,
          right: left + options.columnWidth,
          bottom: 600,
          width: options.columnWidth,
          height: 600,
          x: left,
          y: 0,
          toJSON: () => ({}),
        } as DOMRect;
      };
    });
  };
  bindColumnRects();
  return { bindColumnRects };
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

describe('TeamPage horizontal scroll & focus stability (005 + B4)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    teamGetMock.mockReset().mockResolvedValue(undefined);
    addAgentMock.mockReset();
    ensureSessionMock.mockReset().mockResolvedValue(undefined);
    for (const key of Object.keys(teamEventHandlers)) delete teamEventHandlers[key];
    latestTabsContextRef.current = null;
    localStorage.clear();
  });

  it('computes minimal reveal and arrow step geometry accurately across all viewport cases', () => {
    // 1. Already completely visible -> zero displacement
    expect(
      computeMinimalRevealScrollLeft({
        containerScrollLeft: 200,
        containerClientWidth: 900,
        containerScrollWidth: 1600,
        containerRectLeft: 100,
        itemRectLeft: 300,
        itemRectWidth: 400,
      })
    ).toBe(200);

    // 2. Clipped on the left -> shifts left just enough to align left edge
    expect(
      computeMinimalRevealScrollLeft({
        containerScrollLeft: 250,
        containerClientWidth: 900,
        containerScrollWidth: 1600,
        containerRectLeft: 100,
        itemRectLeft: -50,
        itemRectWidth: 400,
      })
    ).toBe(100);

    // 3. Offscreen on the right -> shifts right minimally to align right edge (NOT inline:start)
    expect(
      computeMinimalRevealScrollLeft({
        containerScrollLeft: 200,
        containerClientWidth: 900,
        containerScrollWidth: 1600,
        containerRectLeft: 100,
        itemRectLeft: 1100,
        itemRectWidth: 400,
      })
    ).toBe(700);

    // 4. Column wider than viewport -> aligns column left edge with viewport left
    expect(
      computeMinimalRevealScrollLeft({
        containerScrollLeft: 100,
        containerClientWidth: 350,
        containerScrollWidth: 1600,
        containerRectLeft: 0,
        itemRectLeft: 200,
        itemRectWidth: 400,
      })
    ).toBe(300);

    // 5. Arrow step still advances when next column is already visible (B4)
    expect(
      computeArrowStepScrollLeft('next', {
        containerScrollLeft: 0,
        containerClientWidth: 900,
        containerScrollWidth: 1600,
        containerRectLeft: 100,
        itemRects: [
          { left: 100, width: 400 },
          { left: 500, width: 400 },
          { left: 900, width: 400 },
          { left: 1300, width: 400 },
        ],
      })
    ).toBe(400);
  });

  it('converts vertical wheel on slot name headers into horizontal scroll without intercepting chat body or body-mounted popups, and removes scroll-snap', async () => {
    render(
      <MemoryRouter>
        <TeamPage team={makeFourSlotTeam()} />
      </MemoryRouter>
    );

    await screen.findByTestId('team-chat-view-worker-2-conv');
    const scrollContainer = screen.getByTestId('team-slots-scroll-container');
    expect(scrollContainer.style.scrollSnapType).toBe('');
    for (const slotId of ['lead-slot', 'worker-1', 'worker-2', 'worker-3']) {
      const col = scrollContainer.querySelector<HTMLElement>(`[data-slot-id="${slotId}"]`);
      expect(col?.style.scrollSnapAlign).toBe('');
    }

    attachParallelLayoutGeometry(scrollContainer, { clientWidth: 900, columnWidth: 400, initialScrollLeft: 0 });
    act(() => {
      window.dispatchEvent(new Event('resize'));
    });

    // Wheel on worker-1 top name header scrolls horizontally and prevents default
    const worker1Header = screen.getByTestId('team-slot-header-worker-1');
    const headerWheel = dispatchWheel(worker1Header, { deltaY: 160, deltaX: 0 });
    expect(headerWheel.defaultPrevented).toBe(true);
    expect(scrollContainer.scrollLeft).toBe(160);

    // Wheel inside chat message area does NOT intercept or alter horizontal scrollLeft
    const chatMessages = screen.getByTestId('team-chat-messages-worker-1');
    const bodyWheel = dispatchWheel(chatMessages, { deltaY: 180, deltaX: 0 });
    expect(bodyWheel.defaultPrevented).toBe(false);
    expect(scrollContainer.scrollLeft).toBe(160);

    // Arco popup mounted under document.body is outside header DOM subtree and never intercepted
    const popupEl = document.createElement('div');
    popupEl.className = 'arco-trigger-popup';
    document.body.appendChild(popupEl);
    try {
      const popupWheel = dispatchWheel(popupEl, { deltaY: 120, deltaX: 0 });
      expect(popupWheel.defaultPrevented).toBe(false);
      expect(scrollContainer.scrollLeft).toBe(160);
    } finally {
      popupEl.remove();
    }
  });

  it('switches focus with zero horizontal jump when clicking visible 2nd/3rd panes or focusing their SendBox', async () => {
    render(
      <MemoryRouter>
        <TeamPage team={makeFourSlotTeam()} />
      </MemoryRouter>
    );

    await screen.findByTestId('team-chat-view-worker-2-conv');
    // Wait past initial 100ms mount reveal timer
    await act(async () => {
      await new Promise((r) => setTimeout(r, 130));
    });

    const scrollContainer = screen.getByTestId('team-slots-scroll-container');
    attachParallelLayoutGeometry(scrollContainer, { clientWidth: 900, columnWidth: 400, initialScrollLeft: 220 });

    expect(screen.getByTestId('team-tab-lead-slot')).toHaveAttribute('data-active', 'true');
    expect(scrollContainer.scrollLeft).toBe(220);

    // Click inside visible 2nd pane (worker-1) -> switches active tab, keeps scrollLeft strictly at 220
    const worker1Col = scrollContainer.querySelector<HTMLElement>('[data-slot-id="worker-1"]')!;
    act(() => {
      fireEvent.pointerDown(worker1Col);
      fireEvent.click(worker1Col);
    });
    expect(screen.getByTestId('team-tab-worker-1')).toHaveAttribute('data-active', 'true');
    expect(scrollContainer.scrollLeft).toBe(220);

    // Focus SendBox inside visible 3rd pane (worker-2) -> switches active tab, keeps scrollLeft strictly at 220
    const worker2SendBox = screen.getByTestId('team-sendbox-worker-2');
    act(() => {
      fireEvent.pointerDown(worker2SendBox);
      fireEvent.focus(worker2SendBox);
    });
    expect(screen.getByTestId('team-tab-worker-2')).toHaveAttribute('data-active', 'true');
    expect(scrollContainer.scrollLeft).toBe(220);
  });

  it('uses minimal reveal for TeamTabs pills & B4 programmatic switchTab ("Tell Leader" / add member) while keeping arrow buttons stepping', async () => {
    const initialTeam = makeFourSlotTeam();
    render(
      <MemoryRouter>
        <TeamPage team={initialTeam} />
      </MemoryRouter>
    );

    await screen.findByTestId('team-chat-view-worker-3-conv');
    await act(async () => {
      await new Promise((r) => setTimeout(r, 130));
    });

    const scrollContainer = screen.getByTestId('team-slots-scroll-container');
    const { bindColumnRects } = attachParallelLayoutGeometry(scrollContainer, {
      clientWidth: 900,
      columnWidth: 400,
      initialScrollLeft: 200,
    });
    act(() => {
      window.dispatchEvent(new Event('resize'));
    });

    // 1. Clicking TeamTabs pill for worker-1 (400..800, already fully inside 200..1100) -> 0 displacement
    await act(async () => {
      fireEvent.click(screen.getByTestId('team-tab-worker-1'));
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(screen.getByTestId('team-tab-worker-1')).toHaveAttribute('data-active', 'true');
    expect(scrollContainer.scrollLeft).toBe(200);

    // 2. Clicking TeamTabs pill for offscreen worker-3 (1200..1600) -> minimal shift to 700 (NOT 1200 inline:start)
    await act(async () => {
      fireEvent.click(screen.getByTestId('team-tab-worker-3'));
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(screen.getByTestId('team-tab-worker-3')).toHaveAttribute('data-active', 'true');
    expect(scrollContainer.scrollLeft).toBe(700);

    // 3. B4 programmatic switchTab("lead-slot") (e.g. TeamAddMemberPopover "Tell Leader") -> minimally reveals lead-slot (0..400 -> scrollLeft = 0)
    expect(latestTabsContextRef.current).not.toBeNull();
    act(() => {
      latestTabsContextRef.current!.switchTab('lead-slot');
    });
    expect(screen.getByTestId('team-tab-lead-slot')).toHaveAttribute('data-active', 'true');
    expect(scrollContainer.scrollLeft).toBe(0);

    // 4. B4 floating right/left arrows step horizontally even when adjacent column is already visible
    act(() => {
      window.dispatchEvent(new Event('resize'));
    });
    const rightArrow = screen.getByTestId('team-scroll-arrow-right');
    act(() => {
      fireEvent.click(rightArrow);
    });
    expect(scrollContainer.scrollLeft).toBe(400);

    const leftArrow = screen.getByTestId('team-scroll-arrow-left');
    act(() => {
      fireEvent.click(leftArrow);
    });
    expect(scrollContainer.scrollLeft).toBe(0);

    // 5. B4 programmatic addAssistant + switchTab(created.slot_id) reveals newly spawned offscreen member
    const newSlot = makeSlot('worker-4');
    addAgentMock.mockResolvedValueOnce(newSlot);
    teamGetMock.mockResolvedValueOnce({
      ...initialTeam,
      assistants: [...initialTeam.assistants, newSlot],
    });

    await act(async () => {
      const created = await latestTabsContextRef.current!.addAssistant!({
        role: 'teammate',
        assistant_name: 'worker-4',
        assistant_id: 'ast-4',
      });
      latestTabsContextRef.current!.switchTab(created.slot_id);
    });
    bindColumnRects();
    await waitFor(() => {
      expect(scrollContainer.querySelector('[data-slot-id="worker-4"]')).not.toBeNull();
    });
    // Trigger effect/reveal check once DOM column has geometry
    act(() => {
      latestTabsContextRef.current!.switchTab('lead-slot');
    });
    expect(scrollContainer.scrollLeft).toBe(0);
    act(() => {
      latestTabsContextRef.current!.switchTab('worker-4');
    });
    // worker-4 is 1600..2000 -> minimal reveal with 900px viewport is 2000 - 900 = 1100
    expect(scrollContainer.scrollLeft).toBe(1100);
  });

  it('supports negative RTL scrollLeft coordinates under fa-IR for header wheel, offscreen tab reveal, and arrow buttons', async () => {
    const previousDir = document.documentElement.dir;
    const previousLang = document.documentElement.lang;
    document.documentElement.dir = 'rtl';
    document.documentElement.lang = 'fa-IR';

    try {
      // 1. Pure RTL geometry checks (scrollLeft range [-700, 0])
      expect(
        computeMinimalRevealScrollLeft({
          containerScrollLeft: 0,
          containerClientWidth: 900,
          containerScrollWidth: 1600,
          containerRectLeft: 100,
          itemRectLeft: -600,
          itemRectWidth: 400,
          isRtl: true,
        })
      ).toBe(-700);

      expect(
        computeMinimalRevealScrollLeft({
          containerScrollLeft: -700,
          containerClientWidth: 900,
          containerScrollWidth: 1600,
          containerRectLeft: 100,
          itemRectLeft: 1300,
          itemRectWidth: 400,
          isRtl: true,
        })
      ).toBe(0);

      expect(
        computeArrowStepScrollLeft('next', {
          containerScrollLeft: 0,
          containerClientWidth: 900,
          containerScrollWidth: 1600,
          containerRectLeft: 100,
          isRtl: true,
          itemRects: [
            { left: 600, width: 400 },
            { left: 200, width: 400 },
            { left: -200, width: 400 },
            { left: -600, width: 400 },
          ],
        })
      ).toBe(-400);

      // 2. DOM integration under <html dir="rtl" lang="fa-IR">
      render(
        <MemoryRouter>
          <TeamPage team={{ ...makeFourSlotTeam(), id: 'team-scroll-rtl' }} />
        </MemoryRouter>
      );

      await screen.findByTestId('team-chat-view-worker-3-conv');
      await act(async () => {
        await new Promise((r) => setTimeout(r, 130));
      });

      const scrollContainer = screen.getByTestId('team-slots-scroll-container');
      attachParallelLayoutGeometry(scrollContainer, {
        clientWidth: 900,
        columnWidth: 400,
        initialScrollLeft: 0,
        rtl: true,
      });
      act(() => {
        window.dispatchEvent(new Event('resize'));
      });

      // Header wheel down advances leftward into negative RTL scrollLeft; wheel up returns toward 0
      const worker1Header = screen.getByTestId('team-slot-header-worker-1');
      const downWheel = dispatchWheel(worker1Header, { deltaY: 160, deltaX: 0 });
      expect(downWheel.defaultPrevented).toBe(true);
      expect(scrollContainer.scrollLeft).toBe(-160);

      const upWheel = dispatchWheel(worker1Header, { deltaY: -100, deltaX: 0 });
      expect(upWheel.defaultPrevented).toBe(true);
      expect(scrollContainer.scrollLeft).toBe(-60);

      // Clicking offscreen worker-3 pill reveals it on the left at -700
      await act(async () => {
        fireEvent.click(screen.getByTestId('team-tab-worker-3'));
        await new Promise((r) => setTimeout(r, 20));
      });
      expect(scrollContainer.scrollLeft).toBe(-700);

      // Clicking right arrow returns toward inline-start (rightward -> -400 -> 0)
      const rightArrow = screen.getByTestId('team-scroll-arrow-right');
      act(() => {
        fireEvent.click(rightArrow);
      });
      expect(scrollContainer.scrollLeft).toBe(-400);

      // Clicking left arrow steps leftward again (-400 -> -700)
      const leftArrow = screen.getByTestId('team-scroll-arrow-left');
      act(() => {
        fireEvent.click(leftArrow);
      });
      expect(scrollContainer.scrollLeft).toBe(-700);
    } finally {
      document.documentElement.dir = previousDir;
      document.documentElement.lang = previousLang;
    }
  });

  it('keeps left/right scroll arrows below the 40px slot header so narrow 3-slot parallel fullscreen toggle stays clickable (020)', async () => {
    const threeSlotTeam: TTeam = {
      ...makeFourSlotTeam(),
      id: 'team-scroll-narrow-020',
      assistants: [makeSlot('lead-slot', 'leader'), makeSlot('worker-1'), makeSlot('worker-2')],
    };

    render(
      <MemoryRouter>
        <TeamPage team={threeSlotTeam} />
      </MemoryRouter>
    );

    await screen.findByTestId('team-chat-view-worker-2-conv');
    await act(async () => {
      await new Promise((r) => setTimeout(r, 130));
    });

    // Default parallel view: 3 slots * 400px = 1200px in a 400px narrow content pane -> showRightArrow = true.
    const scrollContainer = screen.getByTestId('team-slots-scroll-container');
    attachParallelLayoutGeometry(scrollContainer, { clientWidth: 400, columnWidth: 400, initialScrollLeft: 0 });
    expect(scrollContainer.clientWidth).toBe(400);
    expect(scrollContainer.scrollWidth).toBe(1200);
    act(() => {
      window.dispatchEvent(new Event('resize'));
    });

    const leaderHeader = screen.getByTestId('team-slot-header-lead-slot');
    const fullscreenToggle = screen.getByTestId('team-slot-fullscreen-toggle-lead-slot');
    const rightArrow = screen.getByTestId('team-scroll-arrow-right');

    // Compile the actual rendered UnoCSS utility classes from uno.config.ts so getComputedStyle reflects real layout rules.
    const uno = await createGenerator(unoConfig);
    const { css } = await uno.generate([leaderHeader.className, rightArrow.className].join(' '), {
      preflights: false,
    });
    const styleEl = document.createElement('style');
    styleEl.textContent = css;
    document.head.appendChild(styleEl);

    try {
      // 1. Right scroll arrow starts at top-40px (not top-0), strictly below the 40px slot header.
      expect(rightArrow).toHaveClass('top-40px');
      expect(rightArrow).not.toHaveClass('top-0');

      const headerStyle = window.getComputedStyle(leaderHeader);
      const rightArrowStyle = window.getComputedStyle(rightArrow);
      const headerHeight = Number.parseFloat(headerStyle.height);
      const rightArrowTop = Number.parseFloat(rightArrowStyle.top);
      const rightArrowWidth = Number.parseFloat(rightArrowStyle.width);
      expect(headerHeight).toBe(40);
      expect(rightArrowTop).toBe(40);
      expect(rightArrowTop).toBeGreaterThanOrEqual(headerHeight);
      expect(rightArrowWidth).toBe(48);

      // 2. Geometric hit-test in 400x600 narrow parallel view: y < 40 on header right (fullscreen button center)
      //    must NOT hit team-scroll-arrow-right, while chat body area (y >= 40) still hits the arrow.
      const containerWidth = 400;
      const containerHeight = 600;
      const hitsRightArrow = (x: number, y: number) =>
        x >= containerWidth - rightArrowWidth && x <= containerWidth && y >= rightArrowTop && y <= containerHeight;

      expect(hitsRightArrow(376, 19.5)).toBe(false);
      expect(hitsRightArrow(376, 39)).toBe(false);
      expect(hitsRightArrow(376, 300)).toBe(true);

      // 3. Clicking leader fullscreen toggle enters single-column fullscreen without triggering horizontal scroll.
      act(() => {
        fireEvent.click(fullscreenToggle);
      });
      expect(screen.queryByTestId('team-slots-scroll-container')).not.toBeInTheDocument();
      expect(screen.getByTestId('team-slot-header-lead-slot')).toBeInTheDocument();
      expect(screen.queryByTestId('team-slot-header-worker-1')).not.toBeInTheDocument();
      expect(localStorage.getItem('team-view-mode-team-scroll-narrow-020')).toBe('single');

      // 4. Switching back to parallel view keeps body-area right scroll arrow working for horizontal scrolling.
      act(() => {
        fireEvent.click(screen.getByTestId('team-slot-fullscreen-toggle-lead-slot'));
      });
      const returnedContainer = screen.getByTestId('team-slots-scroll-container');
      expect(localStorage.getItem('team-view-mode-team-scroll-narrow-020')).toBe('parallel');
      attachParallelLayoutGeometry(returnedContainer, { clientWidth: 400, columnWidth: 400, initialScrollLeft: 0 });
      act(() => {
        fireEvent.scroll(returnedContainer);
      });

      const returnedRightArrow = screen.getByTestId('team-scroll-arrow-right');
      expect(returnedRightArrow).toHaveClass('top-40px');
      expect(returnedRightArrow).not.toHaveClass('top-0');

      act(() => {
        fireEvent.click(returnedRightArrow);
      });
      expect(returnedContainer.scrollLeft).toBe(400);

      // 5. After scrolling right, left scroll arrow also stays below the 40px header (top-40px, not top-0) and steps back.
      const leftArrow = screen.getByTestId('team-scroll-arrow-left');
      expect(leftArrow).toHaveClass('top-40px');
      expect(leftArrow).not.toHaveClass('top-0');

      const { css: leftCss } = await uno.generate(leftArrow.className, { preflights: false });
      styleEl.textContent += `\n${leftCss}`;
      const leftArrowStyle = window.getComputedStyle(leftArrow);
      const leftArrowTop = Number.parseFloat(leftArrowStyle.top);
      const leftArrowWidth = Number.parseFloat(leftArrowStyle.width);
      expect(leftArrowTop).toBe(40);
      expect(leftArrowTop).toBeGreaterThanOrEqual(headerHeight);
      expect(leftArrowWidth).toBe(48);

      const hitsLeftArrow = (x: number, y: number) =>
        x >= 0 && x <= leftArrowWidth && y >= leftArrowTop && y <= containerHeight;
      expect(hitsLeftArrow(24, 19.5)).toBe(false);
      expect(hitsLeftArrow(24, 39)).toBe(false);
      expect(hitsLeftArrow(24, 300)).toBe(true);

      act(() => {
        fireEvent.click(leftArrow);
      });
      expect(returnedContainer.scrollLeft).toBe(0);
    } finally {
      styleEl.remove();
    }
  });
});
