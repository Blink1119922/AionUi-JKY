import React from 'react';
import '@arco-design/web-react/es/_util/react-19-adapter';
import '@arco-design/web-react/lib/_util/react-19-adapter';
import { act, render, renderHook, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Modal } from '@arco-design/web-react';
import { MemoryRouter } from 'react-router-dom';
import { SWRConfig } from 'swr';
import type { TChatConversation } from '@/common/config/storage';
import type { TeamAssistant, TTeam } from '@/common/types/team/teamTypes';
import { BackendHttpError } from '@/common/adapter/httpBridge';

const {
  teamGetMock,
  setDeputyMock,
  selfResetAgentContextMock,
  getRunStateMock,
  ensureSessionMock,
  teamEventHandlers,
  makeTeamEventChannel,
  messageSuccessMock,
  messageWarningMock,
  messageErrorMock,
} = vi.hoisted(() => {
  const handlers: Record<string, Array<(event: unknown) => void>> = {};
  const makeChannel = (name: string) => ({
    on: vi.fn((handler: (event: unknown) => void) => {
      handlers[name] = [...(handlers[name] ?? []), handler];
      return vi.fn();
    }),
  });
  return {
    teamGetMock: vi.fn(),
    setDeputyMock: vi.fn(),
    selfResetAgentContextMock: vi.fn(),
    getRunStateMock: vi.fn(async () => ({ session_generation: null, active_run: null, slot_work: [] })),
    ensureSessionMock: vi.fn(async () => undefined),
    teamEventHandlers: handlers,
    makeTeamEventChannel: makeChannel,
    messageSuccessMock: vi.fn(),
    messageWarningMock: vi.fn(),
    messageErrorMock: vi.fn(),
  };
});

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: Record<string, unknown>) => {
      let template = (options?.defaultValue as string | undefined) ?? key;
      if (options) {
        for (const [k, v] of Object.entries(options)) {
          if (k === 'defaultValue') continue;
          template = template.replace(new RegExp(`\\{\\{${k}\\}\\}`, 'g'), String(v));
        }
      }
      return template;
    },
    i18n: { language: 'zh-CN' },
  }),
}));

vi.mock('@arco-design/web-react', async () => {
  const actual = await vi.importActual<typeof import('@arco-design/web-react')>('@arco-design/web-react');
  return {
    ...actual,
    Message: {
      success: messageSuccessMock,
      info: vi.fn(),
      warning: messageWarningMock,
      error: messageErrorMock,
      useMessage: () => [null, null],
    },
  };
});

vi.mock('@/renderer/hooks/context/AuthContext', () => ({ useAuth: () => ({ user: { id: 'user-1' } }) }));
vi.mock('@/renderer/hooks/context/LayoutContext', () => ({ useLayoutContext: () => ({ isMobile: false }) }));

vi.mock('@/common', () => ({
  ipcBridge: {
    team: {
      get: { invoke: (...args: unknown[]) => teamGetMock(...args) },
      renameTeam: { invoke: vi.fn() },
      setDeputy: { invoke: (...args: unknown[]) => setDeputyMock(...args) },
      addAgent: { invoke: vi.fn() },
      removeAgent: { invoke: vi.fn() },
      attachAgent: { invoke: vi.fn(async () => undefined) },
      resetAgentContext: { invoke: vi.fn() },
      selfResetAgentContext: { invoke: (...args: unknown[]) => selfResetAgentContextMock(...args) },
      retryAgentContextHandoff: { invoke: vi.fn() },
      skipAgentContextHandoff: { invoke: vi.fn() },
      pauseSlotWork: { invoke: vi.fn() },
      getRunState: { invoke: (...args: unknown[]) => getRunStateMock(...args) },
      activeLease: { invoke: vi.fn(async () => ({ renewed_count: 2 })) },
      ensureSession: { invoke: (...args: unknown[]) => ensureSessionMock(...args) },
      agentStatusChanged: makeTeamEventChannel('agentStatusChanged'),
      agentSpawned: makeTeamEventChannel('agentSpawned'),
      agentRemoved: makeTeamEventChannel('agentRemoved'),
      agentRenamed: makeTeamEventChannel('agentRenamed'),
      agentRuntimeStatusChanged: makeTeamEventChannel('agentRuntimeStatusChanged'),
      agentGovernanceChanged: makeTeamEventChannel('agentGovernanceChanged'),
      deputyChanged: makeTeamEventChannel('deputyChanged'),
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
    acpConversation: {
      responseStream: makeTeamEventChannel('acpResponseStream'),
      getConfigOptions: { invoke: vi.fn(async () => ({ config_options: [] })) },
      setConfigOption: { invoke: vi.fn(async () => ({ config_options: [] })) },
    },
    realtime: { reconnected: makeTeamEventChannel('reconnected') },
  },
}));

vi.mock('@/renderer/pages/conversation/utils/conversationCache', () => ({
  getConversationOrNull: vi.fn(async (id: string) => {
    const isAionrsConv = id.includes('aionrs');
    return {
      id,
      type: isAionrsConv ? 'aionrs' : 'antigravity',
      name: id,
      created_at: 1,
      modified_at: 1,
      extra: { backend: isAionrsConv ? 'aionrs' : 'antigravity' },
    };
  }),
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

vi.mock('@/renderer/pages/conversation/platforms/aionrs/AionrsModelSelector', () => ({
  __esModule: true,
  default: () => <div data-testid='mock-aionrs-model-selector' />,
}));

vi.mock('@/renderer/hooks/agent/useAcpConfigOptions', async () => {
  const actual = await vi.importActual<typeof import('@/renderer/hooks/agent/useAcpConfigOptions')>(
    '@/renderer/hooks/agent/useAcpConfigOptions'
  );
  return { ...actual, revalidateAcpConfigOptions: vi.fn(async () => undefined) };
});

vi.mock('@/renderer/pages/team/components/TeamChatView', () => ({
  __esModule: true,
  default: ({ conversation: c }: { conversation: TChatConversation }) => <div data-testid={`chat-view-${c.id}`} />,
}));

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
import { useTeamSession } from '@/renderer/pages/team/hooks/useTeamSession';

function makeDeputyTeam(overrides?: Partial<TTeam>): TTeam {
  return {
    id: 'team-deputy-022',
    user_id: 'user-1',
    name: 'Deputy Team',
    workspace: 'L:/workspace/team-deputy',
    workspace_mode: 'shared',
    leader_assistant_id: 'lead-slot',
    created_at: 1,
    updated_at: 1,
    assistants: [
      {
        slot_id: 'lead-slot',
        conversation_id: 'lead-conv',
        role: 'leader',
        deputy: false,
        assistant_backend: 'antigravity',
        assistant_name: 'Main Leader',
        status: 'idle',
        context_reset: { supported: false, availability: 'leader_not_targetable' },
        leader_context_reset: { supported: true, availability: 'ready' },
      },
      {
        slot_id: 'worker-a',
        conversation_id: 'worker-a-conv',
        role: 'teammate',
        deputy: false,
        assistant_backend: 'codex',
        assistant_name: 'Alice',
        status: 'idle',
        context_reset: { supported: true, availability: 'ready' },
      },
      {
        slot_id: 'worker-b',
        conversation_id: 'worker-b-conv',
        role: 'teammate',
        deputy: false,
        assistant_backend: 'claude',
        assistant_name: 'Bob',
        status: 'idle',
        context_reset: { supported: true, availability: 'ready' },
      },
    ],
    ...overrides,
  };
}

function withDeputySlot(team: TTeam, deputySlotId: string | null): TTeam {
  const assistants: TeamAssistant[] = team.assistants.map((a) => ({
    ...a,
    deputy: a.role !== 'leader' && a.slot_id === deputySlotId,
  }));
  return {
    ...team,
    assistants,
    agents: assistants,
  };
}

function SwrTestWrapper({ children }: { children: React.ReactNode }) {
  return <SWRConfig value={{ provider: () => new Map() }}>{children}</SWRConfig>;
}

function renderTeamPage(team: TTeam) {
  return render(
    <SwrTestWrapper>
      <MemoryRouter>
        <TeamPage team={team} />
      </MemoryRouter>
    </SwrTestWrapper>
  );
}

async function clickWhenReady(user: ReturnType<typeof userEvent.setup>, findTarget: () => HTMLElement) {
  const target = await waitFor(() => {
    const element = findTarget();
    expect(element).toBeEnabled();
    expect(element.closest('[aria-disabled="true"]')).toBeNull();
    for (let ancestor: HTMLElement | null = element; ancestor; ancestor = ancestor.parentElement) {
      expect(getComputedStyle(ancestor).pointerEvents).not.toBe('none');
    }
    return element;
  });
  await user.click(target);
}

async function openSlotActionsMenu(user: ReturnType<typeof userEvent.setup>, slotId: string) {
  await clickWhenReady(user, () =>
    within(screen.getByTestId(`team-slot-header-${slotId}`)).getByTestId(`team-agent-actions-trigger-${slotId}`)
  );
}

vi.setConfig({ testTimeout: 30_000 });

describe('TeamPage deputy leader menu, badge, errors, and WS sync (022)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    teamGetMock.mockReset().mockResolvedValue(undefined);
    setDeputyMock.mockReset();
    selfResetAgentContextMock.mockReset();
    getRunStateMock.mockReset().mockResolvedValue({ session_generation: null, active_run: null, slot_work: [] });
    ensureSessionMock.mockReset().mockResolvedValue(undefined);
    for (const key of Object.keys(teamEventHandlers)) delete teamEventHandlers[key];
    localStorage.clear();
  });

  afterEach(() => {
    Modal.destroyAll();
    vi.resetAllMocks();
  });

  it('sets deputy directly, confirms before replacing deputy A with B, unsets deputy, and hides the option on main leader', async () => {
    const user = userEvent.setup();
    const initialTeam = makeDeputyTeam();
    let serverTeam = initialTeam;

    teamGetMock.mockImplementation(async () => serverTeam);
    setDeputyMock.mockImplementation(async ({ slot_id }: { team_id: string; slot_id: string | null }) => {
      serverTeam = withDeputySlot(serverTeam, slot_id);
      return serverTeam;
    });

    renderTeamPage(initialTeam);
    await screen.findByTestId('chat-view-worker-b-conv');

    // Main leader three-dot menu must NEVER show deputy action.
    await openSlotActionsMenu(user, 'lead-slot');
    expect(await screen.findByTestId('team-agent-action-context-reset-lead-slot')).toBeInTheDocument();
    expect(screen.queryByTestId('team-agent-action-deputy-lead-slot')).not.toBeInTheDocument();

    // 1. Set Alice as deputy (no existing deputy -> immediate API call without modal).
    await openSlotActionsMenu(user, 'worker-a');
    await clickWhenReady(user, () => {
      const item = screen.getByTestId('team-agent-action-deputy-worker-a');
      expect(item).toHaveTextContent('Set as Deputy Leader');
      return item;
    });

    await waitFor(() => expect(messageSuccessMock).toHaveBeenCalledWith('Set Alice as Deputy Leader.'));
    expect(setDeputyMock).toHaveBeenNthCalledWith(1, { team_id: 'team-deputy-022', slot_id: 'worker-a' });

    // Alice now displays deputy badge in header & tab pill (keeping data-team-tab-role="teammate").
    const aliceHeader = screen.getByTestId('team-slot-header-worker-a');
    expect(within(aliceHeader).getByTestId('team-deputy-badge')).toBeInTheDocument();
    const aliceTab = screen.getByTestId('team-tab-worker-a');
    expect(aliceTab).toHaveAttribute('data-team-tab-role', 'teammate');
    expect(aliceTab).toHaveAttribute('data-team-tab-duty', 'deputy');
    expect(within(aliceTab).getByTestId('team-deputy-badge')).toBeInTheDocument();
    expect(within(screen.getByTestId('team-slot-header-lead-slot')).queryByTestId('team-deputy-badge')).toBeNull();

    // Reopening Alice's menu now shows "Remove Deputy Leader".
    await openSlotActionsMenu(user, 'worker-a');
    expect(await screen.findByTestId('team-agent-action-deputy-worker-a')).toHaveTextContent('Remove Deputy Leader');

    // 2. Click "Set as Deputy Leader" on Bob while Alice is deputy -> opens replacement confirmation modal.
    await openSlotActionsMenu(user, 'worker-b');
    await clickWhenReady(user, () => {
      const item = screen.getByTestId('team-agent-action-deputy-worker-b');
      expect(item).toHaveTextContent('Set as Deputy Leader');
      return item;
    });

    expect(
      await screen.findByText(
        'Alice is currently the Deputy Leader. Switch Deputy Leader to Bob? Alice will return to a regular teammate.'
      )
    ).toBeInTheDocument();

    // Cancel aborts without issuing a second request.
    await clickWhenReady(user, () => screen.getByRole('button', { name: 'common.cancel' }));
    expect(setDeputyMock).toHaveBeenCalledTimes(1);

    // Confirm switches deputy from Alice to Bob.
    await openSlotActionsMenu(user, 'worker-b');
    await clickWhenReady(user, () => screen.getByTestId('team-agent-action-deputy-worker-b'));
    await clickWhenReady(user, () => screen.getByRole('button', { name: 'Switch Deputy' }));

    await waitFor(() =>
      expect(messageSuccessMock).toHaveBeenCalledWith(
        'Switched Deputy Leader to Bob (Alice returned to regular teammate).'
      )
    );
    expect(setDeputyMock).toHaveBeenNthCalledWith(2, { team_id: 'team-deputy-022', slot_id: 'worker-b' });

    expect(within(screen.getByTestId('team-slot-header-worker-a')).queryByTestId('team-deputy-badge')).toBeNull();
    expect(screen.getByTestId('team-tab-worker-a')).not.toHaveAttribute('data-team-tab-duty');
    expect(
      within(screen.getByTestId('team-slot-header-worker-b')).getByTestId('team-deputy-badge')
    ).toBeInTheDocument();
    expect(screen.getByTestId('team-tab-worker-b')).toHaveAttribute('data-team-tab-role', 'teammate');
    expect(screen.getByTestId('team-tab-worker-b')).toHaveAttribute('data-team-tab-duty', 'deputy');

    // 3. Unset Bob directly -> sends slot_id: null and clears badge + tab duty attribute.
    await openSlotActionsMenu(user, 'worker-b');
    await clickWhenReady(user, () => {
      const item = screen.getByTestId('team-agent-action-deputy-worker-b');
      expect(item).toHaveTextContent('Remove Deputy Leader');
      return item;
    });

    await waitFor(() => expect(messageSuccessMock).toHaveBeenCalledWith('Removed Deputy Leader role from Bob.'));
    expect(setDeputyMock).toHaveBeenNthCalledWith(3, { team_id: 'team-deputy-022', slot_id: null });
    expect(within(screen.getByTestId('team-slot-header-worker-b')).queryByTestId('team-deputy-badge')).toBeNull();
    expect(screen.getByTestId('team-tab-worker-b')).not.toHaveAttribute('data-team-tab-duty');
  });

  it('shows three-dot deputy action for aionrs teammates even when ACP reconnect and context reset are unsupported', async () => {
    const user = userEvent.setup();
    const aionrsTeam = makeDeputyTeam({
      id: 'team-aionrs-deputy',
      assistants: [
        {
          slot_id: 'lead-aionrs',
          conversation_id: 'lead-aionrs-conv',
          role: 'leader',
          deputy: false,
          assistant_backend: 'aionrs',
          assistant_name: 'AionRS Lead',
          status: 'idle',
          context_reset: { supported: false, availability: 'leader_not_targetable' },
          leader_context_reset: { supported: false, availability: 'unsupported' },
        },
        {
          slot_id: 'worker-aionrs',
          conversation_id: 'worker-aionrs-conv',
          role: 'teammate',
          deputy: false,
          assistant_backend: 'aionrs',
          assistant_name: 'AionRS Worker',
          status: 'idle',
          context_reset: { supported: false, availability: 'unsupported' },
        },
      ],
    });
    let serverTeam = aionrsTeam;
    teamGetMock.mockImplementation(async () => serverTeam);
    setDeputyMock.mockImplementation(async ({ slot_id }: { team_id: string; slot_id: string | null }) => {
      serverTeam = withDeputySlot(serverTeam, slot_id);
      return serverTeam;
    });

    renderTeamPage(aionrsTeam);
    await screen.findByTestId('chat-view-worker-aionrs-conv');

    // AionRS leader has no actions trigger; AionRS non-resettable teammate DOES have trigger for deputy toggle.
    expect(screen.queryByTestId('team-agent-actions-trigger-lead-aionrs')).not.toBeInTheDocument();
    expect(screen.getByTestId('team-agent-actions-trigger-worker-aionrs')).toBeInTheDocument();

    await openSlotActionsMenu(user, 'worker-aionrs');
    await clickWhenReady(user, () => {
      const item = screen.getByTestId('team-agent-action-deputy-worker-aionrs');
      expect(item).toHaveTextContent('Set as Deputy Leader');
      expect(screen.queryByTestId('team-agent-action-reconnect-worker-aionrs')).not.toBeInTheDocument();
      expect(screen.queryByTestId('team-agent-action-context-reset-worker-aionrs')).not.toBeInTheDocument();
      return item;
    });
    await waitFor(() =>
      expect(setDeputyMock).toHaveBeenCalledWith({ team_id: 'team-aionrs-deputy', slot_id: 'worker-aionrs' })
    );
    expect(
      await within(screen.getByTestId('team-slot-header-worker-aionrs')).findByTestId('team-deputy-badge')
    ).toBeInTheDocument();
    expect(screen.getByTestId('team-tab-worker-aionrs')).toHaveAttribute('data-team-tab-duty', 'deputy');
  });

  it('prevents re-entry while setDeputy is in flight and surfaces localized toasts for 409 awaiting-reset and 422 invalid errors', async () => {
    const user = userEvent.setup();
    const initialTeam = makeDeputyTeam({ id: 'team-deputy-errors' });
    let resolveInFlight: ((value: TTeam) => void) | null = null;

    teamGetMock.mockResolvedValue(initialTeam);

    setDeputyMock
      .mockImplementationOnce(
        () =>
          new Promise<TTeam>((resolve) => {
            resolveInFlight = resolve;
          })
      )
      .mockRejectedValueOnce(
        new BackendHttpError({
          method: 'PUT',
          path: '/api/teams/team-deputy-errors/deputy',
          status: 409,
          body: { code: 'TEAM_DEPUTY_TARGET_AWAITING_RESET', error: 'member is awaiting context reset' },
        })
      )
      .mockRejectedValueOnce(
        new BackendHttpError({
          method: 'PUT',
          path: '/api/teams/team-deputy-errors/deputy',
          status: 422,
          body: { code: 'TEAM_DEPUTY_TARGET_INVALID', error: 'invalid target' },
        })
      );

    renderTeamPage(initialTeam);
    await screen.findByTestId('chat-view-worker-b-conv');

    // Start in-flight deputy update on Alice -> Alice trigger shows loading & Bob's deputy item is disabled.
    await openSlotActionsMenu(user, 'worker-a');
    await clickWhenReady(user, () => screen.getByTestId('team-agent-action-deputy-worker-a'));

    const aliceTrigger = screen.getByTestId('team-agent-actions-trigger-worker-a');
    await waitFor(() => expect(aliceTrigger).toHaveClass('arco-btn-loading'));

    await openSlotActionsMenu(user, 'worker-b');
    const bobItemWhileLoading = await screen.findByTestId('team-agent-action-deputy-worker-b');
    expect(bobItemWhileLoading).toHaveClass('arco-dropdown-menu-disabled');
    expect(setDeputyMock).toHaveBeenCalledTimes(1);

    // Resolve first request -> loading clears cleanly.
    await act(async () => {
      resolveInFlight?.(initialTeam);
    });
    await waitFor(() => expect(aliceTrigger).not.toHaveClass('arco-btn-loading'));

    // 409 TEAM_DEPUTY_TARGET_AWAITING_RESET -> localized awaiting-reset toast.
    await openSlotActionsMenu(user, 'worker-a');
    await clickWhenReady(user, () => screen.getByTestId('team-agent-action-deputy-worker-a'));
    await waitFor(() => expect(messageErrorMock).toHaveBeenCalledWith('team.deputy.errorAwaitingReset'));
    await waitFor(() => expect(aliceTrigger).not.toHaveClass('arco-btn-loading'));

    // 422 TEAM_DEPUTY_TARGET_INVALID -> localized invalid target toast.
    await openSlotActionsMenu(user, 'worker-b');
    await clickWhenReady(user, () => screen.getByTestId('team-agent-action-deputy-worker-b'));
    await waitFor(() => expect(messageErrorMock).toHaveBeenCalledWith('team.deputy.errorTargetInvalid'));
  });

  it('syncs deputy badge and tab attributes on team.deputyChanged WS events while ignoring other teams', async () => {
    const initialTeam = makeDeputyTeam({ id: 'team-deputy-ws' });
    const updatedTeam = withDeputySlot(initialTeam, 'worker-a');
    teamGetMock.mockResolvedValueOnce(initialTeam).mockResolvedValueOnce(updatedTeam);

    renderTeamPage(initialTeam);
    await screen.findByTestId('chat-view-worker-a-conv');
    await waitFor(() => expect(teamGetMock).toHaveBeenCalledTimes(1));

    // Other team's event must be ignored.
    act(() => {
      for (const handler of teamEventHandlers.deputyChanged ?? []) {
        handler({ team_id: 'other-team', deputy_slot_id: 'worker-a', previous_slot_id: null });
      }
    });
    expect(teamGetMock).toHaveBeenCalledTimes(1);
    expect(within(screen.getByTestId('team-slot-header-worker-a')).queryByTestId('team-deputy-badge')).toBeNull();

    // Matching team_id event triggers mutateTeam() and updates header + tab pill.
    act(() => {
      for (const handler of teamEventHandlers.deputyChanged ?? []) {
        handler({ team_id: 'team-deputy-ws', deputy_slot_id: 'worker-a', previous_slot_id: null });
      }
    });

    await waitFor(() => expect(teamGetMock).toHaveBeenCalledTimes(2));
    expect(
      await within(screen.getByTestId('team-slot-header-worker-a')).findByTestId('team-deputy-badge')
    ).toBeInTheDocument();
    expect(screen.getByTestId('team-tab-worker-a')).toHaveAttribute('data-team-tab-role', 'teammate');
    expect(screen.getByTestId('team-tab-worker-a')).toHaveAttribute('data-team-tab-duty', 'deputy');
  });

  it('preserves 020 narrow-viewport header geometry for long-named deputies and keeps leader reset modal unchanged (Route A)', async () => {
    const user = userEvent.setup();
    const team = makeDeputyTeam({ id: 'team-deputy-020' });
    team.assistants[1] = {
      ...team.assistants[1]!,
      deputy: true,
      assistant_name: 'Super Long Deputy Leader Assistant Name That Must Truncate Cleanly In Narrow Columns',
    };

    renderTeamPage(team);
    await screen.findByTestId('chat-view-worker-a-conv');

    const deputyHeader = screen.getByTestId('team-slot-header-worker-a');
    const deputyActionsBar = screen.getByTestId('team-slot-header-actions-worker-a');
    const deputyBadge = within(deputyHeader).getByTestId('team-deputy-badge');
    const identityContainer = deputyBadge.parentElement as HTMLElement;

    expect(deputyHeader.className).toContain('min-w-0');
    expect(identityContainer.className).toContain('min-w-0');
    expect(identityContainer.className).toContain('overflow-hidden');
    expect(deputyActionsBar.className).toContain('min-w-0');
    expect(deputyActionsBar.className).toContain('shrink');
    expect(within(deputyActionsBar).getByTestId('cron-manager')).toBeVisible();
    expect(within(deputyActionsBar).getByTestId('model-worker-a-conv')).toBeVisible();
    expect(within(deputyActionsBar).getByTestId('team-agent-actions-trigger-worker-a')).toBeVisible();
    expect(within(deputyActionsBar).getByTestId('team-slot-fullscreen-toggle-worker-a')).toBeVisible();

    // Route A: leader's Start new context confirm modal remains unchanged (no auto-continue checkbox).
    await openSlotActionsMenu(user, 'lead-slot');
    await clickWhenReady(user, () => screen.getByTestId('team-agent-action-context-reset-lead-slot'));
    expect(await screen.findByText('team.agentActions.contextReset.leaderConfirmContent')).toBeInTheDocument();
    expect(screen.queryByRole('checkbox')).not.toBeInTheDocument();
  });

  it('does not let a delayed Alice PUT response overwrite a newer Bob WS + GET roster snapshot', async () => {
    const user = userEvent.setup();
    const initialTeam = makeDeputyTeam({ id: 'team-deputy-out-of-order' });
    const teamWithAlice = withDeputySlot(initialTeam, 'worker-a');
    const teamWithBob = withDeputySlot(initialTeam, 'worker-b');
    let serverTeam = initialTeam;
    let resolveAlicePut: ((value: TTeam) => void) | null = null;

    teamGetMock.mockImplementation(async () => serverTeam);
    setDeputyMock.mockImplementationOnce(
      () =>
        new Promise<TTeam>((resolve) => {
          resolveAlicePut = resolve;
        })
    );

    renderTeamPage(initialTeam);
    await screen.findByTestId('chat-view-worker-b-conv');
    await waitFor(() => expect(teamGetMock).toHaveBeenCalledTimes(1));

    // 1. Trigger PUT for Alice and keep its HTTP response suspended in flight.
    await openSlotActionsMenu(user, 'worker-a');
    await clickWhenReady(user, () => screen.getByTestId('team-agent-action-deputy-worker-a'));
    await waitFor(() =>
      expect(setDeputyMock).toHaveBeenCalledWith({ team_id: 'team-deputy-out-of-order', slot_id: 'worker-a' })
    );
    expect(resolveAlicePut).toBeTypeOf('function');

    // 2. Another client updates deputy to Bob; server persists Bob and pushes team.deputyChanged.
    serverTeam = teamWithBob;
    act(() => {
      for (const handler of teamEventHandlers.deputyChanged ?? []) {
        handler({
          team_id: 'team-deputy-out-of-order',
          deputy_slot_id: 'worker-b',
          previous_slot_id: 'worker-a',
        });
      }
    });

    await waitFor(() => expect(teamGetMock).toHaveBeenCalledTimes(2));
    expect(
      await within(screen.getByTestId('team-slot-header-worker-b')).findByTestId('team-deputy-badge')
    ).toBeInTheDocument();
    expect(within(screen.getByTestId('team-slot-header-worker-a')).queryByTestId('team-deputy-badge')).toBeNull();

    // 3. Release the delayed Alice PUT response carrying the stale Alice snapshot.
    await act(async () => {
      resolveAlicePut?.(teamWithAlice);
    });

    // Post-PUT revalidation reads the current server roster (Bob) and loading state clears.
    await waitFor(() => expect(teamGetMock).toHaveBeenCalledTimes(3));
    await waitFor(() =>
      expect(screen.getByTestId('team-agent-actions-trigger-worker-a')).not.toHaveClass('arco-btn-loading')
    );

    // 4. Final state: ONLY Bob holds team-deputy-badge (header + tab) and deputy duty attribute.
    expect(
      within(screen.getByTestId('team-slot-header-worker-b')).getByTestId('team-deputy-badge')
    ).toBeInTheDocument();
    expect(within(screen.getByTestId('team-tab-worker-b')).getByTestId('team-deputy-badge')).toBeInTheDocument();
    expect(screen.getByTestId('team-tab-worker-b')).toHaveAttribute('data-team-tab-duty', 'deputy');

    expect(within(screen.getByTestId('team-slot-header-worker-a')).queryByTestId('team-deputy-badge')).toBeNull();
    expect(within(screen.getByTestId('team-tab-worker-a')).queryByTestId('team-deputy-badge')).toBeNull();
    expect(screen.getByTestId('team-tab-worker-a')).not.toHaveAttribute('data-team-tab-duty');
    expect(within(screen.getByTestId('team-slot-header-lead-slot')).queryByTestId('team-deputy-badge')).toBeNull();
    expect(screen.getAllByTestId('team-deputy-badge')).toHaveLength(2);

    // 5. ONLY Bob's menu shows "Remove Deputy Leader"; Alice shows "Set as Deputy Leader"; leader has no deputy item.
    await openSlotActionsMenu(user, 'worker-a');
    expect(await screen.findByTestId('team-agent-action-deputy-worker-a')).toHaveTextContent('Set as Deputy Leader');

    await openSlotActionsMenu(user, 'worker-b');
    expect(await screen.findByTestId('team-agent-action-deputy-worker-b')).toHaveTextContent('Remove Deputy Leader');

    await openSlotActionsMenu(user, 'lead-slot');
    expect(await screen.findByTestId('team-agent-action-context-reset-lead-slot')).toBeInTheDocument();
    expect(screen.queryByTestId('team-agent-action-deputy-lead-slot')).not.toBeInTheDocument();
  });

  it('binds post-setDeputy roster refresh to the original team key when the hook switches teams mid-flight', async () => {
    const teamA = makeDeputyTeam({ id: 'team-origin-a', name: 'Origin Team A' });
    const teamAWithAlice = withDeputySlot(teamA, 'worker-a');
    const teamB = withDeputySlot(makeDeputyTeam({ id: 'team-switched-b', name: 'Switched Team B' }), 'worker-b');

    const serverByTeamId: Record<string, TTeam> = {
      'team-origin-a': teamA,
      'team-switched-b': teamB,
    };
    teamGetMock.mockImplementation(async ({ id }: { id: string }) => serverByTeamId[id]);

    let resolveTeamAPut: ((value: TTeam) => void) | null = null;
    setDeputyMock.mockImplementationOnce(
      () =>
        new Promise<TTeam>((resolve) => {
          resolveTeamAPut = resolve;
        })
    );

    const { result, rerender } = renderHook(({ activeTeam }) => useTeamSession(activeTeam), {
      initialProps: { activeTeam: teamA },
      wrapper: SwrTestWrapper,
    });

    await waitFor(() => expect(teamGetMock).toHaveBeenCalledWith({ id: 'team-origin-a' }));

    // Start setDeputy on team-origin-a and keep it suspended.
    let pendingSetDeputy: Promise<TTeam | undefined> | null = null;
    act(() => {
      pendingSetDeputy = result.current.setDeputy('worker-a');
    });
    await waitFor(() => expect(resolveTeamAPut).toBeTypeOf('function'));

    // Switch active team to team-switched-b before team-origin-a's PUT returns.
    rerender({ activeTeam: teamB });
    await waitFor(() => expect(teamGetMock).toHaveBeenCalledWith({ id: 'team-switched-b' }));
    await waitFor(() => expect(result.current.effectiveTeam.id).toBe('team-switched-b'));

    const teamBGetCallsBeforeResolve = teamGetMock.mock.calls.filter(
      (call) => (call[0] as { id?: string } | undefined)?.id === 'team-switched-b'
    ).length;

    // Resolve team-origin-a's delayed PUT: must NOT overwrite or re-fetch team-switched-b.
    serverByTeamId['team-origin-a'] = teamAWithAlice;
    await act(async () => {
      resolveTeamAPut?.(teamAWithAlice);
      await pendingSetDeputy;
    });

    const teamBGetCallsAfterResolve = teamGetMock.mock.calls.filter(
      (call) => (call[0] as { id?: string } | undefined)?.id === 'team-switched-b'
    ).length;

    expect(teamBGetCallsAfterResolve).toBe(teamBGetCallsBeforeResolve);
    expect(result.current.effectiveTeam.id).toBe('team-switched-b');
    expect(result.current.effectiveTeam.assistants.find((a) => a.slot_id === 'worker-b')?.deputy).toBe(true);
    expect(result.current.effectiveTeam.assistants.find((a) => a.slot_id === 'worker-a')?.deputy).toBe(false);
  });

  it('updates deputy to Bob from the PUT response when the subsequent roster GET fails without WS, preventing stale Alice unset', async () => {
    const user = userEvent.setup();
    const initialTeam = withDeputySlot(makeDeputyTeam({ id: 'team-deputy-get-fails-after-put' }), 'worker-a');
    let serverTeam = initialTeam;
    let failRosterReads = false;

    teamGetMock.mockImplementation(async () => {
      if (failRosterReads) {
        throw new BackendHttpError({
          method: 'GET',
          path: '/api/teams/team-deputy-get-fails-after-put',
          status: 500,
          body: { error: 'roster refresh failed' },
        });
      }
      return serverTeam;
    });
    setDeputyMock.mockImplementation(async ({ slot_id }: { team_id: string; slot_id: string | null }) => {
      serverTeam = withDeputySlot(serverTeam, slot_id);
      failRosterReads = true;
      return serverTeam;
    });

    renderTeamPage(initialTeam);
    await screen.findByTestId('chat-view-worker-b-conv');
    await waitFor(() => expect(teamGetMock).toHaveBeenCalledTimes(1));
    expect(
      within(screen.getByTestId('team-slot-header-worker-a')).getByTestId('team-deputy-badge')
    ).toBeInTheDocument();

    // Switch deputy from Alice to Bob; PUT succeeds and returns Bob, while post-PUT GET throws and no WS arrives.
    await openSlotActionsMenu(user, 'worker-b');
    await clickWhenReady(user, () => {
      const item = screen.getByTestId('team-agent-action-deputy-worker-b');
      expect(item).toHaveTextContent('Set as Deputy Leader');
      return item;
    });
    await clickWhenReady(user, () => screen.getByRole('button', { name: 'Switch Deputy' }));

    await waitFor(() =>
      expect(messageSuccessMock).toHaveBeenCalledWith(
        'Switched Deputy Leader to Bob (Alice returned to regular teammate).'
      )
    );
    expect(messageErrorMock).not.toHaveBeenCalled();
    expect(setDeputyMock).toHaveBeenCalledTimes(1);
    expect(setDeputyMock).toHaveBeenNthCalledWith(1, {
      team_id: 'team-deputy-get-fails-after-put',
      slot_id: 'worker-b',
    });
    expect(teamGetMock.mock.calls.length).toBeGreaterThanOrEqual(2);
    await waitFor(() =>
      expect(screen.getByTestId('team-agent-actions-trigger-worker-b')).not.toHaveClass('arco-btn-loading')
    );

    // Page state must reflect Bob from the authoritative PUT response instead of stale Alice.
    expect(
      within(screen.getByTestId('team-slot-header-worker-b')).getByTestId('team-deputy-badge')
    ).toBeInTheDocument();
    expect(within(screen.getByTestId('team-tab-worker-b')).getByTestId('team-deputy-badge')).toBeInTheDocument();
    expect(screen.getByTestId('team-tab-worker-b')).toHaveAttribute('data-team-tab-duty', 'deputy');

    expect(within(screen.getByTestId('team-slot-header-worker-a')).queryByTestId('team-deputy-badge')).toBeNull();
    expect(within(screen.getByTestId('team-tab-worker-a')).queryByTestId('team-deputy-badge')).toBeNull();
    expect(screen.getByTestId('team-tab-worker-a')).not.toHaveAttribute('data-team-tab-duty');
    expect(screen.getAllByTestId('team-deputy-badge')).toHaveLength(2);

    // Alice's menu must no longer offer "Remove Deputy Leader" (and clicking it must open a Bob->Alice replace confirm, not send slot_id: null).
    await openSlotActionsMenu(user, 'worker-a');
    await clickWhenReady(user, () => {
      const item = screen.getByTestId('team-agent-action-deputy-worker-a');
      expect(item).toHaveTextContent('Set as Deputy Leader');
      return item;
    });
    expect(
      await screen.findByText(
        'Bob is currently the Deputy Leader. Switch Deputy Leader to Alice? Bob will return to a regular teammate.'
      )
    ).toBeInTheDocument();
    await clickWhenReady(user, () => screen.getByRole('button', { name: 'common.cancel' }));

    // Bob's menu offers "Remove Deputy Leader", no second PUT was sent, and server still retains Bob.
    await openSlotActionsMenu(user, 'worker-b');
    expect(await screen.findByTestId('team-agent-action-deputy-worker-b')).toHaveTextContent('Remove Deputy Leader');
    expect(setDeputyMock).toHaveBeenCalledTimes(1);
    expect(serverTeam.assistants.find((a) => a.slot_id === 'worker-b')?.deputy).toBe(true);
    expect(serverTeam.assistants.find((a) => a.slot_id === 'worker-a')?.deputy).toBe(false);
  });

  it('does not let a delayed Alice PUT response overwrite an in-flight Bob WS + GET that resolves later', async () => {
    const user = userEvent.setup();
    const initialTeam = makeDeputyTeam({ id: 'team-deputy-inflight-get' });
    const teamWithAlice = withDeputySlot(initialTeam, 'worker-a');
    const teamWithBob = withDeputySlot(initialTeam, 'worker-b');
    let resolveAlicePut: ((value: TTeam) => void) | null = null;
    let resolveInFlightBobGet: ((value: TTeam) => void) | null = null;

    teamGetMock
      .mockResolvedValueOnce(initialTeam)
      .mockImplementationOnce(
        () =>
          new Promise<TTeam>((resolve) => {
            resolveInFlightBobGet = resolve;
          })
      )
      .mockResolvedValue(teamWithBob);

    setDeputyMock.mockImplementationOnce(
      () =>
        new Promise<TTeam>((resolve) => {
          resolveAlicePut = resolve;
        })
    );

    renderTeamPage(initialTeam);
    await screen.findByTestId('chat-view-worker-b-conv');
    await waitFor(() => expect(teamGetMock).toHaveBeenCalledTimes(1));

    // 1. Trigger PUT for Alice and suspend its response.
    await openSlotActionsMenu(user, 'worker-a');
    await clickWhenReady(user, () => screen.getByTestId('team-agent-action-deputy-worker-a'));
    await waitFor(() => expect(resolveAlicePut).toBeTypeOf('function'));

    // 2. Another client switches deputy to Bob; WS triggers GET #2, which stays in flight.
    act(() => {
      for (const handler of teamEventHandlers.deputyChanged ?? []) {
        handler({
          team_id: 'team-deputy-inflight-get',
          deputy_slot_id: 'worker-b',
          previous_slot_id: 'worker-a',
        });
      }
    });
    await waitFor(() => expect(resolveInFlightBobGet).toBeTypeOf('function'));

    // 3. Delayed Alice PUT resolves BEFORE GET #2 settles -> must NOT write stale Alice into SWR cache.
    await act(async () => {
      resolveAlicePut?.(teamWithAlice);
    });
    await act(async () => {
      resolveInFlightBobGet?.(teamWithBob);
    });

    await waitFor(() => expect(teamGetMock).toHaveBeenCalledTimes(3));
    expect(
      await within(screen.getByTestId('team-slot-header-worker-b')).findByTestId('team-deputy-badge')
    ).toBeInTheDocument();
    expect(within(screen.getByTestId('team-slot-header-worker-a')).queryByTestId('team-deputy-badge')).toBeNull();
    expect(screen.getByTestId('team-tab-worker-b')).toHaveAttribute('data-team-tab-duty', 'deputy');
    expect(screen.getByTestId('team-tab-worker-a')).not.toHaveAttribute('data-team-tab-duty');
  });
});
