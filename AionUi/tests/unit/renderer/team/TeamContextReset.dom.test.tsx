import React from 'react';
import '@arco-design/web-react/es/_util/react-19-adapter';
import '@arco-design/web-react/lib/_util/react-19-adapter';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Modal } from '@arco-design/web-react';
import { MemoryRouter } from 'react-router-dom';
import useSWR, { SWRConfig } from 'swr';
import type { TChatConversation } from '@/common/config/storage';
import type { TTeam } from '@/common/types/team/teamTypes';

const {
  teamGetMock,
  setDeputyMock,
  getTeamLeaderIdleResetPolicyMock,
  setTeamLeaderIdleResetPolicyMock,
  getGlobalLeaderIdleResetPolicyMock,
  restartAgentRuntimeMock,
  attachAgentMock,
  resetAgentContextMock,
  selfResetAgentContextMock,
  retryAgentContextHandoffMock,
  skipAgentContextHandoffMock,
  getRunStateMock,
  ensureSessionMock,
  teamEventHandlers,
  makeTeamEventChannel,
  messageSuccessMock,
  messageInfoMock,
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
    getTeamLeaderIdleResetPolicyMock: vi.fn(),
    setTeamLeaderIdleResetPolicyMock: vi.fn(),
    getGlobalLeaderIdleResetPolicyMock: vi.fn(),
    restartAgentRuntimeMock: vi.fn(),
    attachAgentMock: vi.fn(),
    resetAgentContextMock: vi.fn(),
    selfResetAgentContextMock: vi.fn(),
    retryAgentContextHandoffMock: vi.fn(),
    skipAgentContextHandoffMock: vi.fn(),
    getRunStateMock: vi.fn(async () => ({ session_generation: null, active_run: null, slot_work: [] })),
    ensureSessionMock: vi.fn(async () => undefined),
    teamEventHandlers: handlers,
    makeTeamEventChannel: makeChannel,
    messageSuccessMock: vi.fn(),
    messageInfoMock: vi.fn(),
    messageWarningMock: vi.fn(),
    messageErrorMock: vi.fn(),
  };
});

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: Record<string, unknown>) => {
      if (options && 'sessionId' in options) return `${key}:${String(options.sessionId)}`;
      if (options && 'reason' in options && 'retryAction' in options) {
        return `${key}:${String(options.reason)}:${String(options.retryAction)}`;
      }
      if (options && 'reason' in options) return `${key}:${String(options.reason)}`;
      if (options && 'time' in options && 'hours' in options) {
        return `${key}:${String(options.time)}:${String(options.hours)}`;
      }
      if (options && 'hours' in options) return `${key}:${String(options.hours)}`;
      if (options && 'count' in options) return `${key}:${String(options.count)}`;
      if (options && 'subject' in options) return `${key}:${String(options.subject)}`;
      return (options?.defaultValue as string | undefined) ?? key;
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
      info: messageInfoMock,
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
      getLeaderIdleResetPolicy: { invoke: (...args: unknown[]) => getTeamLeaderIdleResetPolicyMock(...args) },
      setLeaderIdleResetPolicy: { invoke: (...args: unknown[]) => setTeamLeaderIdleResetPolicyMock(...args) },
      addAgent: { invoke: vi.fn() },
      removeAgent: { invoke: vi.fn() },
      attachAgent: { invoke: (...args: unknown[]) => attachAgentMock(...args) },
      restartAgentRuntime: { invoke: (...args: unknown[]) => restartAgentRuntimeMock(...args) },
      resetAgentContext: { invoke: (...args: unknown[]) => resetAgentContextMock(...args) },
      selfResetAgentContext: { invoke: (...args: unknown[]) => selfResetAgentContextMock(...args) },
      retryAgentContextHandoff: { invoke: (...args: unknown[]) => retryAgentContextHandoffMock(...args) },
      skipAgentContextHandoff: { invoke: (...args: unknown[]) => skipAgentContextHandoffMock(...args) },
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
    systemSettings: {
      getLeaderIdleResetPolicy: { invoke: (...args: unknown[]) => getGlobalLeaderIdleResetPolicyMock(...args) },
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

vi.mock('@/renderer/pages/conversation/runtime/useConversationRuntimeView', () => ({
  useConversationRuntimeView: () => ({
    markRestartStarted: vi.fn(),
    markRestartSucceeded: vi.fn(),
    markRestartFailed: vi.fn(),
  }),
}));

vi.mock('@/renderer/components/agent/AcpRuntimeRestartButton', async () => {
  const actual = await vi.importActual<typeof import('@/renderer/components/agent/AcpRuntimeRestartButton')>(
    '@/renderer/components/agent/AcpRuntimeRestartButton'
  );
  return {
    ...actual,
    default: ({ conversation_id }: { conversation_id: string }) => <div data-testid={`restart-${conversation_id}`} />,
  };
});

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
  default: ({
    conversation: c,
    compactionCount,
    contextResetEpoch,
    lastAutoIdleResetAtMs,
    teamSnapshotSeq,
  }: {
    conversation: TChatConversation;
    compactionCount?: number;
    contextResetEpoch?: number;
    lastAutoIdleResetAtMs?: number | null;
    teamSnapshotSeq?: number;
  }) => (
    <div
      data-testid={`chat-view-${c.id}`}
      data-compaction-count={String(compactionCount ?? 0)}
      data-context-reset-epoch={String(contextResetEpoch ?? 0)}
      data-last-auto-idle-reset-at-ms={lastAutoIdleResetAtMs != null ? String(lastAutoIdleResetAtMs) : ''}
      data-team-snapshot-seq={teamSnapshotSeq != null ? String(teamSnapshotSeq) : ''}
    />
  ),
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

import TeamPage, { resolveSlotContextResetAvailability } from '@/renderer/pages/team/TeamPage';
import { fromBackendTeam } from '@/common/adapter/teamMapper';
import { BackendHttpError } from '@/common/adapter/httpBridge';
import { revalidateAcpConfigOptions } from '@/renderer/hooks/agent/useAcpConfigOptions';

function makeAgyTeam(overrides?: Partial<TTeam>): TTeam {
  return {
    id: 'team-agy',
    user_id: 'user-1',
    name: 'AGY Team',
    workspace: 'C:/ExampleWorkspace/team-agy',
    workspace_mode: 'shared',
    leader_assistant_id: 'lead-slot',
    created_at: 1,
    updated_at: 1,
    assistants: [
      {
        slot_id: 'lead-slot',
        conversation_id: 'lead-conv',
        role: 'leader',
        assistant_backend: 'antigravity',
        assistant_name: 'AGY Leader',
        status: 'dormant',
        context_reset: { supported: false, availability: 'leader_not_targetable' },
        leader_context_reset: { supported: true, availability: 'dormant' },
      },
      {
        slot_id: 'worker-slot',
        conversation_id: 'worker-conv',
        role: 'teammate',
        assistant_backend: 'antigravity',
        assistant_name: 'AGY Worker',
        status: 'dormant',
        context_reset: { supported: true, availability: 'dormant' },
      },
    ],
    ...overrides,
  };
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
    within(screen.getByTestId(`team-slot-header-${slotId}`)).getByLabelText('team.agentActions.label', {
      selector: 'button',
    })
  );
}

async function openTeammateReset(user: ReturnType<typeof userEvent.setup>, slotId = 'worker-slot') {
  await openSlotActionsMenu(user, slotId);
  await clickWhenReady(user, () => {
    const action = screen.getByTestId(`team-agent-action-context-reset-${slotId}`);
    expect(action).toHaveAttribute('tabindex', '0');
    return action;
  });
}

async function openLeaderReset(user: ReturnType<typeof userEvent.setup>, slotId = 'lead-slot') {
  await openSlotActionsMenu(user, slotId);
  await clickWhenReady(user, () => {
    const action = screen.getByTestId(`team-agent-action-context-reset-${slotId}`);
    expect(action).toHaveAttribute('tabindex', '0');
    return action;
  });
}

function submitReset(user: ReturnType<typeof userEvent.setup>) {
  return clickWhenReady(user, () => {
    const label = screen.getByText('team.agentActions.contextReset.confirm', { selector: 'button, button *' });
    const button = label.closest('button');
    if (!button) throw new Error('Expected the context reset confirmation button');
    return button;
  });
}

// The real Arco interactions can exceed 10 seconds under full DOM load on Windows.
// A timed-out userEvent sequence can keep issuing clicks into the next test.
vi.setConfig({ testTimeout: 30_000 });

describe('TeamPage context reset & honest status UI (Ticket 14)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    teamGetMock.mockReset().mockResolvedValue(undefined);
    setDeputyMock.mockReset();
    getTeamLeaderIdleResetPolicyMock.mockReset().mockResolvedValue({ mode: 'inherit' });
    setTeamLeaderIdleResetPolicyMock
      .mockReset()
      .mockImplementation(async (params: { policy: unknown }) => params.policy);
    getGlobalLeaderIdleResetPolicyMock.mockReset().mockResolvedValue({
      enabled: false,
      idle_hours: 12,
      require_no_active_tasks: true,
    });
    restartAgentRuntimeMock.mockReset().mockResolvedValue(undefined);
    attachAgentMock.mockReset().mockResolvedValue(undefined);
    resetAgentContextMock.mockReset();
    selfResetAgentContextMock.mockReset();
    retryAgentContextHandoffMock.mockReset();
    skipAgentContextHandoffMock.mockReset();
    getRunStateMock.mockReset().mockResolvedValue({ session_generation: null, active_run: null, slot_work: [] });
    ensureSessionMock.mockReset().mockResolvedValue(undefined);
    for (const key of Object.keys(teamEventHandlers)) delete teamEventHandlers[key];
    localStorage.clear();
  });

  afterEach(() => {
    Modal.destroyAll();
    vi.resetAllMocks();
  });

  it('enables dormant AGY teammate reset with optional handoff_path and renders ACP bound vs Legacy awaiting honesty', async () => {
    const user = userEvent.setup();
    resetAgentContextMock.mockResolvedValueOnce({
      reset_status: 'completed',
      runtime_status: 'ready',
      binding_state: 'anchor_cleared_awaiting_first_turn',
      new_backend_session_id: null,
      handoff_state: 'none',
      preserved_unread_count: 2,
      boot_generation: 10,
      state_version: 1,
    });

    render(
      <MemoryRouter>
        <TeamPage team={makeAgyTeam()} />
      </MemoryRouter>
    );

    await screen.findByTestId('chat-view-worker-conv');
    expect(screen.queryByTestId('leader-context-reset-lead-slot')).not.toBeInTheDocument();
    expect(
      within(screen.getByTestId('team-slot-header-lead-slot')).getByRole('button', { name: 'team.agentActions.label' })
    ).toBeEnabled();

    // Teammate is dormant, yet context-reset menu item is clickable (R2)
    await openSlotActionsMenu(user, 'worker-slot');
    const resetMenuItem = await screen.findByTestId('team-agent-action-context-reset-worker-slot');
    expect(resetMenuItem).toHaveTextContent('team.agentActions.contextReset.title');
    expect(resetMenuItem).not.toHaveClass('arco-dropdown-menu-disabled');
    await waitFor(() => expect(getComputedStyle(resetMenuItem).pointerEvents).not.toBe('none'));

    await user.click(resetMenuItem);

    const handoffInput = await screen.findByTestId('context-reset-handoff-input');
    await user.type(handoffInput, '  .scratch/handoff-worker.md  ');

    const confirmBtn = screen.getByRole('button', { name: 'team.agentActions.contextReset.confirm' });
    await user.click(confirmBtn);

    await waitFor(() => {
      expect(resetAgentContextMock).toHaveBeenCalledWith(
        expect.objectContaining({
          team_id: 'team-agy',
          slot_id: 'worker-slot',
          handoff_path: '.scratch/handoff-worker.md',
          idempotency_key: expect.stringMatching(/^ctxreset-/),
        })
      );
    });

    // Legacy CLI fallback without session ID MUST show awaitingFirstTurn and NEVER boundWithId
    expect(await screen.findByTestId('team-context-reset-banner-worker-slot-binding-awaiting')).toHaveTextContent(
      'agent.contextReset.status.awaitingFirstTurn'
    );
    expect(screen.queryByTestId('team-context-reset-banner-worker-slot-binding-bound')).not.toBeInTheDocument();
    expect(screen.getByTestId('team-context-reset-banner-worker-slot-preserved-unread')).toHaveTextContent(
      'agent.contextReset.status.preservedUnread:2'
    );
  });

  it('enables AGY, Codex, and Claude leader self-reset while keeping unsupported ACP leaders disabled (007)', async () => {
    const user = userEvent.setup();
    selfResetAgentContextMock.mockResolvedValue({
      reset_status: 'completed',
      runtime_status: 'ready',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_leader_fresh_88',
      handoff_state: 'dispatched',
      handoff_path: '.scratch/leader-handoff.md',
      boot_generation: 11,
      state_version: 1,
    });

    for (const supportedLeaderBackend of ['antigravity', 'codex', 'claude'] as const) {
      Modal.destroyAll();
      selfResetAgentContextMock.mockClear();
      const mappedTeam = fromBackendTeam({
        id: `team-${supportedLeaderBackend}`,
        user_id: 'user-1',
        name: `${supportedLeaderBackend} Team`,
        workspace: 'C:/ExampleWorkspace/team',
        workspace_mode: 'shared',
        leader_assistant_id: 'lead-slot',
        created_at: 1,
        updated_at: 1,
        assistants: [
          {
            slot_id: 'lead-slot',
            conversation_id: `lead-${supportedLeaderBackend}-conv`,
            role: 'lead',
            assistant_backend: supportedLeaderBackend,
            assistant_name: `${supportedLeaderBackend} Leader`,
            status: 'dormant',
            context_reset: { supported: false, availability: 'leader_not_targetable' },
            leader_context_reset: { supported: true, availability: 'dormant' },
          },
        ],
      });

      const rendered = render(
        <MemoryRouter>
          <TeamPage team={mappedTeam} />
        </MemoryRouter>
      );

      expect(screen.queryByTestId('leader-context-reset-lead-slot')).not.toBeInTheDocument();
      await openSlotActionsMenu(user, 'lead-slot');
      const leaderResetItem = await screen.findByTestId('team-agent-action-context-reset-lead-slot');
      expect(leaderResetItem).toHaveTextContent('team.agentActions.leaderResetTitle');
      expect(leaderResetItem).toHaveStyle({ color: 'rgb(var(--danger-6))' });
      expect(leaderResetItem).not.toHaveClass('arco-dropdown-menu-disabled');
      await waitFor(() => expect(getComputedStyle(leaderResetItem).pointerEvents).not.toBe('none'));
      await user.click(leaderResetItem);

      const handoffInput = await screen.findByTestId('context-reset-handoff-input');
      await user.type(handoffInput, '.scratch/leader-handoff.md');
      await user.click(screen.getByRole('button', { name: 'team.agentActions.contextReset.confirm' }));

      await waitFor(() => {
        expect(selfResetAgentContextMock).toHaveBeenCalledWith(
          expect.objectContaining({
            team_id: `team-${supportedLeaderBackend}`,
            slot_id: 'lead-slot',
            handoff_path: '.scratch/leader-handoff.md',
            idempotency_key: expect.stringMatching(/^ctxreset-/),
          })
        );
      });
      expect(resetAgentContextMock).not.toHaveBeenCalled();

      expect(await screen.findByTestId('team-context-reset-banner-lead-slot-binding-bound')).toHaveTextContent(
        'agent.contextReset.status.boundWithId:ses_leader_fresh_88'
      );
      rendered.unmount();
    }

    // Unverified custom ACP leaders (e.g. qwen) MUST stay disabled even if raw payload claims supported
    const unsupportedTeam = fromBackendTeam({
      id: 'team-qwen',
      user_id: 'user-1',
      name: 'Qwen Team',
      workspace: 'C:/ExampleWorkspace/team-qwen',
      workspace_mode: 'shared',
      leader_assistant_id: 'lead-slot',
      created_at: 1,
      updated_at: 1,
      assistants: [
        {
          slot_id: 'lead-slot',
          conversation_id: 'lead-qwen-conv',
          role: 'lead',
          assistant_backend: 'qwen',
          assistant_name: 'Qwen Leader',
          status: 'idle',
          context_reset: { supported: false, availability: 'leader_not_targetable' },
          leader_context_reset: { supported: true, availability: 'ready' },
        },
      ],
    });
    const renderedUnsupported = render(
      <MemoryRouter>
        <TeamPage team={unsupportedTeam} />
      </MemoryRouter>
    );
    expect(screen.queryByTestId('leader-context-reset-lead-slot')).not.toBeInTheDocument();
    await openSlotActionsMenu(user, 'lead-slot');
    const disabledItem = await screen.findByTestId('team-agent-action-context-reset-lead-slot');
    expect(disabledItem).toHaveTextContent('team.agentActions.leaderResetTitle');
    expect(disabledItem).toHaveTextContent('team.agentActions.leaderUnsupportedTooltip');
    expect(disabledItem).toHaveClass('arco-dropdown-menu-disabled');
    renderedUnsupported.unmount();
  });

  it('disables reset with busy reason when slot has active or queued work', async () => {
    const user = userEvent.setup();
    getRunStateMock.mockResolvedValue({
      session_generation: 'gen-1',
      active_run: null,
      slot_work: [
        {
          slot_id: 'lead-slot',
          role: 'lead',
          state: 'running',
          queued_foreground_count: 0,
          queued_background_count: 0,
          active_turn_id: 'turn-lead-1',
          active_turn_started_at_ms: 1,
          active_turn_elapsed_ms: 10,
          active_turn_slow: false,
          active_turn_slow_threshold_ms: 60000,
          blocked_reason: null,
          team_run_id: null,
        },
        {
          slot_id: 'worker-slot',
          role: 'teammate',
          state: 'queued',
          queued_foreground_count: 1,
          queued_background_count: 0,
          active_turn_id: null,
          active_turn_started_at_ms: null,
          active_turn_elapsed_ms: null,
          active_turn_slow: null,
          active_turn_slow_threshold_ms: null,
          blocked_reason: null,
          team_run_id: null,
        },
      ],
    });

    const readyTeam = makeAgyTeam();
    readyTeam.assistants[0]!.leader_context_reset = { supported: true, availability: 'ready' };
    readyTeam.assistants[1]!.context_reset = { supported: true, availability: 'ready' };

    render(
      <MemoryRouter>
        <TeamPage team={readyTeam} />
      </MemoryRouter>
    );

    await screen.findByTestId('chat-view-worker-conv');
    await openSlotActionsMenu(user, 'lead-slot');
    const leaderResetItem = await screen.findByTestId('team-agent-action-context-reset-lead-slot');
    await waitFor(() => expect(leaderResetItem).toHaveClass('arco-dropdown-menu-disabled'));
    expect(leaderResetItem).toHaveTextContent('team.agentActions.disabled.busy');

    await openSlotActionsMenu(user, 'worker-slot');
    const workerResetItem = await screen.findByTestId('team-agent-action-context-reset-worker-slot');
    expect(workerResetItem).toHaveTextContent('team.agentActions.contextReset.title');
    expect(workerResetItem).toHaveClass('arco-dropdown-menu-disabled');
    expect(workerResetItem).toHaveTextContent('team.agentActions.disabled.busy');
  });

  it('supports same-new-ID handoff retry (editable path) and skip, plus monotonic reconnect reconciliation', async () => {
    const user = userEvent.setup();
    const initialTeam = makeAgyTeam();
    initialTeam.assistants[1]!.context_reset_state = {
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_worker_bound_1',
      handoff_state: 'failed_awaiting_retry',
      handoff_path: '.scratch/old-handoff.md',
      failure_reason: 'SHA-256 mismatch during read',
      boot_generation: 20,
      state_version: 2,
    };

    retryAgentContextHandoffMock.mockResolvedValueOnce({
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_worker_bound_1',
      handoff_state: 'pending_probe_confirmation',
      handoff_path: '.scratch/fixed-handoff.md',
      boot_generation: 20,
      state_version: 3,
    });

    skipAgentContextHandoffMock.mockResolvedValueOnce({
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_worker_bound_1',
      handoff_state: 'skipped',
      handoff_path: '.scratch/fixed-handoff.md',
      boot_generation: 20,
      state_version: 4,
    });

    render(
      <MemoryRouter>
        <TeamPage team={initialTeam} />
      </MemoryRouter>
    );

    expect(await screen.findByTestId('team-context-reset-banner-worker-slot-handoff-failed')).toHaveTextContent(
      'agent.contextReset.status.handoffFailed:SHA-256 mismatch during read'
    );

    const pathInput = screen.getByTestId('team-context-reset-banner-worker-slot-retry-path-input');
    await user.clear(pathInput);
    await user.type(pathInput, '.scratch/fixed-handoff.md');
    await user.click(screen.getByTestId('team-context-reset-banner-worker-slot-retry-handoff'));

    await waitFor(() => {
      expect(retryAgentContextHandoffMock).toHaveBeenCalledWith({
        team_id: 'team-agy',
        slot_id: 'worker-slot',
        handoff_path: '.scratch/fixed-handoff.md',
        idempotency_key: expect.stringMatching(/^ctxreset-/),
      });
    });
    expect(resetAgentContextMock).not.toHaveBeenCalled();

    // Transitions to pending_probe_confirmation on the SAME bound session ID
    expect(
      await screen.findByTestId('team-context-reset-banner-worker-slot-handoff-pending-probe')
    ).toBeInTheDocument();
    expect(screen.getByTestId('team-context-reset-banner-worker-slot-binding-bound')).toHaveTextContent(
      'agent.contextReset.status.boundWithId:ses_worker_bound_1'
    );

    // Stale reconnect snapshot (state_version: 1 on same boot_generation: 20) MUST NOT overwrite state_version: 3
    const staleTeamSnapshot = makeAgyTeam();
    staleTeamSnapshot.assistants[1]!.context_reset_state = {
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_worker_bound_1',
      handoff_state: 'dispatched',
      boot_generation: 20,
      state_version: 1,
    };
    teamGetMock.mockResolvedValueOnce(staleTeamSnapshot);
    await act(async () => {
      for (const handler of teamEventHandlers.reconnected ?? []) {
        handler({});
      }
    });
    expect(screen.getByTestId('team-context-reset-banner-worker-slot-handoff-pending-probe')).toBeInTheDocument();

    // Owner clicks Skip handoff -> releases queued messages on same new ID
    await user.click(screen.getByTestId('team-context-reset-banner-worker-slot-skip-handoff'));
    await waitFor(() => {
      expect(skipAgentContextHandoffMock).toHaveBeenCalledWith({
        team_id: 'team-agy',
        slot_id: 'worker-slot',
        idempotency_key: expect.stringMatching(/^ctxreset-/),
      });
    });
    expect(await screen.findByTestId('team-context-reset-banner-worker-slot-handoff-skipped')).toBeInTheDocument();
  });

  it('reuses the exact idempotency_key for empty-path teammate retries across modal reopens and rotates after recovery', async () => {
    const user = userEvent.setup();
    resetAgentContextMock
      .mockRejectedValueOnce(new TypeError('network drop 1'))
      .mockRejectedValueOnce(new TypeError('network drop 2'))
      .mockResolvedValueOnce({
        reset_status: 'completed',
        runtime_status: 'ready',
        request_id: 'req-empty-1',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_worker_empty_1',
        handoff_state: 'none',
        boot_generation: 'gen-1',
        state_version: 1,
      })
      .mockResolvedValueOnce({
        reset_status: 'completed',
        runtime_status: 'ready',
        request_id: 'req-empty-2',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_worker_empty_2',
        handoff_state: 'none',
        boot_generation: 'gen-1',
        state_version: 2,
      });
    vi.mocked(revalidateAcpConfigOptions).mockRejectedValueOnce(new Error('config refresh failed'));

    render(
      <MemoryRouter>
        <TeamPage team={makeAgyTeam()} />
      </MemoryRouter>
    );
    await screen.findByTestId('chat-view-worker-conv');

    // Attempt 1: empty handoff_path fails with uncertain network error
    await openTeammateReset(user);
    await submitReset(user);

    await waitFor(() => expect(resetAgentContextMock).toHaveBeenCalledTimes(1));
    const firstKey = (resetAgentContextMock.mock.calls[0]?.[0] as { idempotency_key?: string })?.idempotency_key;
    expect(firstKey).toMatch(/^ctxreset-/);
    expect(messageWarningMock).toHaveBeenCalledWith('agent.contextReset.outcomeUncertain');
    expect(messageErrorMock).not.toHaveBeenCalled();

    // Attempt 2: reopen modal and submit empty path again -> MUST send exact same firstKey
    Modal.destroyAll();
    await openTeammateReset(user);
    await submitReset(user);

    await waitFor(() => expect(resetAgentContextMock).toHaveBeenCalledTimes(2));
    const secondKey = (resetAgentContextMock.mock.calls[1]?.[0] as { idempotency_key?: string })?.idempotency_key;
    expect(secondKey).toBe(firstKey);

    // Attempt 3: succeeds even though post-reset revalidateAcpConfigOptions rejects
    Modal.destroyAll();
    await openTeammateReset(user);
    await submitReset(user);

    await waitFor(() => expect(resetAgentContextMock).toHaveBeenCalledTimes(3));
    expect((resetAgentContextMock.mock.calls[2]?.[0] as { idempotency_key?: string })?.idempotency_key).toBe(firstKey);
    expect(messageSuccessMock).toHaveBeenCalledWith('agent.contextReset.toastBound:ses_worker_empty_1');
    expect(messageErrorMock).not.toHaveBeenCalled();

    // Attempt 4: brand-new reset after completion MUST mint a new key !== firstKey
    Modal.destroyAll();
    await openTeammateReset(user);
    await submitReset(user);

    await waitFor(() => expect(resetAgentContextMock).toHaveBeenCalledTimes(4));
    const fourthKey = (resetAgentContextMock.mock.calls[3]?.[0] as { idempotency_key?: string })?.idempotency_key;
    expect(fourthKey).toMatch(/^ctxreset-/);
    expect(fourthKey).not.toBe(firstKey);
  });

  it('shows a deterministic busy error for a pre-clear teammate reset rejection', async () => {
    const user = userEvent.setup();
    resetAgentContextMock.mockRejectedValueOnce(
      new BackendHttpError({
        method: 'POST',
        path: '/api/teams/team-agy/agents/worker-slot/context/reset',
        status: 409,
        body: { code: 'TEAM_MEMBER_BUSY', error: 'busy' },
      })
    );
    render(
      <MemoryRouter>
        <TeamPage team={makeAgyTeam()} />
      </MemoryRouter>
    );
    await screen.findByTestId('chat-view-worker-conv');

    await openTeammateReset(user);
    await submitReset(user);
    await waitFor(() => expect(messageErrorMock).toHaveBeenCalledWith('team.agentActions.disabled.busy'));
  });

  it.each(['teammate', 'leader'] as const)(
    'keeps the %s reset key after a 500 and rotates it after startup recovers',
    async (role) => {
      const user = userEvent.setup();
      const isLeader = role === 'leader';
      const teamId = 'team-reset-recovery-' + role;
      const slotId = isLeader ? 'lead-slot' : 'worker-slot';
      const reset = isLeader ? selfResetAgentContextMock : resetAgentContextMock;
      const banner = 'team-context-reset-banner-' + slotId;
      const confirmReset = async () => {
        if (isLeader) {
          await openLeaderReset(user);
        } else {
          await openTeammateReset(user);
        }
        if (isLeader && reset.mock.calls.length === 0) {
          await user.type(await screen.findByTestId('context-reset-handoff-input'), '.scratch/leader-handoff.md');
        }
        await submitReset(user);
      };
      reset
        .mockImplementationOnce(async ({ idempotency_key }: { idempotency_key: string }) => {
          const updated = makeAgyTeam({ id: teamId });
          updated.assistants[isLeader ? 0 : 1]!.context_reset_state = {
            request_id: idempotency_key,
            binding_state: 'anchor_cleared_awaiting_first_turn',
            new_backend_session_id: null,
            handoff_state: isLeader ? 'failed_awaiting_retry' : 'none',
            handoff_path: isLeader ? '.scratch/leader-handoff.md' : null,
            failure_reason: 'Startup interrupted',
            boot_generation: 21,
            state_version: 1,
          };
          teamGetMock.mockResolvedValueOnce(updated);
          throw new BackendHttpError({
            method: 'POST',
            path: '/api/teams/' + teamId + '/agents/' + slotId + '/context/' + (isLeader ? 'self-reset' : 'reset'),
            status: 500,
            body: { code: 'CONTEXT_RESET_INTERRUPTED' },
          });
        })
        .mockImplementation(async ({ idempotency_key }: { idempotency_key: string }) => ({
          request_id: idempotency_key,
          reset_status: 'completed',
          runtime_status: 'ready',
          binding_state: 'backend_bound',
          new_backend_session_id: 'recovered-session',
          handoff_state: 'none',
          boot_generation: 21,
          state_version: 2,
        }));
      render(
        <MemoryRouter>
          <TeamPage team={makeAgyTeam({ id: teamId })} />
        </MemoryRouter>
      );
      await screen.findByTestId('chat-view-worker-conv');

      await confirmReset();
      expect(await screen.findByTestId(banner + '-startup-failed')).toHaveTextContent(
        'agent.contextReset.status.startupFailed:Startup interrupted:team.work.retryStart'
      );
      expect(screen.queryByRole('button', { name: 'agent.contextReset.status.resumeHandoff' })).not.toBeInTheDocument();
      const firstKey = reset.mock.calls[0]![0].idempotency_key;
      expect(firstKey).toMatch(/^ctxreset-/);

      Modal.destroyAll();
      await confirmReset();
      expect(await screen.findByTestId(banner + '-binding-bound')).toHaveTextContent('recovered-session');
      expect(reset.mock.calls[1]![0].idempotency_key).toBe(firstKey);

      Modal.destroyAll();
      await confirmReset();
      await waitFor(() => expect(reset).toHaveBeenCalledTimes(3));
      expect(reset.mock.calls[2]![0].idempotency_key).not.toBe(firstKey);
    }
  );

  it.each([
    ['teammate', 'The handoff file changed or became unavailable.'],
    ['leader', 'The handoff turn did not bind the new session.'],
  ] as const)('resumes the Ready Legacy %s handoff through attach after an unbound failure', async (role, reason) => {
    const user = userEvent.setup();
    const team = makeAgyTeam({ id: 'team-legacy-resume-' + role });
    const isLeader = role === 'leader';
    const member = team.assistants[isLeader ? 0 : 1]!;
    if (isLeader) {
      member.leader_context_reset = { supported: true, availability: 'busy' };
    } else {
      member.context_reset = { supported: true, availability: 'busy' };
    }
    const receipt = {
      request_id: 'legacy-reset',
      binding_state: 'anchor_cleared_awaiting_first_turn',
      new_backend_session_id: null,
      handoff_state: 'failed_awaiting_retry',
      handoff_path: '.scratch/approved-handoff.md',
      failure_reason: reason,
      preserved_unread_count: 2,
      boot_generation: 24,
      state_version: 1,
    } as const;
    member.context_reset_state = receipt;
    getRunStateMock.mockResolvedValue({
      session_generation: 'legacy-team',
      active_run: null,
      slot_work: [
        {
          slot_id: member.slot_id,
          role: isLeader ? 'lead' : 'teammate',
          state: 'queued',
          queued_foreground_count: 2,
          queued_background_count: 0,
          active_turn_id: null,
          active_turn_started_at_ms: null,
          active_turn_elapsed_ms: null,
          active_turn_slow: null,
          active_turn_slow_threshold_ms: null,
          blocked_reason: null,
          team_run_id: null,
        },
      ],
    });
    if (!isLeader) attachAgentMock.mockRejectedValueOnce(new Error('Original file still unavailable'));
    attachAgentMock.mockImplementationOnce(async () => {
      const recoveredTeam = makeAgyTeam({ id: team.id });
      recoveredTeam.assistants[isLeader ? 0 : 1]!.context_reset_state = {
        ...receipt,
        binding_state: 'backend_bound',
        new_backend_session_id: 'recovered-legacy-id',
        handoff_state: 'version_read',
        failure_reason: null,
        state_version: 2,
      };
      teamGetMock.mockResolvedValue(recoveredTeam);
    });

    render(
      <MemoryRouter>
        <TeamPage team={team} />
      </MemoryRouter>
    );
    await screen.findByTestId('chat-view-' + member.conversation_id);
    act(() => {
      for (const handler of teamEventHandlers.agentRuntimeStatusChanged ?? []) {
        handler({
          team_id: team.id,
          slot_id: member.slot_id,
          conversation_id: member.conversation_id,
          status: 'ready',
        });
      }
    });
    const banner = 'team-context-reset-banner-' + member.slot_id;
    const resume = await screen.findByRole('button', { name: 'agent.contextReset.status.resumeHandoff' });
    expect(resume).toBeEnabled();
    expect(screen.getByTestId(banner + '-handoff-failed')).toHaveTextContent(reason);
    expect(screen.queryByTestId(banner + '-startup-failed')).not.toBeInTheDocument();
    expect(screen.getByText('agent.contextReset.status.resumeHandoffHint')).toBeVisible();

    const attachTarget = { team_id: team.id, slot_id: member.slot_id };
    if (!isLeader) {
      await user.click(resume);
      await waitFor(() =>
        expect(messageErrorMock).toHaveBeenCalledWith('agent.contextReset.status.resumeHandoffFailed')
      );
      await waitFor(() => expect(resume).toBeEnabled());
      expect(screen.getByTestId(banner + '-handoff-failed')).toHaveTextContent(reason);
    }
    await user.click(resume);
    expect(attachAgentMock.mock.calls).toEqual(isLeader ? [[attachTarget]] : [[attachTarget], [attachTarget]]);
    expect(resetAgentContextMock).not.toHaveBeenCalled();
    expect(selfResetAgentContextMock).not.toHaveBeenCalled();
    expect(retryAgentContextHandoffMock).not.toHaveBeenCalled();
    expect(await screen.findByTestId(banner + '-binding-bound')).toHaveTextContent('recovered-legacy-id');
    expect(screen.queryByRole('button', { name: 'agent.contextReset.status.resumeHandoff' })).not.toBeInTheDocument();
  });

  it('shows a failed 200 handoff receipt and keeps the team retry available with a fresh key', async () => {
    const user = userEvent.setup();
    const team = makeAgyTeam({ id: 'team-handoff-receipt' });
    team.assistants[1]!.context_reset_state = {
      request_id: 'team-request',
      binding_state: 'backend_bound',
      new_backend_session_id: 'same-session',
      handoff_state: 'failed_awaiting_retry',
      handoff_path: '.scratch/handoff.md',
      boot_generation: 22,
      state_version: 1,
    };
    teamGetMock.mockResolvedValue(team);
    retryAgentContextHandoffMock
      .mockResolvedValueOnce({
        ...team.assistants[1]!.context_reset_state,
        reset_status: 'completed',
        failure_reason: 'Permission denied',
        state_version: 2,
      })
      .mockResolvedValueOnce({
        ...team.assistants[1]!.context_reset_state,
        reset_status: 'completed',
        handoff_state: 'pending_probe_confirmation',
        state_version: 3,
      });
    render(
      <MemoryRouter>
        <TeamPage team={team} />
      </MemoryRouter>
    );
    await screen.findByTestId('chat-view-worker-conv');
    const retry = await screen.findByTestId('team-context-reset-banner-worker-slot-retry-handoff');
    await user.click(retry);
    await waitFor(() =>
      expect(messageErrorMock).toHaveBeenCalledWith('agent.contextReset.status.handoffFailed:Permission denied')
    );
    expect(messageSuccessMock).not.toHaveBeenCalled();
    expect(retry).not.toBeDisabled();

    await user.click(retry);
    await waitFor(() =>
      expect(messageWarningMock).toHaveBeenCalledWith('agent.contextReset.status.handoffPendingProbe')
    );
    expect(retryAgentContextHandoffMock.mock.calls[1]![0].idempotency_key).not.toBe(
      retryAgentContextHandoffMock.mock.calls[0]![0].idempotency_key
    );
    expect(messageSuccessMock).not.toHaveBeenCalled();
  });

  it('prioritizes removing, initializing, and busy signals over dormant or ready warmup states', async () => {
    const user = userEvent.setup();

    // Direct signal-conflict unit assertions matching audit scenarios
    expect(
      resolveSlotContextResetAvailability({
        capability: { supported: true, availability: 'dormant' },
        warmupStatus: 'dormant',
        warmupDisabled: false,
        sessionStopped: false,
        slotWork: {
          slot_id: 'worker-slot',
          role: 'teammate',
          state: 'idle',
          queued_foreground_count: 0,
          queued_background_count: 1,
          active_turn_id: null,
          active_turn_started_at_ms: null,
          active_turn_elapsed_ms: null,
          active_turn_slow: null,
          active_turn_slow_threshold_ms: null,
          blocked_reason: null,
          team_run_id: null,
        },
      })
    ).toBe('busy');

    expect(
      resolveSlotContextResetAvailability({
        capability: { supported: true, availability: 'removing' },
        warmupStatus: 'ready',
        warmupDisabled: false,
        sessionStopped: false,
      })
    ).toBe('removing');

    expect(
      resolveSlotContextResetAvailability({
        capability: { supported: true, availability: 'initializing' },
        warmupStatus: 'ready',
        warmupDisabled: false,
        sessionStopped: false,
      })
    ).toBe('initializing');

    expect(
      resolveSlotContextResetAvailability({
        capability: { supported: true, availability: 'ready' },
        warmupStatus: 'ready',
        warmupDisabled: false,
        sessionStopped: false,
        slotOperationBusy: true,
      })
    ).toBe('busy');

    expect(
      resolveSlotContextResetAvailability({
        capability: { supported: true, availability: 'removing' },
        warmupStatus: 'ready',
        warmupDisabled: false,
        sessionStopped: false,
        slotOperationBusy: true,
      })
    ).toBe('removing');

    expect(
      resolveSlotContextResetAvailability({
        capability: { supported: false, availability: 'unsupported' },
        warmupStatus: 'ready',
        warmupDisabled: false,
        sessionStopped: false,
        slotOperationBusy: true,
      })
    ).toBe('unsupported');

    // DOM verification: server capability 'removing' + warmup 'ready' + dormant leader with background queue
    getRunStateMock.mockResolvedValue({
      session_generation: 'gen-conflict',
      active_run: null,
      slot_work: [
        {
          slot_id: 'lead-slot',
          role: 'lead',
          state: 'idle',
          queued_foreground_count: 0,
          queued_background_count: 1,
          active_turn_id: null,
          active_turn_started_at_ms: null,
          active_turn_elapsed_ms: null,
          active_turn_slow: null,
          active_turn_slow_threshold_ms: null,
          blocked_reason: null,
          team_run_id: null,
        },
      ],
    });
    const conflictTeam = makeAgyTeam();
    conflictTeam.assistants[0]!.leader_context_reset = { supported: true, availability: 'dormant' };
    conflictTeam.assistants[1]!.context_reset = { supported: true, availability: 'removing' };

    render(
      <MemoryRouter>
        <TeamPage team={conflictTeam} />
      </MemoryRouter>
    );
    await screen.findByTestId('chat-view-worker-conv');

    act(() => {
      for (const handler of teamEventHandlers.agentRuntimeStatusChanged ?? []) {
        handler({ team_id: 'team-agy', slot_id: 'lead-slot', conversation_id: 'lead-conv', status: 'dormant' });
        handler({ team_id: 'team-agy', slot_id: 'worker-slot', conversation_id: 'worker-conv', status: 'ready' });
      }
    });

    await openSlotActionsMenu(user, 'lead-slot');
    const leaderResetItem = await screen.findByTestId('team-agent-action-context-reset-lead-slot');
    await waitFor(() => expect(leaderResetItem).toHaveClass('arco-dropdown-menu-disabled'));

    await openSlotActionsMenu(user, 'worker-slot');
    const workerResetItem = await screen.findByTestId('team-agent-action-context-reset-worker-slot');
    expect(workerResetItem).toHaveTextContent('team.agentActions.contextReset.title');
    expect(workerResetItem).toHaveClass('arco-dropdown-menu-disabled');
    expect(workerResetItem).toHaveTextContent('team.agentActions.disabled.removing');
  });

  it('preserves handoff retry & skip idempotency keys on network errors, isolates single-view slot banners, and hides retry on empty session ID', async () => {
    const user = userEvent.setup();
    localStorage.setItem('team-view-mode-team-agy', 'single');

    let resolveLeadRetry: ((val: unknown) => void) | null = null;
    retryAgentContextHandoffMock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveLeadRetry = resolve;
        })
    );

    const singleViewTeam = makeAgyTeam();
    singleViewTeam.assistants[0]!.context_reset_state = {
      request_id: 'req-lead',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_lead_1',
      handoff_state: 'failed_awaiting_retry',
      handoff_path: '.scratch/lead.md',
      boot_generation: 'g1',
      state_version: 1,
    };
    singleViewTeam.assistants[1]!.context_reset_state = {
      request_id: 'req-worker',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_worker_1',
      handoff_state: 'failed_awaiting_retry',
      handoff_path: '.scratch/worker.md',
      boot_generation: 'g1',
      state_version: 1,
    };

    const { unmount } = render(
      <MemoryRouter>
        <TeamPage team={singleViewTeam} />
      </MemoryRouter>
    );

    // Start in-flight retry on lead-slot in single view, then switch tab to worker-slot
    await user.click(await screen.findByTestId('team-context-reset-banner-lead-slot-retry-handoff'));
    expect(screen.queryByTestId('team-context-reset-banner-worker-slot')).not.toBeInTheDocument();
    expect(retryAgentContextHandoffMock).toHaveBeenCalledTimes(1);

    await user.click(screen.getByTestId('team-tab-worker-slot'));
    expect(await screen.findByTestId('team-context-reset-banner-worker-slot-retry-handoff')).toBeInTheDocument();

    // Resolve late lead-slot callback -> worker-slot banner and buttons MUST stay intact
    await act(async () => {
      resolveLeadRetry?.({
        reset_status: 'completed',
        runtime_status: 'ready',
        request_id: 'req-lead',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_lead_1',
        handoff_state: 'version_read',
        boot_generation: 'g1',
        state_version: 2,
      });
    });
    expect(screen.getByTestId('team-context-reset-banner-worker-slot-retry-handoff')).toBeInTheDocument();

    // Network failure on worker-slot retry & skip preserves exact idempotency_key on next click
    retryAgentContextHandoffMock.mockRejectedValueOnce(new TypeError('retry net fail')).mockResolvedValueOnce({
      reset_status: 'completed',
      runtime_status: 'ready',
      request_id: 'req-worker',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_worker_1',
      handoff_state: 'pending_probe_confirmation',
      boot_generation: 'g1',
      state_version: 2,
    });
    await user.click(screen.getByTestId('team-context-reset-banner-worker-slot-retry-handoff'));
    await waitFor(() => expect(retryAgentContextHandoffMock).toHaveBeenCalledTimes(2));
    const retryKey1 = (retryAgentContextHandoffMock.mock.calls[1]?.[0] as { idempotency_key?: string })
      ?.idempotency_key;
    await user.click(screen.getByTestId('team-context-reset-banner-worker-slot-retry-handoff'));
    await waitFor(() => expect(retryAgentContextHandoffMock).toHaveBeenCalledTimes(3));
    const retryKey2 = (retryAgentContextHandoffMock.mock.calls[2]?.[0] as { idempotency_key?: string })
      ?.idempotency_key;
    expect(retryKey2).toBe(retryKey1);

    skipAgentContextHandoffMock.mockRejectedValueOnce(new TypeError('skip net fail')).mockResolvedValueOnce({
      reset_status: 'completed',
      runtime_status: 'ready',
      request_id: 'req-worker',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_worker_1',
      handoff_state: 'skipped',
      boot_generation: 'g1',
      state_version: 3,
    });
    await user.click(await screen.findByTestId('team-context-reset-banner-worker-slot-skip-handoff'));
    await waitFor(() => expect(skipAgentContextHandoffMock).toHaveBeenCalledTimes(1));
    const skipKey1 = (skipAgentContextHandoffMock.mock.calls[0]?.[0] as { idempotency_key?: string })?.idempotency_key;
    await user.click(screen.getByTestId('team-context-reset-banner-worker-slot-skip-handoff'));
    await waitFor(() => expect(skipAgentContextHandoffMock).toHaveBeenCalledTimes(2));
    const skipKey2 = (skipAgentContextHandoffMock.mock.calls[1]?.[0] as { idempotency_key?: string })?.idempotency_key;
    expect(skipKey2).toBe(skipKey1);
    unmount();

    // Malformed failed_awaiting_retry with empty session ID hides same-context retry/skip buttons
    localStorage.clear();
    const malformedTeam = makeAgyTeam();
    malformedTeam.assistants[1]!.context_reset_state = {
      binding_state: 'backend_bound',
      new_backend_session_id: '   ',
      handoff_state: 'failed_awaiting_retry',
      boot_generation: 'g2',
      state_version: 1,
    };
    render(
      <MemoryRouter>
        <TeamPage team={malformedTeam} />
      </MemoryRouter>
    );
    expect(await screen.findByTestId('team-context-reset-banner-worker-slot-binding-awaiting')).toBeInTheDocument();
    expect(screen.queryByTestId('team-context-reset-banner-worker-slot-retry-handoff')).not.toBeInTheDocument();
    expect(screen.queryByTestId('team-context-reset-banner-worker-slot-skip-handoff')).not.toBeInTheDocument();
  });

  it('shows Start new context (and hides ACP reconnect) for AionRS teammates while keeping AionRS leaders non-self-resettable', async () => {
    const user = userEvent.setup();
    resetAgentContextMock.mockResolvedValueOnce({
      reset_status: 'completed',
      runtime_status: 'dormant',
      request_id: 'req-aionrs-dormant',
      binding_state: 'anchor_cleared_awaiting_first_turn',
      new_backend_session_id: null,
      handoff_state: 'none',
      preserved_unread_count: 1,
      boot_generation: 30,
      state_version: 1,
    });

    const aionrsTeam = makeAgyTeam({
      id: 'team-aionrs',
      assistants: [
        {
          slot_id: 'lead-aionrs',
          conversation_id: 'lead-aionrs-conv',
          role: 'leader',
          assistant_backend: 'aionrs',
          assistant_name: 'AionRS Leader',
          status: 'idle',
          context_reset: { supported: false, availability: 'leader_not_targetable' },
          leader_context_reset: { supported: false, availability: 'unsupported' },
        },
        {
          slot_id: 'worker-aionrs',
          conversation_id: 'worker-aionrs-conv',
          role: 'teammate',
          assistant_backend: 'aionrs',
          assistant_name: 'AionRS Worker',
          status: 'dormant',
          context_reset: { supported: true, availability: 'dormant' },
        },
      ],
    });

    const { unmount } = render(
      <MemoryRouter>
        <TeamPage team={aionrsTeam} />
      </MemoryRouter>
    );

    await screen.findByTestId('chat-view-worker-aionrs-conv');
    // Both AionRS slots keep AionrsHeaderModelSelector; leader exposes only the 028
    // idle-reset settings menu item (no leader context-reset or ACP reconnect), while
    // the AionRS teammate exposes Start new context (and hides ACP reconnect).
    expect(screen.getAllByTestId('mock-aionrs-model-selector')).toHaveLength(2);
    const actionButtons = screen.getAllByRole('button', { name: 'team.agentActions.label' });
    expect(actionButtons).toHaveLength(2);

    const leaderMenuTrigger = screen.getByTestId('team-agent-actions-trigger-lead-aionrs');
    const workerMenuTrigger = screen.getByTestId('team-agent-actions-trigger-worker-aionrs');

    await user.click(leaderMenuTrigger);
    expect(await screen.findByTestId('team-agent-action-leader-idle-reset-lead-aionrs')).toBeInTheDocument();
    expect(screen.queryByTestId('team-agent-action-context-reset-lead-aionrs')).not.toBeInTheDocument();
    expect(screen.queryByTestId('team-agent-action-reconnect-lead-aionrs')).not.toBeInTheDocument();
    expect(screen.queryByText('team.agentActions.leaderResetTitle')).not.toBeInTheDocument();
    expect(screen.queryByText('agent.runtimeRestart.tooltip')).not.toBeInTheDocument();
    await user.click(leaderMenuTrigger);

    await user.click(workerMenuTrigger);

    // Start new context is clickable, while ACP runtime reconnect is hidden for AionRS.
    expect(await screen.findByTestId('team-agent-action-context-reset-worker-aionrs')).toBeInTheDocument();
    expect(screen.queryByTestId('team-agent-action-reconnect-worker-aionrs')).not.toBeInTheDocument();
    const resetMenuTitle = screen.getByText('team.agentActions.contextReset.title');
    expect(resetMenuTitle.closest('[role="menuitem"]')).not.toHaveClass('arco-dropdown-menu-disabled');
    expect(screen.queryByText('agent.runtimeRestart.tooltip')).not.toBeInTheDocument();

    await waitFor(() => expect(getComputedStyle(resetMenuTitle).pointerEvents).not.toBe('none'));
    await user.click(resetMenuTitle);
    await submitReset(user);

    await waitFor(() => {
      expect(resetAgentContextMock).toHaveBeenCalledWith(
        expect.objectContaining({
          team_id: 'team-aionrs',
          slot_id: 'worker-aionrs',
          idempotency_key: expect.stringMatching(/^ctxreset-/),
        })
      );
    });

    // Dormant silent clear renders dormant banner copy and dormant success toast (and does not call ACP config revalidation).
    expect(await screen.findByTestId('team-context-reset-banner-worker-aionrs-binding-awaiting')).toHaveTextContent(
      'agent.contextReset.status.dormantCleared'
    );
    expect(messageSuccessMock).toHaveBeenCalledWith('team.agentActions.contextReset.dormantSuccess');
    expect(revalidateAcpConfigOptions).not.toHaveBeenCalled();

    // Re-entering the team after a dormant silent clear hydrates `runtime_status: 'dormant'`
    // from GET /api/teams/{id} and keeps the dormant banner instead of falling back to awaitingFirstTurn.
    unmount();
    const hydratedDormantTeam = makeAgyTeam({
      id: 'team-aionrs-reentry',
      assistants: [
        ...aionrsTeam.assistants.slice(0, 1),
        {
          ...aionrsTeam.assistants[1]!,
          context_reset_state: {
            runtime_status: 'dormant',
            request_id: 'req-dormant-reentry',
            binding_state: 'anchor_cleared_awaiting_first_turn',
            new_backend_session_id: null,
            handoff_state: 'none',
            preserved_unread_count: 0,
            boot_generation: 'boot-dormant-reentry',
            state_version: 1,
          },
        },
      ],
    });
    render(
      <MemoryRouter>
        <TeamPage team={hydratedDormantTeam} />
      </MemoryRouter>
    );
    expect(await screen.findByTestId('team-context-reset-banner-worker-aionrs-binding-awaiting')).toHaveTextContent(
      'agent.contextReset.status.dormantCleared'
    );
  });

  it('renders gentle awaiting-reset banner with subject/fallback, hides for leader, and disables when busy', async () => {
    const team = makeAgyTeam({
      id: 'team-gov-static',
      assistants: [
        {
          slot_id: 'lead-slot',
          conversation_id: 'lead-conv',
          role: 'leader',
          assistant_backend: 'antigravity',
          assistant_name: 'AGY Leader',
          status: 'idle',
          context_reset: { supported: false, availability: 'leader_not_targetable' },
          leader_context_reset: { supported: true, availability: 'ready' },
          awaiting_context_reset: true,
          completed_module_subject: 'Leader should never show banner',
        },
        {
          slot_id: 'worker-subject',
          conversation_id: 'worker-subject-conv',
          role: 'teammate',
          assistant_backend: 'antigravity',
          assistant_name: 'Subject Worker',
          status: 'idle',
          context_reset: { supported: true, availability: 'ready' },
          awaiting_context_reset: true,
          completed_module_task_id: 'task-1',
          completed_module_subject: 'Auth API',
        },
        {
          slot_id: 'worker-generic',
          conversation_id: 'worker-generic-conv',
          role: 'teammate',
          assistant_backend: 'claude',
          assistant_name: 'Busy Worker',
          status: 'active',
          context_reset: { supported: true, availability: 'busy' },
          awaiting_context_reset: true,
          completed_module_task_id: 'task-2',
          completed_module_subject: null,
        },
      ],
    });

    render(
      <MemoryRouter>
        <TeamPage team={team} />
      </MemoryRouter>
    );

    await screen.findByTestId('chat-view-worker-subject-conv');
    // Leader never renders the module-completion awaiting-reset banner or tab dot.
    expect(screen.queryByTestId('team-awaiting-reset-banner-lead-slot')).not.toBeInTheDocument();
    expect(screen.queryByTestId('team-tab-awaiting-reset-lead-slot')).not.toBeInTheDocument();

    // Teammate with completed_module_subject shows subject-specific copy and enabled button.
    const subjectBanner = screen.getByTestId('team-awaiting-reset-banner-worker-subject');
    expect(subjectBanner).toHaveTextContent('team.contextGovernance.awaitingResetWithSubject:Auth API');
    expect(screen.getByTestId('team-awaiting-reset-btn-worker-subject')).toBeEnabled();
    expect(screen.getByTestId('team-tab-awaiting-reset-worker-subject')).toBeInTheDocument();

    // Teammate without subject falls back to generic copy; busy slot disables the one-click button.
    const genericBanner = screen.getByTestId('team-awaiting-reset-banner-worker-generic');
    expect(genericBanner).toHaveTextContent('team.contextGovernance.awaitingResetGeneric');
    expect(screen.getByTestId('team-awaiting-reset-btn-worker-generic')).toBeDisabled();
    expect(screen.getByTestId('team-tab-awaiting-reset-worker-generic')).toBeInTheDocument();
  });

  it('triggers one-click reset modal for AionRS teammate from awaiting-reset banner and avoids stacking with reset receipt banner', async () => {
    const user = userEvent.setup();
    resetAgentContextMock.mockResolvedValueOnce({
      reset_status: 'completed',
      runtime_status: 'dormant',
      request_id: 'req-aionrs-banner',
      binding_state: 'anchor_cleared_awaiting_first_turn',
      new_backend_session_id: null,
      handoff_state: 'none',
      boot_generation: 40,
      state_version: 1,
    });

    const aionrsTeam = makeAgyTeam({
      id: 'team-aionrs-banner',
      assistants: [
        {
          slot_id: 'lead-aionrs',
          conversation_id: 'lead-aionrs-conv',
          role: 'leader',
          assistant_backend: 'aionrs',
          assistant_name: 'AionRS Leader',
          status: 'idle',
          context_reset: { supported: false, availability: 'leader_not_targetable' },
          leader_context_reset: { supported: false, availability: 'unsupported' },
        },
        {
          slot_id: 'worker-aionrs',
          conversation_id: 'worker-aionrs-conv',
          role: 'teammate',
          assistant_backend: 'aionrs',
          assistant_name: 'AionRS Worker',
          status: 'dormant',
          context_reset: { supported: true, availability: 'dormant' },
          awaiting_context_reset: true,
          completed_module_task_id: 'task-aionrs-1',
          completed_module_subject: 'Parser Refactor',
        },
      ],
    });

    render(
      <MemoryRouter>
        <TeamPage team={aionrsTeam} />
      </MemoryRouter>
    );

    await screen.findByTestId('chat-view-worker-aionrs-conv');
    expect(screen.getByTestId('team-awaiting-reset-banner-worker-aionrs')).toHaveTextContent(
      'team.contextGovernance.awaitingResetWithSubject:Parser Refactor'
    );

    await clickWhenReady(user, () => screen.getByTestId('team-awaiting-reset-btn-worker-aionrs'));
    const handoffInput = await screen.findByTestId('context-reset-handoff-input');
    await user.type(handoffInput, '.scratch/module-handoff.md');
    await submitReset(user);

    await waitFor(() => {
      expect(resetAgentContextMock).toHaveBeenCalledWith(
        expect.objectContaining({
          team_id: 'team-aionrs-banner',
          slot_id: 'worker-aionrs',
          handoff_path: '.scratch/module-handoff.md',
          idempotency_key: expect.stringMatching(/^ctxreset-/),
        })
      );
    });

    // Receipt banner is visible -> awaiting-reset banner MUST NOT stack underneath it.
    expect(await screen.findByTestId('team-context-reset-banner-worker-aionrs-binding-awaiting')).toBeInTheDocument();
    expect(screen.queryByTestId('team-awaiting-reset-banner-worker-aionrs')).not.toBeInTheDocument();
    expect(revalidateAcpConfigOptions).not.toHaveBeenCalled();
  });

  it('syncs awaiting-reset banner and TeamTabs badge in real time on team.agentGovernanceChanged WS events', async () => {
    const team = makeAgyTeam({ id: 'team-gov-ws' });
    render(
      <MemoryRouter>
        <TeamPage team={team} />
      </MemoryRouter>
    );

    await screen.findByTestId('chat-view-worker-conv');
    expect(screen.queryByTestId('team-awaiting-reset-banner-worker-slot')).not.toBeInTheDocument();
    expect(screen.queryByTestId('team-tab-awaiting-reset-worker-slot')).not.toBeInTheDocument();

    // Events for another team MUST be ignored.
    act(() => {
      for (const handler of teamEventHandlers.agentGovernanceChanged ?? []) {
        handler({
          team_id: 'other-team',
          slot_id: 'worker-slot',
          awaiting_context_reset: true,
          completed_module_task_id: 'task-other',
          completed_module_subject: 'Wrong Team',
          context_reset_epoch: 1,
          compaction_count: 0,
          context_warning: 'none',
        });
      }
    });
    expect(screen.queryByTestId('team-awaiting-reset-banner-worker-slot')).not.toBeInTheDocument();

    // Matching team_id teammate event immediately surfaces both banner and tab indicator; leader event stays hidden.
    act(() => {
      for (const handler of teamEventHandlers.agentGovernanceChanged ?? []) {
        handler({
          team_id: 'team-gov-ws',
          slot_id: 'lead-slot',
          awaiting_context_reset: true,
          completed_module_task_id: 'task-lead',
          completed_module_subject: 'Lead Task',
          context_reset_epoch: 1,
          compaction_count: 0,
          context_warning: 'none',
        });
        handler({
          team_id: 'team-gov-ws',
          slot_id: 'worker-slot',
          awaiting_context_reset: true,
          completed_module_task_id: 'task-billing',
          completed_module_subject: 'Billing Module',
          context_reset_epoch: 1,
          compaction_count: 1,
          context_warning: 'yellow',
        });
      }
    });

    expect(screen.queryByTestId('team-awaiting-reset-banner-lead-slot')).not.toBeInTheDocument();
    expect(screen.queryByTestId('team-tab-awaiting-reset-lead-slot')).not.toBeInTheDocument();
    expect(screen.getByTestId('team-awaiting-reset-banner-worker-slot')).toHaveTextContent(
      'team.contextGovernance.awaitingResetWithSubject:Billing Module'
    );
    expect(screen.getByTestId('team-tab-awaiting-reset-worker-slot')).toBeInTheDocument();

    // Follow-up WS event clearing awaiting_context_reset immediately hides both banner and tab indicator.
    act(() => {
      for (const handler of teamEventHandlers.agentGovernanceChanged ?? []) {
        handler({
          team_id: 'team-gov-ws',
          slot_id: 'worker-slot',
          awaiting_context_reset: false,
          completed_module_task_id: null,
          completed_module_subject: null,
          context_reset_epoch: 2,
          compaction_count: 0,
          context_warning: 'none',
        });
      }
    });

    expect(screen.queryByTestId('team-awaiting-reset-banner-worker-slot')).not.toBeInTheDocument();
    expect(screen.queryByTestId('team-tab-awaiting-reset-worker-slot')).not.toBeInTheDocument();
  });

  it('shows dismissible yellow compaction banner keyed by context_reset_epoch and re-prompts after epoch advances (Ticket 04)', async () => {
    const user = userEvent.setup();
    const team = makeAgyTeam({ id: 'team-yellow-epoch' });
    team.assistants[1]!.compaction_count = 2;
    team.assistants[1]!.context_warning = 'yellow';
    team.assistants[1]!.context_reset_epoch = 0;

    render(
      <MemoryRouter>
        <TeamPage team={team} />
      </MemoryRouter>
    );

    const workerChatView = await screen.findByTestId('chat-view-worker-conv');
    expect(workerChatView).toHaveAttribute('data-compaction-count', '2');

    // Yellow banner & tab dot render for >= 2 compactions when not awaiting reset
    const banner = screen.getByTestId('team-compaction-yellow-banner-worker-slot');
    expect(banner).toHaveTextContent('team.contextGovernance.compactionYellowBanner:2');
    expect(screen.getByTestId('team-tab-compaction-yellow-worker-slot')).toBeInTheDocument();
    expect(screen.queryByTestId('team-awaiting-reset-banner-worker-slot')).not.toBeInTheDocument();

    // Closing the Arco Alert dismisses the banner locally for epoch 0 without opening any modal
    const closeBtn = banner.querySelector('button.arco-alert-close-btn') as HTMLElement;
    expect(closeBtn).not.toBeNull();
    await user.click(closeBtn);
    expect(screen.queryByTestId('team-compaction-yellow-banner-worker-slot')).not.toBeInTheDocument();

    // Further compaction in the SAME epoch (epoch 0 -> compaction_count 3) keeps banner dismissed
    act(() => {
      for (const handler of teamEventHandlers.agentGovernanceChanged ?? []) {
        handler({
          team_id: 'team-yellow-epoch',
          slot_id: 'worker-slot',
          awaiting_context_reset: false,
          completed_module_task_id: null,
          completed_module_subject: null,
          context_reset_epoch: 0,
          compaction_count: 3,
          context_warning: 'yellow',
        });
      }
    });
    expect(screen.queryByTestId('team-compaction-yellow-banner-worker-slot')).not.toBeInTheDocument();
    expect(screen.getByTestId('chat-view-worker-conv')).toHaveAttribute('data-compaction-count', '3');

    // Resetting context bumps epoch to 1 (clears warning), then reaching 2 compactions in epoch 1 re-displays the banner
    act(() => {
      for (const handler of teamEventHandlers.agentGovernanceChanged ?? []) {
        handler({
          team_id: 'team-yellow-epoch',
          slot_id: 'worker-slot',
          awaiting_context_reset: false,
          completed_module_task_id: null,
          completed_module_subject: null,
          context_reset_epoch: 1,
          compaction_count: 0,
          context_warning: 'none',
        });
      }
    });
    expect(screen.queryByTestId('team-tab-compaction-yellow-worker-slot')).not.toBeInTheDocument();

    act(() => {
      for (const handler of teamEventHandlers.agentGovernanceChanged ?? []) {
        handler({
          team_id: 'team-yellow-epoch',
          slot_id: 'worker-slot',
          awaiting_context_reset: false,
          completed_module_task_id: null,
          completed_module_subject: null,
          context_reset_epoch: 1,
          compaction_count: 2,
          context_warning: 'yellow',
        });
      }
    });
    expect(screen.getByTestId('team-compaction-yellow-banner-worker-slot')).toHaveTextContent(
      'team.contextGovernance.compactionYellowBanner:2'
    );
    expect(screen.getByTestId('team-tab-compaction-yellow-worker-slot')).toBeInTheDocument();
  });

  it('enforces banner and tab priority: ContextResetStatusBanner > awaiting-reset > yellow compaction, synced via WS (Ticket 04)', async () => {
    const team = makeAgyTeam({ id: 'team-yellow-priority' });
    team.assistants[0]!.context_reset_state = {
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_lead_active',
      handoff_state: 'none',
      boot_generation: 1,
      state_version: 1,
    };
    team.assistants[0]!.compaction_count = 2;
    team.assistants[0]!.context_warning = 'yellow';

    render(
      <MemoryRouter>
        <TeamPage team={team} />
      </MemoryRouter>
    );

    await screen.findByTestId('chat-view-worker-conv');

    // Leader has an active ContextResetStatusBanner -> yellow banner MUST NOT stack underneath it
    expect(screen.getByTestId('team-context-reset-banner-lead-slot')).toBeInTheDocument();
    expect(screen.queryByTestId('team-compaction-yellow-banner-lead-slot')).not.toBeInTheDocument();

    // Worker starts clean -> WS pushes compaction_count=2 yellow warning -> banner + yellow dot appear
    expect(screen.queryByTestId('team-compaction-yellow-banner-worker-slot')).not.toBeInTheDocument();
    act(() => {
      for (const handler of teamEventHandlers.agentGovernanceChanged ?? []) {
        handler({
          team_id: 'team-yellow-priority',
          slot_id: 'worker-slot',
          awaiting_context_reset: false,
          completed_module_task_id: null,
          completed_module_subject: null,
          context_reset_epoch: 0,
          compaction_count: 2,
          context_warning: 'yellow',
        });
      }
    });
    expect(screen.getByTestId('team-compaction-yellow-banner-worker-slot')).toHaveTextContent(
      'team.contextGovernance.compactionYellowBanner:2'
    );
    expect(screen.getByTestId('team-tab-compaction-yellow-worker-slot')).toBeInTheDocument();

    // Worker completes module -> awaiting_context_reset=true MUST replace yellow banner & yellow dot (never stack)
    act(() => {
      for (const handler of teamEventHandlers.agentGovernanceChanged ?? []) {
        handler({
          team_id: 'team-yellow-priority',
          slot_id: 'worker-slot',
          awaiting_context_reset: true,
          completed_module_task_id: 'task-99',
          completed_module_subject: 'Payments Module',
          context_reset_epoch: 0,
          compaction_count: 2,
          context_warning: 'yellow',
        });
      }
    });
    expect(screen.getByTestId('team-awaiting-reset-banner-worker-slot')).toBeInTheDocument();
    expect(screen.queryByTestId('team-compaction-yellow-banner-worker-slot')).not.toBeInTheDocument();
    expect(screen.getByTestId('team-tab-awaiting-reset-worker-slot')).toBeInTheDocument();
    expect(screen.queryByTestId('team-tab-compaction-yellow-worker-slot')).not.toBeInTheDocument();
  });

  it('renders warning banner for auto_reset_blocked_reason and prefills first candidate path in confirmation modal (002)', async () => {
    const user = userEvent.setup();
    resetAgentContextMock.mockResolvedValueOnce({
      reset_status: 'completed',
      runtime_status: 'ready',
      request_id: 'req-blocked-fix',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_fixed_99',
      handoff_state: 'dispatched',
      handoff_path: '.scratch/cand-1.md',
      boot_generation: 50,
      state_version: 1,
    });

    const blockedTeam = fromBackendTeam({
      id: 'team-auto-reset-blocked',
      user_id: 'user-1',
      name: 'Blocked Auto Reset Team',
      workspace: 'C:/ExampleWorkspace/team-blocked',
      workspace_mode: 'shared',
      leader_assistant_id: 'lead-slot',
      created_at: 1,
      updated_at: 1,
      assistants: [
        {
          slot_id: 'lead-slot',
          conversation_id: 'lead-conv',
          role: 'lead',
          assistant_backend: 'codex',
          assistant_name: 'Codex Lead',
          status: 'idle',
          context_reset: { supported: false, availability: 'leader_not_targetable' },
          leader_context_reset: { supported: true, availability: 'ready' },
        },
        {
          slot_id: 'worker-missing',
          conversation_id: 'worker-missing-conv',
          role: 'teammate',
          assistant_backend: 'codex',
          assistant_name: 'Missing Worker',
          status: 'idle',
          context_reset: { supported: true, availability: 'ready' },
          awaiting_context_reset: true,
          completed_module_subject: 'Billing',
          context_reset_epoch: 1,
          auto_reset_attempted_epoch: 1,
          auto_reset_blocked_reason: 'missing_path',
          auto_reset_candidate_paths: [],
        },
        {
          slot_id: 'worker-ambiguous',
          conversation_id: 'worker-ambiguous-conv',
          role: 'teammate',
          assistant_backend: 'claude',
          assistant_name: 'Ambiguous Worker',
          status: 'idle',
          context_reset: { supported: true, availability: 'ready' },
          awaiting_context_reset: true,
          completed_module_subject: 'Auth',
          context_reset_epoch: 2,
          auto_reset_attempted_epoch: 2,
          auto_reset_blocked_reason: 'ambiguous_paths',
          auto_reset_candidate_paths: ['.scratch/cand-1.md', '.scratch/cand-2.md'],
        },
        {
          slot_id: 'worker-unreadable',
          conversation_id: 'worker-unreadable-conv',
          role: 'teammate',
          assistant_backend: 'antigravity',
          assistant_name: 'Unreadable Worker',
          status: 'idle',
          context_reset: { supported: true, availability: 'ready' },
          awaiting_context_reset: true,
          context_reset_epoch: 3,
          auto_reset_attempted_epoch: 3,
          auto_reset_blocked_reason: 'unreadable_file',
          auto_reset_candidate_paths: ['.scratch/missing.md'],
        },
      ],
    });

    render(
      <MemoryRouter>
        <TeamPage team={blockedTeam} />
      </MemoryRouter>
    );

    await screen.findByTestId('chat-view-worker-ambiguous-conv');

    const missingBanner = screen.getByTestId('team-awaiting-reset-banner-worker-missing');
    expect(missingBanner).toHaveAttribute('data-blocked-reason', 'missing_path');
    expect(missingBanner.querySelector('.arco-alert-warning')).not.toBeNull();
    expect(missingBanner).toHaveTextContent('team.contextGovernance.autoResetBlockedMissingPath');

    const ambiguousBanner = screen.getByTestId('team-awaiting-reset-banner-worker-ambiguous');
    expect(ambiguousBanner).toHaveAttribute('data-blocked-reason', 'ambiguous_paths');
    expect(ambiguousBanner.querySelector('.arco-alert-warning')).not.toBeNull();
    expect(ambiguousBanner).toHaveTextContent('team.contextGovernance.autoResetBlockedAmbiguousPaths');
    expect(ambiguousBanner).toHaveTextContent('.scratch/cand-1.md');
    expect(ambiguousBanner).toHaveTextContent('.scratch/cand-2.md');

    const unreadableBanner = screen.getByTestId('team-awaiting-reset-banner-worker-unreadable');
    expect(unreadableBanner).toHaveAttribute('data-blocked-reason', 'unreadable_file');
    expect(unreadableBanner.querySelector('.arco-alert-warning')).not.toBeNull();
    expect(unreadableBanner).toHaveTextContent('team.contextGovernance.autoResetBlockedUnreadableFile');

    // Clicking action button on worker-ambiguous opens confirmation modal pre-filled with first candidate path
    await clickWhenReady(user, () => screen.getByTestId('team-awaiting-reset-btn-worker-ambiguous'));
    const handoffInput = (await screen.findByTestId('context-reset-handoff-input')) as HTMLInputElement;
    expect(handoffInput.value).toBe('.scratch/cand-1.md');

    await submitReset(user);

    await waitFor(() => {
      expect(resetAgentContextMock).toHaveBeenCalledWith(
        expect.objectContaining({
          team_id: 'team-auto-reset-blocked',
          slot_id: 'worker-ambiguous',
          handoff_path: '.scratch/cand-1.md',
          idempotency_key: expect.stringMatching(/^ctxreset-/),
        })
      );
    });

    // WS governance update clearing blocked state on worker-missing restores clean state
    act(() => {
      for (const handler of teamEventHandlers.agentGovernanceChanged ?? []) {
        handler({
          team_id: 'team-auto-reset-blocked',
          slot_id: 'worker-missing',
          awaiting_context_reset: false,
          completed_module_task_id: null,
          completed_module_subject: null,
          context_reset_epoch: 2,
          compaction_count: 0,
          context_warning: 'none',
          auto_reset_attempted_epoch: null,
          auto_reset_blocked_reason: null,
          auto_reset_candidate_paths: [],
        });
      }
    });
    expect(screen.queryByTestId('team-awaiting-reset-banner-worker-missing')).not.toBeInTheDocument();
  });

  it('keeps leader resetting state and self-reset completion alive after the folded dropdown collapses (020)', async () => {
    const user = userEvent.setup();
    let resolveSelfReset: ((value: unknown) => void) | null = null;
    selfResetAgentContextMock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveSelfReset = resolve;
        })
    );

    render(
      <MemoryRouter>
        <TeamPage team={makeAgyTeam({ id: 'team-leader-fold-state' })} />
      </MemoryRouter>
    );

    await screen.findByTestId('chat-view-lead-conv');
    const leaderTrigger = screen.getByTestId('team-agent-actions-trigger-lead-slot');
    expect(screen.queryByTestId('team-agent-action-context-reset-lead-slot')).not.toBeInTheDocument();

    await openLeaderReset(user, 'lead-slot');

    // Dropdown has collapsed while the leader confirmation modal stays open with leader-specific copy.
    expect(await screen.findByText('team.agentActions.contextReset.leaderConfirmContent')).toBeInTheDocument();
    await user.type(await screen.findByTestId('context-reset-handoff-input'), '.scratch/leader-folded-handoff.md');
    await submitReset(user);

    await waitFor(() => {
      expect(selfResetAgentContextMock).toHaveBeenCalledWith(
        expect.objectContaining({
          team_id: 'team-leader-fold-state',
          slot_id: 'lead-slot',
          handoff_path: '.scratch/leader-folded-handoff.md',
          idempotency_key: expect.stringMatching(/^ctxreset-/),
        })
      );
    });

    // Outer persistent container preserves resetting state even though the menu popup is closed.
    await waitFor(() => expect(leaderTrigger).toHaveClass('arco-btn-loading'));

    await act(async () => {
      resolveSelfReset?.({
        reset_status: 'completed',
        runtime_status: 'ready',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_leader_folded_ok',
        handoff_state: 'dispatched',
        handoff_path: '.scratch/leader-folded-handoff.md',
        boot_generation: 33,
        state_version: 1,
      });
    });

    expect(await screen.findByTestId('team-context-reset-banner-lead-slot-binding-bound')).toHaveTextContent(
      'agent.contextReset.status.boundWithId:ses_leader_folded_ok'
    );
    await waitFor(() => expect(leaderTrigger).not.toHaveClass('arco-btn-loading'));
    expect(revalidateAcpConfigOptions).toHaveBeenCalledWith('lead-conv');
  });

  it('renders role-specific compaction yellow banner and tab tooltip copy for leader, deputy, and regular teammate (025)', async () => {
    const team = makeAgyTeam({
      id: 'team-yellow-role-copy',
      assistants: [
        {
          slot_id: 'lead-slot',
          conversation_id: 'lead-conv',
          role: 'leader',
          assistant_backend: 'antigravity',
          assistant_name: 'Main Lead',
          status: 'idle',
          context_reset: { supported: false, availability: 'leader_not_targetable' },
          leader_context_reset: { supported: true, availability: 'ready' },
          compaction_count: 2,
          context_warning: 'yellow',
          context_reset_epoch: 0,
        },
        {
          slot_id: 'deputy-slot',
          conversation_id: 'deputy-conv',
          role: 'teammate',
          deputy: true,
          assistant_backend: 'codex',
          assistant_name: 'Deputy Codex',
          status: 'idle',
          context_reset: { supported: true, availability: 'ready' },
          compaction_count: 3,
          context_warning: 'yellow',
          context_reset_epoch: 0,
        },
        {
          slot_id: 'worker-slot',
          conversation_id: 'worker-conv',
          role: 'teammate',
          deputy: false,
          assistant_backend: 'claude',
          assistant_name: 'Regular Worker',
          status: 'idle',
          context_reset: { supported: true, availability: 'ready' },
          compaction_count: 2,
          context_warning: 'yellow',
          context_reset_epoch: 0,
        },
      ],
    });

    render(
      <MemoryRouter>
        <TeamPage team={team} />
      </MemoryRouter>
    );

    await screen.findByTestId('chat-view-worker-conv');

    expect(screen.getByTestId('team-compaction-yellow-banner-lead-slot')).toHaveTextContent(
      'team.contextGovernance.compactionYellowBannerLeader:2'
    );
    expect(screen.getByTestId('team-tab-compaction-yellow-lead-slot')).toHaveAttribute(
      'aria-label',
      'team.contextGovernance.tabCompactionYellowTooltipLeader:2'
    );

    expect(screen.getByTestId('team-compaction-yellow-banner-deputy-slot')).toHaveTextContent(
      'team.contextGovernance.compactionYellowBannerDeputy:3'
    );
    expect(screen.getByTestId('team-tab-compaction-yellow-deputy-slot')).toHaveAttribute(
      'aria-label',
      'team.contextGovernance.tabCompactionYellowTooltipDeputy:3'
    );

    expect(screen.getByTestId('team-compaction-yellow-banner-worker-slot')).toHaveTextContent(
      'team.contextGovernance.compactionYellowBanner:2'
    );
    expect(screen.getByTestId('team-tab-compaction-yellow-worker-slot')).toHaveAttribute(
      'aria-label',
      'team.contextGovernance.tabCompactionYellowTooltip:2'
    );
  });

  it('triggers one-click context reset from compaction yellow banner for deputy, supported leader, and teammate with loading state and modal parity (025)', async () => {
    const user = userEvent.setup();
    let resolveDeputyReset: ((value: unknown) => void) | null = null;
    let resolveLeaderReset: ((value: unknown) => void) | null = null;

    resetAgentContextMock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveDeputyReset = resolve;
        })
    );
    selfResetAgentContextMock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveLeaderReset = resolve;
        })
    );

    const team = makeAgyTeam({
      id: 'team-yellow-one-click',
      assistants: [
        {
          slot_id: 'lead-slot',
          conversation_id: 'lead-conv',
          role: 'leader',
          assistant_backend: 'antigravity',
          assistant_name: 'Main Lead',
          status: 'idle',
          context_reset: { supported: false, availability: 'leader_not_targetable' },
          leader_context_reset: { supported: true, availability: 'ready' },
          compaction_count: 2,
          context_warning: 'yellow',
          context_reset_epoch: 0,
        },
        {
          slot_id: 'deputy-slot',
          conversation_id: 'deputy-conv',
          role: 'teammate',
          deputy: true,
          assistant_backend: 'codex',
          assistant_name: 'Deputy Codex',
          status: 'idle',
          context_reset: { supported: true, availability: 'ready' },
          compaction_count: 3,
          context_warning: 'yellow',
          context_reset_epoch: 0,
        },
        {
          slot_id: 'worker-slot',
          conversation_id: 'worker-conv',
          role: 'teammate',
          deputy: false,
          assistant_backend: 'claude',
          assistant_name: 'Regular Worker',
          status: 'idle',
          context_reset: { supported: true, availability: 'ready' },
          compaction_count: 2,
          context_warning: 'yellow',
          context_reset_epoch: 0,
        },
      ],
    });

    render(
      <MemoryRouter>
        <TeamPage team={team} />
      </MemoryRouter>
    );

    await screen.findByTestId('chat-view-worker-conv');

    // All 3 supported slots show the Start new context button to the left of the close button.
    for (const slotId of ['lead-slot', 'deputy-slot', 'worker-slot']) {
      const banner = screen.getByTestId(`team-compaction-yellow-banner-${slotId}`);
      const resetBtn = within(banner).getByTestId(`team-compaction-yellow-reset-${slotId}`);
      const closeBtn = banner.querySelector('button.arco-alert-close-btn') as HTMLElement;
      expect(resetBtn).toBeEnabled();
      expect(resetBtn).toHaveTextContent('team.contextGovernance.startNewContext');
      expect(closeBtn).not.toBeNull();
      expect(resetBtn.compareDocumentPosition(closeBtn) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    }

    // 1. Deputy one-click reset -> teammate confirmation modal -> loading state -> resetAgentContext -> receipt banner replaces yellow banner.
    await clickWhenReady(user, () => screen.getByTestId('team-compaction-yellow-reset-deputy-slot'));
    expect(await screen.findByText('team.agentActions.contextReset.confirmContent')).toBeInTheDocument();
    await user.type(await screen.findByTestId('context-reset-handoff-input'), '.scratch/deputy-wave-handoff.md');
    await submitReset(user);

    await waitFor(() => {
      expect(resetAgentContextMock).toHaveBeenCalledWith(
        expect.objectContaining({
          team_id: 'team-yellow-one-click',
          slot_id: 'deputy-slot',
          handoff_path: '.scratch/deputy-wave-handoff.md',
          idempotency_key: expect.stringMatching(/^ctxreset-/),
        })
      );
    });
    expect(selfResetAgentContextMock).not.toHaveBeenCalled();

    const deputyBtnInFlight = screen.getByTestId('team-compaction-yellow-reset-deputy-slot');
    await waitFor(() => expect(deputyBtnInFlight).toHaveClass('arco-btn-loading'));
    expect(deputyBtnInFlight).toBeDisabled();

    await act(async () => {
      resolveDeputyReset?.({
        reset_status: 'completed',
        runtime_status: 'ready',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_deputy_fresh_01',
        handoff_state: 'dispatched',
        handoff_path: '.scratch/deputy-wave-handoff.md',
        boot_generation: 70,
        state_version: 1,
      });
    });

    expect(await screen.findByTestId('team-context-reset-banner-deputy-slot-binding-bound')).toHaveTextContent(
      'agent.contextReset.status.boundWithId:ses_deputy_fresh_01'
    );
    expect(screen.queryByTestId('team-compaction-yellow-banner-deputy-slot')).not.toBeInTheDocument();

    // 2. Supported leader one-click reset -> leader confirmation modal -> loading state -> selfResetAgentContext -> receipt banner replaces yellow banner.
    Modal.destroyAll();
    await clickWhenReady(user, () => screen.getByTestId('team-compaction-yellow-reset-lead-slot'));
    expect(await screen.findByText('team.agentActions.contextReset.leaderConfirmContent')).toBeInTheDocument();
    await user.type(await screen.findByTestId('context-reset-handoff-input'), '.scratch/leader-milestone-handoff.md');
    await submitReset(user);

    await waitFor(() => {
      expect(selfResetAgentContextMock).toHaveBeenCalledWith(
        expect.objectContaining({
          team_id: 'team-yellow-one-click',
          slot_id: 'lead-slot',
          handoff_path: '.scratch/leader-milestone-handoff.md',
          idempotency_key: expect.stringMatching(/^ctxreset-/),
        })
      );
    });

    const leaderBtnInFlight = screen.getByTestId('team-compaction-yellow-reset-lead-slot');
    await waitFor(() => expect(leaderBtnInFlight).toHaveClass('arco-btn-loading'));
    expect(leaderBtnInFlight).toBeDisabled();

    await act(async () => {
      resolveLeaderReset?.({
        reset_status: 'completed',
        runtime_status: 'ready',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_leader_fresh_02',
        handoff_state: 'dispatched',
        handoff_path: '.scratch/leader-milestone-handoff.md',
        boot_generation: 71,
        state_version: 1,
      });
    });

    expect(await screen.findByTestId('team-context-reset-banner-lead-slot-binding-bound')).toHaveTextContent(
      'agent.contextReset.status.boundWithId:ses_leader_fresh_02'
    );
    expect(screen.queryByTestId('team-compaction-yellow-banner-lead-slot')).not.toBeInTheDocument();

    // 3. Regular teammate button opens confirmation modal; canceling keeps banner and close button still dismisses without reset.
    Modal.destroyAll();
    await clickWhenReady(user, () => screen.getByTestId('team-compaction-yellow-reset-worker-slot'));
    expect(await screen.findByText('team.agentActions.contextReset.confirmContent')).toBeInTheDocument();
    await clickWhenReady(user, () => screen.getByRole('button', { name: 'common.cancel' }));
    expect(resetAgentContextMock).toHaveBeenCalledTimes(1);

    const workerCloseBtn = screen
      .getByTestId('team-compaction-yellow-banner-worker-slot')
      .querySelector('button.arco-alert-close-btn') as HTMLElement;
    await user.click(workerCloseBtn);
    expect(screen.queryByTestId('team-compaction-yellow-banner-worker-slot')).not.toBeInTheDocument();
  });

  it('disables compaction yellow banner reset button with busy tooltip reason and hides it when unsupported (025)', async () => {
    const user = userEvent.setup();
    getRunStateMock.mockResolvedValue({
      session_generation: 'gen-yellow-busy',
      active_run: null,
      slot_work: [
        {
          slot_id: 'lead-slot',
          role: 'lead',
          state: 'running',
          queued_foreground_count: 0,
          queued_background_count: 0,
          active_turn_id: 'turn-lead-busy',
          active_turn_started_at_ms: 1,
          active_turn_elapsed_ms: 10,
          active_turn_slow: false,
          active_turn_slow_threshold_ms: 60000,
          blocked_reason: null,
          team_run_id: null,
        },
        {
          slot_id: 'deputy-slot',
          role: 'teammate',
          state: 'queued',
          queued_foreground_count: 1,
          queued_background_count: 0,
          active_turn_id: null,
          active_turn_started_at_ms: null,
          active_turn_elapsed_ms: null,
          active_turn_slow: null,
          active_turn_slow_threshold_ms: null,
          blocked_reason: null,
          team_run_id: null,
        },
      ],
    });

    const busyTeam = makeAgyTeam({
      id: 'team-yellow-busy',
      assistants: [
        {
          slot_id: 'lead-slot',
          conversation_id: 'lead-conv',
          role: 'leader',
          assistant_backend: 'antigravity',
          assistant_name: 'Busy Lead',
          status: 'active',
          context_reset: { supported: false, availability: 'leader_not_targetable' },
          leader_context_reset: { supported: true, availability: 'ready' },
          compaction_count: 2,
          context_warning: 'yellow',
        },
        {
          slot_id: 'deputy-slot',
          conversation_id: 'deputy-conv',
          role: 'teammate',
          deputy: true,
          assistant_backend: 'codex',
          assistant_name: 'Busy Deputy',
          status: 'active',
          context_reset: { supported: true, availability: 'ready' },
          compaction_count: 3,
          context_warning: 'yellow',
        },
      ],
    });

    const { unmount } = render(
      <MemoryRouter>
        <TeamPage team={busyTeam} />
      </MemoryRouter>
    );

    await screen.findByTestId('chat-view-deputy-conv');

    const leaderResetBtn = screen.getByTestId('team-compaction-yellow-reset-lead-slot');
    const deputyResetBtn = screen.getByTestId('team-compaction-yellow-reset-deputy-slot');
    await waitFor(() => expect(leaderResetBtn).toBeDisabled());
    await waitFor(() => expect(deputyResetBtn).toBeDisabled());

    // Hovering the disabled button's tooltip wrapper surfaces the busy disabled reason.
    await user.hover(deputyResetBtn.parentElement as HTMLElement);
    expect(await screen.findByText('team.agentActions.disabled.busy')).toBeInTheDocument();
    await user.unhover(deputyResetBtn.parentElement as HTMLElement);

    await user.hover(leaderResetBtn.parentElement as HTMLElement);
    expect(await screen.findByText('team.agentActions.disabled.busy')).toBeInTheDocument();
    unmount();

    // Unsupported leader (aionrs) and unsupported deputy keep role copy and omit the reset button.
    getRunStateMock.mockResolvedValue({ session_generation: null, active_run: null, slot_work: [] });
    const unsupportedTeam = fromBackendTeam({
      id: 'team-yellow-unsupported',
      user_id: 'user-1',
      name: 'Unsupported Reset Team',
      workspace: 'C:/ExampleWorkspace/team-unsupported',
      workspace_mode: 'shared',
      leader_assistant_id: 'lead-aionrs',
      created_at: 1,
      updated_at: 1,
      assistants: [
        {
          slot_id: 'lead-aionrs',
          conversation_id: 'lead-aionrs-conv',
          role: 'lead',
          assistant_backend: 'aionrs',
          assistant_name: 'AionRS Lead',
          status: 'idle',
          context_reset: { supported: false, availability: 'leader_not_targetable' },
          leader_context_reset: { supported: false, availability: 'unsupported' },
          compaction_count: 2,
          context_warning: 'yellow',
        },
        {
          slot_id: 'deputy-unsupported',
          conversation_id: 'deputy-aionrs-conv',
          role: 'teammate',
          deputy: true,
          assistant_backend: 'aionrs',
          assistant_name: 'Unsupported Deputy',
          status: 'idle',
          context_reset: { supported: false, availability: 'unsupported' },
          compaction_count: 3,
          context_warning: 'yellow',
        },
      ],
    });

    render(
      <MemoryRouter>
        <TeamPage team={unsupportedTeam} />
      </MemoryRouter>
    );

    await screen.findByTestId('chat-view-deputy-aionrs-conv');
    expect(screen.getByTestId('team-compaction-yellow-banner-lead-aionrs')).toHaveTextContent(
      'team.contextGovernance.compactionYellowBannerLeader:2'
    );
    expect(screen.queryByTestId('team-compaction-yellow-reset-lead-aionrs')).not.toBeInTheDocument();

    expect(screen.getByTestId('team-compaction-yellow-banner-deputy-unsupported')).toHaveTextContent(
      'team.contextGovernance.compactionYellowBannerDeputy:3'
    );
    expect(screen.queryByTestId('team-compaction-yellow-reset-deputy-unsupported')).not.toBeInTheDocument();
  });

  it('disables compaction yellow banner reset with busy reason while same-slot reconnect is in flight and recovers after settlement (025)', async () => {
    const user = userEvent.setup();
    let resolveRestart: (() => void) | null = null;
    restartAgentRuntimeMock.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          resolveRestart = resolve;
        })
    );
    resetAgentContextMock.mockResolvedValueOnce({
      reset_status: 'completed',
      runtime_status: 'ready',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_after_reconnect_01',
      handoff_state: 'none',
      boot_generation: 80,
      state_version: 1,
    });

    const team = makeAgyTeam({
      id: 'team-yellow-reconnect-inflight',
      assistants: [
        {
          slot_id: 'lead-slot',
          conversation_id: 'lead-conv',
          role: 'leader',
          assistant_backend: 'antigravity',
          assistant_name: 'Main Lead',
          status: 'idle',
          context_reset: { supported: false, availability: 'leader_not_targetable' },
          leader_context_reset: { supported: true, availability: 'ready' },
        },
        {
          slot_id: 'worker-a',
          conversation_id: 'worker-a-conv',
          role: 'teammate',
          assistant_backend: 'codex',
          assistant_name: 'Codex Worker',
          status: 'idle',
          context_reset: { supported: true, availability: 'ready' },
          compaction_count: 2,
          context_warning: 'yellow',
          context_reset_epoch: 0,
        },
        {
          slot_id: 'worker-b',
          conversation_id: 'worker-b-conv',
          role: 'teammate',
          assistant_backend: 'claude',
          assistant_name: 'Sibling Worker',
          status: 'idle',
          context_reset: { supported: true, availability: 'ready' },
          compaction_count: 2,
          context_warning: 'yellow',
          context_reset_epoch: 0,
        },
      ],
    });
    teamGetMock.mockResolvedValue(team);

    render(
      <SWRConfig value={{ provider: () => new Map() }}>
        <MemoryRouter>
          <TeamPage team={team} />
        </MemoryRouter>
      </SWRConfig>
    );

    await screen.findByTestId('chat-view-worker-b-conv');
    const workerAResetBtn = screen.getByTestId('team-compaction-yellow-reset-worker-a');
    const workerBResetBtn = screen.getByTestId('team-compaction-yellow-reset-worker-b');
    expect(workerAResetBtn).toBeEnabled();
    expect(workerBResetBtn).toBeEnabled();

    // Confirm runtime reconnect on worker-a, then dismiss the confirm modal while restart IPC stays in flight.
    await openSlotActionsMenu(user, 'worker-a');
    await clickWhenReady(user, () => screen.getByTestId('team-agent-action-reconnect-worker-a'));
    const restartPrompt = await screen.findByText('agent.runtimeRestart.confirmContent');
    const restartModal = restartPrompt.closest('.arco-modal') as HTMLElement;
    expect(restartModal).not.toBeNull();
    await clickWhenReady(user, () => within(restartModal).getByRole('button', { name: 'common.confirm' }));

    await waitFor(() =>
      expect(restartAgentRuntimeMock).toHaveBeenCalledWith({
        team_id: 'team-yellow-reconnect-inflight',
        slot_id: 'worker-a',
      })
    );
    await waitFor(() =>
      expect(screen.getByTestId('team-agent-actions-trigger-worker-a')).toHaveClass('arco-btn-loading')
    );

    await clickWhenReady(user, () => within(restartModal).getByRole('button', { name: 'common.cancel' }));
    await waitFor(() => expect(screen.queryByText('agent.runtimeRestart.confirmContent')).not.toBeInTheDocument());

    // While reconnect is still in flight on worker-a, its yellow banner button MUST be disabled with busy reason,
    // must not open the reset confirmation modal or invoke reset IPC, while sibling worker-b remains enabled.
    await waitFor(() => expect(workerAResetBtn).toBeDisabled());
    expect(workerBResetBtn).toBeEnabled();

    fireEvent.click(workerAResetBtn);
    expect(screen.queryByTestId('context-reset-handoff-input')).not.toBeInTheDocument();
    expect(resetAgentContextMock).not.toHaveBeenCalled();

    await user.hover(workerAResetBtn.parentElement as HTMLElement);
    expect(await screen.findByText('team.agentActions.disabled.busy')).toBeInTheDocument();
    await user.unhover(workerAResetBtn.parentElement as HTMLElement);

    // Once reconnect settles, both the menu loading state and the yellow banner reset button recover.
    await act(async () => {
      resolveRestart?.();
    });

    await waitFor(() =>
      expect(screen.getByTestId('team-agent-actions-trigger-worker-a')).not.toHaveClass('arco-btn-loading')
    );
    await waitFor(() => expect(workerAResetBtn).toBeEnabled());

    await clickWhenReady(user, () => screen.getByTestId('team-compaction-yellow-reset-worker-a'));
    expect(await screen.findByTestId('context-reset-handoff-input')).toBeInTheDocument();
    await submitReset(user);

    await waitFor(() => {
      expect(resetAgentContextMock).toHaveBeenCalledTimes(1);
      expect(resetAgentContextMock).toHaveBeenCalledWith(
        expect.objectContaining({
          team_id: 'team-yellow-reconnect-inflight',
          slot_id: 'worker-a',
        })
      );
    });
  });

  it('disables compaction yellow banner reset with busy reason while same-slot deputy mutation is in flight and recovers after settlement (025)', async () => {
    const user = userEvent.setup();
    let resolveSetDeputy: ((value: TTeam) => void) | null = null;

    const initialTeam = makeAgyTeam({
      id: 'team-yellow-deputy-inflight',
      assistants: [
        {
          slot_id: 'lead-slot',
          conversation_id: 'lead-conv',
          role: 'leader',
          assistant_backend: 'antigravity',
          assistant_name: 'Main Lead',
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
          compaction_count: 2,
          context_warning: 'yellow',
          context_reset_epoch: 0,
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
          compaction_count: 2,
          context_warning: 'yellow',
          context_reset_epoch: 0,
        },
      ],
    });
    const updatedTeam: TTeam = {
      ...initialTeam,
      assistants: initialTeam.assistants.map((assistant) => ({
        ...assistant,
        deputy: assistant.slot_id === 'worker-a',
      })),
    };
    let currentServerTeam = initialTeam;
    teamGetMock.mockImplementation(async () => currentServerTeam);
    setDeputyMock.mockImplementationOnce(
      () =>
        new Promise<TTeam>((resolve) => {
          resolveSetDeputy = (nextTeam: TTeam) => {
            currentServerTeam = nextTeam;
            resolve(nextTeam);
          };
        })
    );
    resetAgentContextMock.mockResolvedValueOnce({
      reset_status: 'completed',
      runtime_status: 'ready',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_after_deputy_01',
      handoff_state: 'none',
      boot_generation: 81,
      state_version: 1,
    });

    render(
      <SWRConfig value={{ provider: () => new Map() }}>
        <MemoryRouter>
          <TeamPage team={initialTeam} />
        </MemoryRouter>
      </SWRConfig>
    );

    await screen.findByTestId('chat-view-worker-b-conv');
    const workerAResetBtn = screen.getByTestId('team-compaction-yellow-reset-worker-a');
    const workerBResetBtn = screen.getByTestId('team-compaction-yellow-reset-worker-b');
    expect(workerAResetBtn).toBeEnabled();
    expect(workerBResetBtn).toBeEnabled();

    // Trigger Set as Deputy Leader on worker-a and hold the PUT request in flight.
    await openSlotActionsMenu(user, 'worker-a');
    await clickWhenReady(user, () => screen.getByTestId('team-agent-action-deputy-worker-a'));

    await waitFor(() =>
      expect(setDeputyMock).toHaveBeenCalledWith({
        team_id: 'team-yellow-deputy-inflight',
        slot_id: 'worker-a',
      })
    );
    await waitFor(() =>
      expect(screen.getByTestId('team-agent-actions-trigger-worker-a')).toHaveClass('arco-btn-loading')
    );

    // While deputy mutation is in flight on worker-a, its yellow banner button MUST be disabled with busy reason,
    // must not open the reset confirmation modal or invoke reset IPC, while sibling worker-b remains enabled.
    await waitFor(() => expect(workerAResetBtn).toBeDisabled());
    expect(workerBResetBtn).toBeEnabled();

    fireEvent.click(workerAResetBtn);
    expect(screen.queryByTestId('context-reset-handoff-input')).not.toBeInTheDocument();
    expect(resetAgentContextMock).not.toHaveBeenCalled();

    await user.hover(workerAResetBtn.parentElement as HTMLElement);
    expect(await screen.findByText('team.agentActions.disabled.busy')).toBeInTheDocument();
    await user.unhover(workerAResetBtn.parentElement as HTMLElement);

    // Once deputy mutation settles, banner updates to deputy copy and reset button recovers.
    await act(async () => {
      resolveSetDeputy?.(updatedTeam);
    });

    await waitFor(() =>
      expect(screen.getByTestId('team-agent-actions-trigger-worker-a')).not.toHaveClass('arco-btn-loading')
    );
    await waitFor(() => expect(workerAResetBtn).toBeEnabled());
    expect(screen.getByTestId('team-compaction-yellow-banner-worker-a')).toHaveTextContent(
      'team.contextGovernance.compactionYellowBannerDeputy:2'
    );

    await clickWhenReady(user, () => screen.getByTestId('team-compaction-yellow-reset-worker-a'));
    expect(await screen.findByTestId('context-reset-handoff-input')).toBeInTheDocument();
    await submitReset(user);

    await waitFor(() => {
      expect(resetAgentContextMock).toHaveBeenCalledTimes(1);
      expect(resetAgentContextMock).toHaveBeenCalledWith(
        expect.objectContaining({
          team_id: 'team-yellow-deputy-inflight',
          slot_id: 'worker-a',
        })
      );
    });
  });

  describe('Team leader idle auto-reset settings modal, banner sync, manual reset clearing, and isolation (028)', () => {
    it('opens TeamLeaderIdleResetModal only from leader three-dot menu, saves inherit/disabled/custom policies, and shows unsupported notice for aionrs leader', async () => {
      const user = userEvent.setup();
      getGlobalLeaderIdleResetPolicyMock.mockResolvedValue({
        enabled: true,
        idle_hours: 12,
        require_no_active_tasks: true,
      });
      getTeamLeaderIdleResetPolicyMock.mockResolvedValue({ mode: 'inherit' });

      const { unmount } = render(
        <SWRConfig value={{ provider: () => new Map() }}>
          <MemoryRouter>
            <TeamPage team={makeAgyTeam({ id: 'team-idle-modal' })} />
          </MemoryRouter>
        </SWRConfig>
      );

      await screen.findByTestId('chat-view-worker-conv');

      // Teammate three-dot menu MUST NOT include leader idle auto-reset settings.
      await openSlotActionsMenu(user, 'worker-slot');
      expect(screen.queryByTestId('team-agent-action-leader-idle-reset-worker-slot')).not.toBeInTheDocument();

      // Leader three-dot menu opens the dedicated policy modal.
      await openSlotActionsMenu(user, 'lead-slot');
      await clickWhenReady(user, () => screen.getByTestId('team-agent-action-leader-idle-reset-lead-slot'));

      const modal = await screen.findByTestId('team-leader-idle-reset-modal');
      await waitFor(() => {
        expect(getTeamLeaderIdleResetPolicyMock).toHaveBeenCalledWith({ team_id: 'team-idle-modal' });
      });
      expect(within(modal).getByTestId('team-leader-idle-reset-global-summary')).toHaveTextContent(
        'team.leaderIdleReset.globalEnabledSummary:12'
      );
      expect(within(modal).queryByTestId('team-leader-idle-reset-unsupported-alert')).not.toBeInTheDocument();

      // Switch to custom mode, edit hours and toggle require_no_active_tasks, then save.
      await user.click(within(modal).getByTestId('team-leader-idle-reset-mode-custom'));
      const customFields = await within(modal).findByTestId('team-leader-idle-reset-custom-fields');
      const hoursEl = within(customFields).getByTestId('team-leader-idle-reset-hours-input');
      const hoursInput = (hoursEl.tagName === 'INPUT' ? hoursEl : hoursEl.querySelector('input')) as HTMLInputElement;
      const tasksSwitch = within(customFields).getByTestId('team-leader-idle-reset-tasks-switch');

      await user.clear(hoursInput);
      await user.type(hoursInput, '36');
      fireEvent.blur(hoursInput);
      await user.click(tasksSwitch);

      await clickWhenReady(user, () => screen.getByTestId('team-leader-idle-reset-save-btn'));
      await waitFor(() => {
        expect(setTeamLeaderIdleResetPolicyMock).toHaveBeenCalledWith({
          team_id: 'team-idle-modal',
          policy: {
            mode: 'custom',
            idle_hours: 36,
            require_no_active_tasks: false,
          },
        });
      });
      expect(messageSuccessMock).toHaveBeenCalledWith('team.leaderIdleReset.saveSuccess');

      // Reopen and save disabled mode.
      getTeamLeaderIdleResetPolicyMock.mockResolvedValueOnce({
        mode: 'custom',
        idle_hours: 36,
        require_no_active_tasks: false,
      });
      await openSlotActionsMenu(user, 'lead-slot');
      await clickWhenReady(user, () => screen.getByTestId('team-agent-action-leader-idle-reset-lead-slot'));
      const modalDisabled = await screen.findByTestId('team-leader-idle-reset-modal');
      await waitFor(() => {
        expect(within(modalDisabled).getByTestId('team-leader-idle-reset-custom-fields')).toBeInTheDocument();
      });
      await user.click(within(modalDisabled).getByTestId('team-leader-idle-reset-mode-disabled'));
      await clickWhenReady(user, () => screen.getByTestId('team-leader-idle-reset-save-btn'));
      await waitFor(() => {
        expect(setTeamLeaderIdleResetPolicyMock).toHaveBeenCalledWith({
          team_id: 'team-idle-modal',
          policy: { mode: 'disabled' },
        });
      });

      // Reopen and save inherit mode.
      getTeamLeaderIdleResetPolicyMock.mockResolvedValueOnce({ mode: 'disabled' });
      await openSlotActionsMenu(user, 'lead-slot');
      await clickWhenReady(user, () => screen.getByTestId('team-agent-action-leader-idle-reset-lead-slot'));
      const modalInherit = await screen.findByTestId('team-leader-idle-reset-modal');
      await waitFor(() => {
        const disabledRadio = within(modalInherit)
          .getByTestId('team-leader-idle-reset-mode-disabled')
          .querySelector('input');
        expect(disabledRadio).toBeChecked();
      });
      await user.click(within(modalInherit).getByTestId('team-leader-idle-reset-mode-inherit'));
      await clickWhenReady(user, () => screen.getByTestId('team-leader-idle-reset-save-btn'));
      await waitFor(() => {
        expect(setTeamLeaderIdleResetPolicyMock).toHaveBeenCalledWith({
          team_id: 'team-idle-modal',
          policy: { mode: 'inherit' },
        });
      });
      unmount();

      // Reopen on an aionrs leader -> unsupported notice shown and save disabled.
      const aionrsTeam = fromBackendTeam({
        id: 'team-aionrs-lead',
        user_id: 'user-1',
        name: 'AionRS Team',
        workspace: 'C:/ExampleWorkspace/aionrs',
        workspace_mode: 'shared',
        leader_assistant_id: 'lead-aionrs',
        created_at: 1,
        updated_at: 1,
        assistants: [
          {
            slot_id: 'lead-aionrs',
            conversation_id: 'lead-aionrs-conv',
            role: 'lead',
            assistant_backend: 'aionrs',
            assistant_name: 'AionRS Leader',
            status: 'idle',
            context_reset: { supported: false, availability: 'leader_not_targetable' },
            leader_context_reset: { supported: false, availability: 'unsupported' },
          },
        ],
      });

      render(
        <SWRConfig value={{ provider: () => new Map() }}>
          <MemoryRouter>
            <TeamPage team={aionrsTeam} />
          </MemoryRouter>
        </SWRConfig>
      );

      await screen.findByTestId('chat-view-lead-aionrs-conv');
      await openSlotActionsMenu(user, 'lead-aionrs');
      await clickWhenReady(user, () => screen.getByTestId('team-agent-action-leader-idle-reset-lead-aionrs'));

      const unsupportedModal = await screen.findByTestId('team-leader-idle-reset-modal');
      expect(within(unsupportedModal).getByTestId('team-leader-idle-reset-unsupported-alert')).toHaveTextContent(
        'team.leaderIdleReset.unsupportedNotice'
      );
      expect(screen.getByTestId('team-leader-idle-reset-save-btn')).toBeDisabled();
    });

    it('renders leader auto-idle reset banner from WS & reconnect snapshots, clears it on manual reset without misreport, blocks stale GET overwrite, and isolates teams', async () => {
      const receiptAt = Date.now();
      const initialTeam = makeAgyTeam({ id: 'team-idle-banner' });
      initialTeam.assistants[0]!.context_reset_epoch = 0;

      let resolveStaleGet: ((team: TTeam) => void) | null = null;
      teamGetMock.mockResolvedValue(initialTeam);

      const { rerender } = render(
        <SWRConfig value={{ provider: () => new Map() }}>
          <MemoryRouter>
            <TeamPage team={initialTeam} />
          </MemoryRouter>
        </SWRConfig>
      );

      await screen.findByTestId('chat-view-lead-conv');
      expect(screen.queryByTestId('team-leader-auto-idle-reset-banner-lead-slot')).not.toBeInTheDocument();

      // Cross-team WS event for a DIFFERENT team must be completely ignored.
      await act(async () => {
        for (const handler of teamEventHandlers.agentGovernanceChanged ?? []) {
          handler({
            team_id: 'team-other',
            slot_id: 'lead-slot',
            awaiting_context_reset: false,
            completed_module_task_id: null,
            completed_module_subject: null,
            context_reset_epoch: 1,
            compaction_count: 0,
            context_warning: 'none',
            last_auto_idle_reset: {
              reset_at_ms: receiptAt,
              idle_hours: 12,
              reason: 'idle_timeout',
            },
          });
        }
      });
      expect(screen.queryByTestId('team-leader-auto-idle-reset-banner-lead-slot')).not.toBeInTheDocument();

      // WS event for THIS team displays banner and forwards updated epoch + reset timestamp to TeamChatView.
      await act(async () => {
        for (const handler of teamEventHandlers.agentGovernanceChanged ?? []) {
          handler({
            team_id: 'team-idle-banner',
            slot_id: 'lead-slot',
            awaiting_context_reset: false,
            completed_module_task_id: null,
            completed_module_subject: null,
            context_reset_epoch: 1,
            compaction_count: 0,
            context_warning: 'none',
            last_auto_idle_reset: {
              reset_at_ms: receiptAt,
              idle_hours: 12,
              reason: 'idle_timeout',
            },
          });
        }
      });

      const banner = await screen.findByTestId('team-leader-auto-idle-reset-banner-lead-slot');
      expect(banner).toHaveAttribute('data-reset-at-ms', String(receiptAt));
      expect(banner).toHaveAttribute('data-idle-hours', '12');
      expect(banner.textContent).toContain('team.contextGovernance.leaderAutoIdleResetBanner:');
      expect(banner.textContent).toContain(':12');
      expect(screen.getByTestId('chat-view-lead-conv')).toHaveAttribute('data-context-reset-epoch', '1');
      expect(screen.getByTestId('chat-view-lead-conv')).toHaveAttribute(
        'data-last-auto-idle-reset-at-ms',
        String(receiptAt)
      );

      // Reconnect triggers GET /api/teams/{id} returning authoritative receipt -> banner stays consistent.
      const serverTeamAfterAutoIdle = fromBackendTeam({
        id: 'team-idle-banner',
        user_id: 'user-1',
        name: 'AGY Team',
        workspace: 'C:/ExampleWorkspace/team-agy',
        workspace_mode: 'shared',
        leader_assistant_id: 'lead-slot',
        created_at: 1,
        updated_at: 2,
        assistants: [
          {
            slot_id: 'lead-slot',
            conversation_id: 'lead-conv',
            role: 'lead',
            assistant_backend: 'antigravity',
            assistant_name: 'AGY Leader',
            status: 'dormant',
            context_reset: { supported: false, availability: 'leader_not_targetable' },
            leader_context_reset: { supported: true, availability: 'dormant' },
            context_reset_epoch: 1,
            last_auto_idle_reset: {
              reset_at_ms: receiptAt,
              idle_hours: 12,
              reason: 'idle_timeout',
            },
          },
          {
            slot_id: 'worker-slot',
            conversation_id: 'worker-conv',
            role: 'teammate',
            assistant_backend: 'antigravity',
            assistant_name: 'AGY Worker',
            status: 'dormant',
            context_reset: { supported: true, availability: 'dormant' },
          },
        ],
      });
      teamGetMock.mockResolvedValueOnce(serverTeamAfterAutoIdle);
      await act(async () => {
        for (const handler of teamEventHandlers.reconnected ?? []) {
          handler({ timestamp: Date.now() });
        }
      });
      await waitFor(() => {
        expect(screen.getByTestId('team-leader-auto-idle-reset-banner-lead-slot')).toHaveAttribute(
          'data-reset-at-ms',
          String(receiptAt)
        );
      });

      // Start an in-flight GET (stale epoch 1 with receipt), then receive a newer manual-reset WS event (epoch 2 omitting receipt).
      teamGetMock.mockImplementationOnce(
        () =>
          new Promise<TTeam>((resolve) => {
            resolveStaleGet = resolve;
          })
      );
      await act(async () => {
        for (const handler of teamEventHandlers.reconnected ?? []) {
          handler({ timestamp: Date.now() });
        }
      });

      // Manual reset WS omits last_auto_idle_reset -> banner MUST clear immediately (no stale cache fallback!).
      await act(async () => {
        for (const handler of teamEventHandlers.agentGovernanceChanged ?? []) {
          handler({
            team_id: 'team-idle-banner',
            slot_id: 'lead-slot',
            awaiting_context_reset: false,
            completed_module_task_id: null,
            completed_module_subject: null,
            context_reset_epoch: 2,
            compaction_count: 0,
            context_warning: 'none',
          });
        }
      });
      expect(screen.queryByTestId('team-leader-auto-idle-reset-banner-lead-slot')).not.toBeInTheDocument();
      expect(screen.getByTestId('chat-view-lead-conv')).toHaveAttribute('data-context-reset-epoch', '2');
      expect(screen.getByTestId('chat-view-lead-conv')).toHaveAttribute('data-last-auto-idle-reset-at-ms', '');

      // Now the stale pre-manual-reset GET resolves with epoch 1 + old receipt -> MUST NOT resurrect the banner!
      await act(async () => {
        resolveStaleGet?.(serverTeamAfterAutoIdle);
      });
      expect(screen.queryByTestId('team-leader-auto-idle-reset-banner-lead-slot')).not.toBeInTheDocument();

      // Re-display banner on Team A via epoch 3, then switch to Team B -> Team B MUST NOT inherit Team A's banner.
      await act(async () => {
        for (const handler of teamEventHandlers.agentGovernanceChanged ?? []) {
          handler({
            team_id: 'team-idle-banner',
            slot_id: 'lead-slot',
            awaiting_context_reset: false,
            completed_module_task_id: null,
            completed_module_subject: null,
            context_reset_epoch: 3,
            compaction_count: 0,
            context_warning: 'none',
            last_auto_idle_reset: {
              reset_at_ms: receiptAt + 60_000,
              idle_hours: 24,
              reason: 'idle_timeout',
            },
          });
        }
      });
      expect(await screen.findByTestId('team-leader-auto-idle-reset-banner-lead-slot')).toBeInTheDocument();

      const teamB = makeAgyTeam({
        id: 'team-b-clean',
        assistants: [
          {
            slot_id: 'lead-slot',
            conversation_id: 'lead-b-conv',
            role: 'leader',
            assistant_backend: 'codex',
            assistant_name: 'Team B Leader',
            status: 'idle',
            context_reset: { supported: false, availability: 'leader_not_targetable' },
            leader_context_reset: { supported: true, availability: 'ready' },
            context_reset_epoch: 0,
            last_auto_idle_reset: null,
          },
        ],
      });
      teamGetMock.mockResolvedValue(teamB);

      rerender(
        <SWRConfig value={{ provider: () => new Map() }}>
          <MemoryRouter>
            <TeamPage team={teamB} />
          </MemoryRouter>
        </SWRConfig>
      );

      await screen.findByTestId('chat-view-lead-b-conv');
      expect(screen.queryByTestId('team-leader-auto-idle-reset-banner-lead-slot')).not.toBeInTheDocument();
    });

    it('advances teamSnapshotSeq on same-epoch reconnect GETs, skips superseded/failed GETs, works under a parent SWR subscriber, and resets across teams (028)', async () => {
      const teamA = makeAgyTeam({ id: 'team-snap-a' });
      teamA.assistants[0]!.context_reset_epoch = 0;

      // Simulate TeamIndex mounting useSWR(`team/${id}`, ...) BEFORE TeamPage so we
      // verify useTeamSession still executes its own sequenced GET and bumps teamSnapshotSeq.
      const ParentSWRHost: React.FC<{ team: TTeam }> = ({ team }) => {
        useSWR(`team/${team.id}`, () => teamGetMock({ id: team.id }));
        return <TeamPage team={team} />;
      };

      teamGetMock.mockResolvedValue(teamA);

      const { rerender } = render(
        <SWRConfig value={{ provider: () => new Map() }}>
          <MemoryRouter>
            <ParentSWRHost team={teamA} />
          </MemoryRouter>
        </SWRConfig>
      );

      const leadView = await screen.findByTestId('chat-view-lead-conv');
      const seqAfterMount = Number(leadView.getAttribute('data-team-snapshot-seq') ?? '0');

      // 1. Normal network blip: reconnect GET resolves with the EXACT same epoch=0 payload -> teamSnapshotSeq increments.
      teamGetMock.mockResolvedValueOnce(teamA);
      await act(async () => {
        for (const handler of teamEventHandlers.reconnected ?? []) {
          handler({ timestamp: Date.now() });
        }
      });
      await waitFor(() => {
        expect(Number(screen.getByTestId('chat-view-lead-conv').getAttribute('data-team-snapshot-seq'))).toBe(
          seqAfterMount + 1
        );
      });
      const seqAfterBlip = seqAfterMount + 1;

      // 2. Two consecutive reconnects while GET #1 is still in flight:
      //    resolving superseded GET #1 must NOT advance teamSnapshotSeq; only GET #2 (latest) advances it.
      let resolveFirstReconnectGet: ((team: TTeam) => void) | null = null;
      let resolveSecondReconnectGet: ((team: TTeam) => void) | null = null;
      teamGetMock
        .mockImplementationOnce(
          () =>
            new Promise<TTeam>((resolve) => {
              resolveFirstReconnectGet = resolve;
            })
        )
        .mockImplementationOnce(
          () =>
            new Promise<TTeam>((resolve) => {
              resolveSecondReconnectGet = resolve;
            })
        );

      await act(async () => {
        for (const handler of teamEventHandlers.reconnected ?? []) {
          handler({ timestamp: Date.now() + 1 });
        }
      });
      await waitFor(() => expect(resolveFirstReconnectGet).toBeTypeOf('function'));

      await act(async () => {
        for (const handler of teamEventHandlers.reconnected ?? []) {
          handler({ timestamp: Date.now() + 2 });
        }
      });
      await waitFor(() => expect(resolveSecondReconnectGet).toBeTypeOf('function'));

      // Superseded GET #1 returns stale epoch=0 BEFORE GET #2 settles -> seq MUST NOT advance yet.
      await act(async () => {
        resolveFirstReconnectGet?.(teamA);
      });
      expect(Number(screen.getByTestId('chat-view-lead-conv').getAttribute('data-team-snapshot-seq'))).toBe(
        seqAfterBlip
      );
      expect(screen.getByTestId('chat-view-lead-conv')).toHaveAttribute('data-context-reset-epoch', '0');

      // Latest GET #2 returns updated epoch=1 -> both epoch and teamSnapshotSeq advance together.
      const teamAEpoch1: TTeam = {
        ...teamA,
        assistants: [
          {
            ...teamA.assistants[0]!,
            context_reset_epoch: 1,
            last_auto_idle_reset: {
              reset_at_ms: 1_760_000_100_000,
              idle_hours: 12,
              reason: 'idle_timeout',
            },
          },
          ...teamA.assistants.slice(1),
        ],
      };
      await act(async () => {
        resolveSecondReconnectGet?.(teamAEpoch1);
      });
      await waitFor(() => {
        expect(Number(screen.getByTestId('chat-view-lead-conv').getAttribute('data-team-snapshot-seq'))).toBe(
          seqAfterBlip + 1
        );
      });
      expect(screen.getByTestId('chat-view-lead-conv')).toHaveAttribute('data-context-reset-epoch', '1');
      const seqAfterReset = seqAfterBlip + 1;

      // 3. Failed reconnect GET must NOT advance teamSnapshotSeq.
      teamGetMock.mockRejectedValueOnce(new Error('temporary network outage'));
      await act(async () => {
        for (const handler of teamEventHandlers.reconnected ?? []) {
          handler({ timestamp: Date.now() + 3 });
        }
      });
      expect(Number(screen.getByTestId('chat-view-lead-conv').getAttribute('data-team-snapshot-seq'))).toBe(
        seqAfterReset
      );

      // 4. Switching to Team B must isolate teamSnapshotSeq from Team A.
      const teamB = makeAgyTeam({
        id: 'team-snap-b',
        assistants: [
          {
            slot_id: 'lead-slot',
            conversation_id: 'lead-snap-b-conv',
            role: 'leader',
            assistant_backend: 'antigravity',
            assistant_name: 'Team B Leader',
            status: 'idle',
            context_reset: { supported: false, availability: 'leader_not_targetable' },
            leader_context_reset: { supported: true, availability: 'ready' },
            context_reset_epoch: 0,
            last_auto_idle_reset: null,
          },
        ],
      });
      teamGetMock.mockResolvedValue(teamB);

      rerender(
        <SWRConfig value={{ provider: () => new Map() }}>
          <MemoryRouter>
            <ParentSWRHost team={teamB} />
          </MemoryRouter>
        </SWRConfig>
      );

      const leadBView = await screen.findByTestId('chat-view-lead-snap-b-conv');
      expect(Number(leadBView.getAttribute('data-team-snapshot-seq'))).toBeLessThan(seqAfterReset);
    });
  });

  describe('paused+queued deadlock release, reset_deferred hint, and tab activity dots (046)', () => {
    it('allows manual context reset on a paused slot with retained queued work while keeping stopping slots busy', () => {
      expect(
        resolveSlotContextResetAvailability({
          capability: { supported: true, availability: 'ready' },
          warmupStatus: 'ready',
          warmupDisabled: false,
          sessionStopped: false,
          slotWork: {
            slot_id: 'worker-slot',
            role: 'teammate',
            state: 'paused',
            queued_foreground_count: 1,
            queued_background_count: 2,
            active_turn_id: null,
            active_turn_started_at_ms: null,
            active_turn_elapsed_ms: null,
            active_turn_slow: null,
            active_turn_slow_threshold_ms: null,
            blocked_reason: null,
            team_run_id: null,
          },
        })
      ).toBe('ready');

      expect(
        resolveSlotContextResetAvailability({
          capability: { supported: true, availability: 'ready' },
          warmupStatus: 'ready',
          warmupDisabled: false,
          sessionStopped: false,
          slotWork: {
            slot_id: 'worker-slot',
            role: 'teammate',
            state: 'running',
            queued_foreground_count: 0,
            queued_background_count: 0,
            active_turn_id: 'turn-1',
            active_turn_started_at_ms: 1_000,
            active_turn_elapsed_ms: null,
            active_turn_slow: null,
            active_turn_slow_threshold_ms: null,
            blocked_reason: null,
            team_run_id: 'run-1',
            active_turn_activity: { phase: 'stopping', tool_count: 0, since_ms: 2_000 },
          },
        })
      ).toBe('busy');
    });

    it('surfaces quiet tab indicator, shows reset_deferred note, and keeps awaiting-reset button clickable when paused+queued', async () => {
      const team = makeAgyTeam();
      team.assistants[1]!.awaiting_context_reset = true;
      team.assistants[1]!.completed_module_subject = 'Module 046';
      team.assistants[1]!.context_reset = { supported: true, availability: 'ready' };

      getRunStateMock.mockResolvedValue({
        session_generation: 'gen-046',
        active_run: null,
        slot_work: [
          {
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
            team_run_id: null,
            active_turn_activity: {
              phase: 'quiet',
              tool_count: 0,
              since_ms: 1_000,
              auto_stop_at_ms: 900_000,
            },
          },
          {
            slot_id: 'worker-slot',
            role: 'teammate',
            state: 'paused',
            queued_foreground_count: 0,
            queued_background_count: 2,
            active_turn_id: null,
            active_turn_started_at_ms: null,
            active_turn_elapsed_ms: null,
            active_turn_slow: null,
            active_turn_slow_threshold_ms: null,
            blocked_reason: null,
            team_run_id: null,
            last_turn_end: {
              turn_id: 'turn-prev',
              cause: 'turn_stalled',
              at_ms: 5_000,
              reset_deferred: 'queued',
            },
          },
        ],
      });

      render(
        <MemoryRouter>
          <TeamPage team={team} />
        </MemoryRouter>
      );

      await screen.findByTestId('chat-view-worker-conv');
      expect(await screen.findByTestId('team-tab-activity-quiet-lead-slot')).toBeInTheDocument();
      expect(screen.getByTestId('team-awaiting-reset-deferred-worker-slot')).toHaveTextContent(
        'team.contextGovernance.autoResetDeferredQueued'
      );
      expect(screen.getByTestId('team-awaiting-reset-btn-worker-slot')).toBeEnabled();
    });
  });
});
