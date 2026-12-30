import React from 'react';
import '@arco-design/web-react/es/_util/react-19-adapter';
import '@arco-design/web-react/lib/_util/react-19-adapter';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ConfigProvider, Modal } from '@arco-design/web-react';
import { MemoryRouter } from 'react-router-dom';
import { SWRConfig } from 'swr';
import type { Assistant } from '@/common/types/agent/assistantTypes';
import type { TChatConversation } from '@/common/config/storage';
import type { TTeam } from '@/common/types/team/teamTypes';
import { BackendHttpError } from '@/common/adapter/httpBridge';

const {
  createTeamMock,
  teamGetMock,
  getDriverOptionsMock,
  switchAgentDriverMock,
  getAssistantRulesStatusMock,
  applyAgentAssistantRulesMock,
  applyTeamAssistantRulesMock,
  getRunStateMock,
  ensureSessionMock,
  getManagedAgentsMock,
  listProvidersMock,
  getConversationOrNullMock,
  revalidateAcpConfigOptionsMock,
  addAssistantMock,
  switchTabMock,
  makeTeamEventChannel,
} = vi.hoisted(() => {
  const makeChannel = () => ({
    on: vi.fn(() => vi.fn()),
  });
  return {
    createTeamMock: vi.fn(),
    teamGetMock: vi.fn(),
    getDriverOptionsMock: vi.fn(),
    switchAgentDriverMock: vi.fn(),
    getAssistantRulesStatusMock: vi.fn(),
    applyAgentAssistantRulesMock: vi.fn(),
    applyTeamAssistantRulesMock: vi.fn(),
    getRunStateMock: vi.fn(async () => ({ session_generation: null, active_run: null, slot_work: [] })),
    ensureSessionMock: vi.fn(async () => undefined),
    getManagedAgentsMock: vi.fn(),
    listProvidersMock: vi.fn(),
    getConversationOrNullMock: vi.fn(),
    revalidateAcpConfigOptionsMock: vi.fn(async () => undefined),
    addAssistantMock: vi.fn(),
    switchTabMock: vi.fn(),
    makeTeamEventChannel: makeChannel,
  };
});

Object.defineProperty(window, 'matchMedia', {
  writable: true,
  value: vi.fn().mockImplementation(() => ({
    matches: false,
    media: '',
    onchange: null,
    addListener: vi.fn(),
    removeListener: vi.fn(),
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    dispatchEvent: vi.fn(),
  })),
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

vi.mock('@renderer/hooks/context/AuthContext', () => ({
  useAuth: () => ({ user: { id: 'user-1' } }),
}));

vi.mock('@/renderer/hooks/context/AuthContext', () => ({
  useAuth: () => ({ user: { id: 'user-1' } }),
}));

vi.mock('@/renderer/hooks/context/LayoutContext', () => ({
  useLayoutContext: () => ({ isMobile: false }),
}));

vi.mock('@renderer/pages/conversation/hooks/useConversationAssistants', () => ({
  useConversationAssistants: () => ({
    presetAssistants: [
      {
        id: 'exec-master',
        source: 'user',
        name: '示例执行助手',
        name_i18n: {},
        description_i18n: {},
        enabled: true,
        sort_order: 1,
        agent_id: 'agent-agy',
        agent: { type: 'antigravity', source: 'builtin' },
        enabled_skills: [],
        custom_skill_names: [],
        disabled_builtin_skills: [],
        context_i18n: {},
        prompts: [],
        prompts_i18n: {},
        models: [],
        agent_status: 'online',
        team_selectable: true,
        deletable: true,
      } satisfies Assistant,
      {
        id: 'qwen-coder',
        source: 'user',
        name: 'Qwen 编程助手',
        name_i18n: {},
        description_i18n: {},
        enabled: true,
        sort_order: 2,
        agent_id: 'agent-qwen',
        agent: { type: 'acp', source: 'builtin', acp_backend: 'qwen' },
        enabled_skills: [],
        custom_skill_names: [],
        disabled_builtin_skills: [],
        context_i18n: {},
        prompts: [],
        prompts_i18n: {},
        models: [],
        agent_status: 'online',
        team_selectable: true,
        deletable: true,
      } satisfies Assistant,
    ],
  }),
}));

vi.mock('@renderer/components/workspace', () => ({
  WorkspaceFolderSelect: () => <div data-testid='workspace-folder-select' />,
}));

vi.mock('@renderer/components/base/AionModal', () => ({
  default: ({
    visible,
    header,
    footer,
    children,
  }: {
    visible: boolean;
    header?: { title?: React.ReactNode };
    footer?: { render?: () => React.ReactNode };
    children: React.ReactNode;
  }) =>
    visible ? (
      <div data-testid='team-create-modal'>
        <h3>{header?.title}</h3>
        <div>{children}</div>
        <div>{footer?.render?.()}</div>
      </div>
    ) : null,
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    team: {
      create: { invoke: (...args: unknown[]) => createTeamMock(...args) },
      get: { invoke: (...args: unknown[]) => teamGetMock(...args) },
      renameTeam: { invoke: vi.fn() },
      addAgent: { invoke: vi.fn() },
      removeAgent: { invoke: vi.fn() },
      attachAgent: { invoke: vi.fn(async () => undefined) },
      resetAgentContext: { invoke: vi.fn() },
      selfResetAgentContext: { invoke: vi.fn() },
      retryAgentContextHandoff: { invoke: vi.fn() },
      skipAgentContextHandoff: { invoke: vi.fn() },
      pauseSlotWork: { invoke: vi.fn() },
      getRunState: { invoke: (...args: unknown[]) => getRunStateMock(...args) },
      activeLease: { invoke: vi.fn(async () => ({ renewed_count: 1 })) },
      ensureSession: { invoke: (...args: unknown[]) => ensureSessionMock(...args) },
      getDriverOptions: { invoke: (...args: unknown[]) => getDriverOptionsMock(...args) },
      switchAgentDriver: { invoke: (...args: unknown[]) => switchAgentDriverMock(...args) },
      getAssistantRulesStatus: { invoke: (...args: unknown[]) => getAssistantRulesStatusMock(...args) },
      applyAgentAssistantRules: { invoke: (...args: unknown[]) => applyAgentAssistantRulesMock(...args) },
      applyTeamAssistantRules: { invoke: (...args: unknown[]) => applyTeamAssistantRulesMock(...args) },
      agentStatusChanged: makeTeamEventChannel(),
      agentSpawned: makeTeamEventChannel(),
      agentRemoved: makeTeamEventChannel(),
      agentRenamed: makeTeamEventChannel(),
      agentRuntimeStatusChanged: makeTeamEventChannel(),
      agentGovernanceChanged: makeTeamEventChannel(),
      sessionStatusChanged: makeTeamEventChannel(),
      taskChanged: makeTeamEventChannel(),
      sessionChanged: makeTeamEventChannel(),
      runAccepted: makeTeamEventChannel(),
      runStarted: makeTeamEventChannel(),
      runUpdated: makeTeamEventChannel(),
      runCompleted: makeTeamEventChannel(),
      runCancelled: makeTeamEventChannel(),
      runFailed: makeTeamEventChannel(),
      childTurnStarted: makeTeamEventChannel(),
      childTurnCompleted: makeTeamEventChannel(),
      childTurnCancelled: makeTeamEventChannel(),
      slotWorkChanged: makeTeamEventChannel(),
      listChanged: makeTeamEventChannel(),
    },
    assistants: {
      get: { invoke: vi.fn(async () => null) },
    },
    acpConversation: {
      getManagedAgents: { invoke: (...args: unknown[]) => getManagedAgentsMock(...args) },
      responseStream: makeTeamEventChannel(),
      getConfigOptions: { invoke: vi.fn(async () => ({ config_options: [] })) },
      setConfigOption: { invoke: vi.fn(async () => ({ config_options: [] })) },
    },
    mode: {
      listProviders: { invoke: (...args: unknown[]) => listProvidersMock(...args) },
    },
    cron: { removeJob: { invoke: vi.fn() } },
    conversation: {
      update: { invoke: vi.fn(async () => undefined) },
      listChanged: makeTeamEventChannel(),
      confirmation: {
        list: { invoke: vi.fn(async () => []) },
        add: makeTeamEventChannel(),
        remove: makeTeamEventChannel(),
      },
    },
    realtime: { reconnected: makeTeamEventChannel() },
  },
}));

vi.mock('@/renderer/pages/conversation/utils/conversationCache', () => ({
  getConversationOrNull: (...args: unknown[]) => getConversationOrNullMock(...args),
}));

vi.mock('@/renderer/pages/conversation/components/ChatLayout', () => ({
  __esModule: true,
  default: ({
    children,
    tabsSlot,
    headerExtra,
  }: {
    children: React.ReactNode;
    tabsSlot?: React.ReactNode;
    headerExtra?: React.ReactNode;
  }) => (
    <div>
      <div data-testid='team-header-extra'>{headerExtra}</div>
      <div data-testid='team-tabs-slot'>{tabsSlot}</div>
      <div data-testid='team-chat-layout'>{children}</div>
    </div>
  ),
}));

vi.mock('@/renderer/components/agent/AcpModelSelector', () => ({
  __esModule: true,
  default: ({
    conversation_id,
    backend,
    initialModelId,
  }: {
    conversation_id: string;
    backend: string;
    initialModelId?: string;
  }) => (
    <div
      data-testid={`model-selector-${conversation_id}`}
      data-backend={backend}
      data-initial-model={initialModelId ?? ''}
    />
  ),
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
  return { ...actual, revalidateAcpConfigOptions: (...args: unknown[]) => revalidateAcpConfigOptionsMock(...args) };
});

vi.mock('@/renderer/pages/team/components/TeamChatView', () => ({
  __esModule: true,
  default: ({ conversation: c, assistant_backend }: { conversation: TChatConversation; assistant_backend: string }) => (
    <div data-testid={`chat-view-${c.id}`} data-backend={assistant_backend}>
      preserved-history-{c.id}
    </div>
  ),
}));

vi.mock('@/renderer/pages/conversation/components/ChatSlider.tsx', () => ({
  __esModule: true,
  default: () => <div data-testid='chat-slider' />,
}));

vi.mock('@/renderer/pages/cron', () => ({
  CronJobManager: () => <div data-testid='cron-manager' />,
}));

vi.mock('@/renderer/pages/conversation/Preview/context/PreviewContext', () => ({
  usePreviewContext: () => ({ closePreview: () => {}, closePreviewIfScopeChanged: () => {} }),
}));

import TeamCreateModal from '@/renderer/pages/team/components/TeamCreateModal';
import TeamAddMemberPopover from '@/renderer/pages/team/components/memberPicker/TeamAddMemberPopover';
import { TeamTabsProvider } from '@/renderer/pages/team/hooks/TeamTabsContext';
import TeamPage from '@/renderer/pages/team/TeamPage';

const standardDriverOptions = {
  drivers: [
    {
      driverId: 'antigravity',
      backend: 'antigravity',
      label: 'Antigravity',
      teamSupported: true,
      inPlaceSwitchSupported: true,
      isAssistantDefault: true,
      hasCustomRule: false,
      defaultModelMode: 'fixed' as const,
      defaultModelValue: 'gemini-4-neon',
    },
    {
      driverId: 'codex',
      backend: 'codex',
      label: 'Codex',
      teamSupported: true,
      inPlaceSwitchSupported: true,
      isAssistantDefault: false,
      hasCustomRule: true,
      defaultModelMode: 'fixed' as const,
      defaultModelValue: 'gpt-6.2-astra',
    },
    {
      driverId: 'claude',
      backend: 'claude',
      label: 'Claude',
      teamSupported: true,
      inPlaceSwitchSupported: true,
      isAssistantDefault: false,
      hasCustomRule: false,
      defaultModelMode: 'auto' as const,
      defaultModelValue: null,
    },
    {
      driverId: 'aionrs',
      backend: 'aionrs',
      label: 'AionRS',
      teamSupported: true,
      inPlaceSwitchSupported: false,
      isAssistantDefault: false,
      hasCustomRule: false,
      defaultModelMode: 'auto' as const,
      defaultModelValue: null,
    },
  ],
};

function makeTeam(workerBackend = 'antigravity', workerEpoch = 1): TTeam {
  return {
    id: 'team-009-014',
    user_id: 'user-1',
    name: 'Batch B Team',
    workspace: 'L:/workspace/team',
    workspace_mode: 'shared',
    leader_assistant_id: 'lead-slot',
    created_at: 1,
    updated_at: 1,
    assistants: [
      {
        slot_id: 'lead-slot',
        conversation_id: 'lead-conv',
        role: 'leader',
        assistant_id: 'exec-master',
        assistant_backend: 'codex',
        assistant_name: '规划队长',
        status: 'idle',
        context_reset: { supported: false, availability: 'leader_not_targetable' },
        leader_context_reset: { supported: true, availability: 'ready' },
      },
      {
        slot_id: 'worker-slot',
        conversation_id: 'worker-conv',
        role: 'teammate',
        assistant_id: 'exec-master',
        assistant_backend: workerBackend,
        assistant_name: '示例执行助手',
        status: 'idle',
        context_reset_epoch: workerEpoch,
        context_reset: { supported: true, availability: 'ready' },
      },
    ],
  };
}

const renderWithSWR = (ui: React.ReactElement) =>
  render(
    <SWRConfig value={{ provider: () => new Map(), dedupingInterval: 0 }}>
      <MemoryRouter>
        <ConfigProvider>{ui}</ConfigProvider>
      </MemoryRouter>
    </SWRConfig>
  );

vi.setConfig({ testTimeout: 30_000 });

describe('Team driver selection, in-place switch, and assistant rules sync (009 + 014)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    createTeamMock.mockResolvedValue({ id: 'team-created', assistants: [] });
    getDriverOptionsMock.mockResolvedValue(standardDriverOptions);
    getManagedAgentsMock.mockResolvedValue([
      {
        id: 'agent-codex',
        backend: 'codex',
        agent_type: 'acp',
        name: 'Codex',
        enabled: true,
        status: 'online',
        available_models: {
          current_model_id: 'gpt-6.2-astra',
          available_models: [
            { id: 'gpt-6.2-astra', label: 'GPT-6.2 Astra' },
            { id: 'gpt-5.4-codex', label: 'GPT-5.4 Codex' },
          ],
        },
      },
      {
        id: 'agent-claude',
        backend: 'claude',
        agent_type: 'acp',
        name: 'Claude',
        enabled: true,
        status: 'online',
        available_models: {
          current_model_id: 'claude-sonnet-4',
          available_models: [{ id: 'claude-sonnet-4', label: 'Claude Sonnet 4' }],
        },
      },
      {
        id: 'agent-agy',
        backend: 'antigravity',
        agent_type: 'antigravity',
        name: 'Antigravity',
        enabled: true,
        status: 'online',
        available_models: {
          current_model_id: 'gemini-4-neon',
          available_models: [{ id: 'gemini-4-neon', label: 'Gemini 4 Neon' }],
        },
      },
    ]);
    listProvidersMock.mockResolvedValue([{ id: 'p1', name: 'OpenAI', models: ['o4-mini'], enabled: true }]);
    getConversationOrNullMock.mockImplementation(async (id: string) => ({
      id,
      type: id === 'worker-conv' ? 'antigravity' : 'acp',
      name: id,
      created_at: 1,
      modified_at: 1,
      extra: {
        backend: id === 'worker-conv' ? 'antigravity' : 'codex',
        current_model_id: id === 'worker-conv' ? 'gemini-4-neon' : 'gpt-6.2-astra',
      },
    }));
    getAssistantRulesStatusMock.mockResolvedValue({
      slots: [
        {
          slotId: 'lead-slot',
          assistantId: 'exec-master',
          effectiveDriver: 'codex',
          appliedSha256: 'aaa',
          liveSha256: 'bbb',
          stale: true,
          pendingDelivery: false,
          source: 'driver_specific',
        },
        {
          slotId: 'worker-slot',
          assistantId: 'exec-master',
          effectiveDriver: 'antigravity',
          appliedSha256: 'ccc',
          liveSha256: 'ddd',
          stale: true,
          pendingDelivery: false,
          source: 'default',
        },
      ],
    });
    applyAgentAssistantRulesMock.mockResolvedValue({
      slotId: 'worker-slot',
      outcome: 'applied',
      rulesSha256: 'ddd',
      previousSha256: 'ccc',
      source: 'default',
      delivery: 'next_turn',
    });
    applyTeamAssistantRulesMock.mockResolvedValue({
      results: [],
      summary: { applied: 2, unchanged: 0, skipped: 0 },
    });
    addAssistantMock.mockResolvedValue({ slot_id: 'slot-added' });
    teamGetMock.mockResolvedValue(makeTeam());
  });

  afterEach(() => {
    Modal.destroyAll();
  });

  it('TeamCreateModal lets leader/members pick a different driver, refreshes models, and submits backend + model', async () => {
    renderWithSWR(<TeamCreateModal visible onClose={vi.fn()} onCreated={vi.fn()} />);

    fireEvent.change(screen.getByPlaceholderText('Team name'), { target: { value: 'Cross-Driver Team' } });
    fireEvent.click(screen.getByTestId('team-create-agent-option-exec-master'));

    await waitFor(() => expect(getDriverOptionsMock).toHaveBeenCalledWith({ assistant_id: 'exec-master' }));

    const driverSelect = await screen.findByTestId(/team-create-member-driver-/);
    const modelSelect = await screen.findByTestId(/team-create-member-model-/);
    // Default driver is Antigravity with fixed model gemini-4-neon
    expect(driverSelect).toHaveTextContent('Antigravity');
    expect(modelSelect).toHaveTextContent('Gemini 4 Neon');

    // Switch driver to Codex -> model dropdown refreshes and auto-selects Codex fixed model gpt-6.2-astra
    fireEvent.click(driverSelect);
    const codexOption = await screen.findByRole('option', { name: /Codex/ });
    fireEvent.click(codexOption);

    await waitFor(() => expect(modelSelect).toHaveTextContent('GPT-6.2 Astra'));

    // Pick another Codex model from refreshed options
    fireEvent.click(modelSelect);
    const codexAltOption = await screen.findByRole('option', { name: 'GPT-5.4 Codex' });
    fireEvent.click(codexAltOption);

    fireEvent.click(screen.getByRole('button', { name: 'Confirm Create' }));

    await waitFor(() => expect(createTeamMock).toHaveBeenCalledTimes(1));
    expect(createTeamMock).toHaveBeenCalledWith(
      expect.objectContaining({
        name: 'Cross-Driver Team',
        agents: [
          expect.objectContaining({
            role: 'leader',
            assistant_id: 'exec-master',
            backend: 'codex',
            model: 'gpt-5.4-codex',
          }),
        ],
      })
    );
  });

  it('TeamAddMemberPopover loads driver options after picking assistant, refreshes models on driver switch, and submits backend', async () => {
    const team = makeTeam();
    renderWithSWR(
      <TeamTabsProvider
        assistants={team.assistants}
        statusMap={new Map()}
        defaultActiveSlotId='lead-slot'
        team_id={team.id}
        addAssistant={addAssistantMock}
      >
        <TeamAddMemberPopover>
          <button type='button' data-testid='open-add-popover'>
            Add
          </button>
        </TeamAddMemberPopover>
      </TeamTabsProvider>
    );

    fireEvent.click(screen.getByTestId('open-add-popover'));
    const assistantRow = await screen.findByTestId('team-add-member-option-exec-master');
    fireEvent.click(assistantRow);

    await waitFor(() => expect(getDriverOptionsMock).toHaveBeenCalledWith({ assistant_id: 'exec-master' }));
    const configPanel = await screen.findByTestId('team-add-member-driver-config');
    const driverSelect = within(configPanel).getByTestId('team-add-member-driver-select');
    const modelSelect = within(configPanel).getByTestId('team-add-member-model-select');

    // Switch driver to Codex -> selects Codex fixed default model
    fireEvent.click(driverSelect);
    fireEvent.click(await screen.findByRole('option', { name: /Codex/ }));
    await waitFor(() => expect(modelSelect).toHaveTextContent('GPT-6.2 Astra'));

    fireEvent.click(within(configPanel).getByTestId('team-add-member-confirm-btn'));

    await waitFor(() => expect(addAssistantMock).toHaveBeenCalledTimes(1));
    expect(addAssistantMock).toHaveBeenCalledWith({
      role: 'teammate',
      assistant_name: '示例执行助手',
      assistant_id: 'exec-master',
      backend: 'codex',
      model: 'gpt-6.2-astra',
    });
    expect(switchTabMock).not.toHaveBeenCalled();
  });

  it('switches an idle teammate driver in place, excludes aionrs target, preserves chat history, and refreshes header model state', async () => {
    const user = userEvent.setup();
    switchAgentDriverMock.mockResolvedValueOnce({
      slotId: 'worker-slot',
      outcome: 'switched',
      from: { backend: 'antigravity', model: 'gemini-4-neon' },
      to: { backend: 'codex', model: 'gpt-6.2-astra' },
      handoffState: 'dispatched',
      contextResetEpoch: 2,
      reviewConflicts: [],
    });

    const initialTeam = makeTeam('antigravity', 1);
    const updatedTeam = makeTeam('codex', 2);
    teamGetMock.mockResolvedValueOnce(initialTeam).mockResolvedValue(updatedTeam);
    getConversationOrNullMock.mockImplementation(async (id: string) => ({
      id,
      type: 'acp',
      name: id,
      created_at: 1,
      modified_at: 1,
      extra: {
        backend: switchAgentDriverMock.mock.calls.length > 0 && id === 'worker-conv' ? 'codex' : 'antigravity',
        current_model_id:
          switchAgentDriverMock.mock.calls.length > 0 && id === 'worker-conv' ? 'gpt-6.2-astra' : 'gemini-4-neon',
      },
    }));

    renderWithSWR(<TeamPage team={initialTeam} />);
    await screen.findByTestId('chat-view-worker-conv');

    // Open teammate actions menu and launch Switch driver modal
    await user.click(
      within(screen.getByTestId('team-slot-header-worker-slot')).getByRole('button', {
        name: 'team.agentActions.label',
      })
    );
    const switchMenuItem = await screen.findByTestId('team-agent-action-switch-driver-worker-slot');
    await waitFor(() => expect(getComputedStyle(switchMenuItem).pointerEvents).not.toBe('none'));
    await user.click(switchMenuItem);

    const modal = await screen.findByTestId('team-switch-driver-modal');
    expect(within(modal).getByTestId('switch-driver-explanation')).toHaveTextContent(
      /Preserved: slot identity, task board ownership, and all visible chat history/
    );
    await waitFor(() => expect(screen.getByTestId('switch-driver-submit-btn')).toBeEnabled());

    // Open target driver dropdown -> only inPlaceSwitchSupported=true drivers listed (no AionRS!)
    fireEvent.click(within(modal).getByTestId('switch-driver-select'));
    expect(await screen.findByRole('option', { name: /Codex/ })).toBeInTheDocument();
    expect(screen.getByRole('option', { name: /Claude/ })).toBeInTheDocument();
    expect(screen.queryByRole('option', { name: /AionRS/ })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('option', { name: /Codex/ }));

    // Fill optional handoff path and submit
    fireEvent.change(within(modal).getByTestId('switch-driver-handoff-input'), {
      target: { value: '  .scratch/handoff-driver.md  ' },
    });
    fireEvent.click(screen.getByTestId('switch-driver-submit-btn'));

    await waitFor(() =>
      expect(switchAgentDriverMock).toHaveBeenCalledWith({
        team_id: 'team-009-014',
        slot_id: 'worker-slot',
        backend: 'codex',
        model: 'gpt-6.2-astra',
        handoffPath: '.scratch/handoff-driver.md',
      })
    );

    // Refreshes conversation, ACP config options, team roster, and keeps chat history intact
    await waitFor(() => expect(revalidateAcpConfigOptionsMock).toHaveBeenCalledWith('worker-conv'));
    expect(screen.getByTestId('chat-view-worker-conv')).toHaveTextContent('preserved-history-worker-conv');
    await waitFor(() =>
      expect(screen.getByTestId('model-selector-worker-conv')).toHaveAttribute('data-backend', 'codex')
    );
    expect(screen.getByTestId('team-driver-switch-feedback')).toHaveTextContent(
      'Switched 示例执行助手 from Antigravity to Codex in place.'
    );
  });

  it('handles 409 TEAM_DRIVER_SWITCH_SLOT_BUSY with interrupt confirmation and surfaces rollback alerts cleanly', async () => {
    const user = userEvent.setup();
    switchAgentDriverMock
      .mockRejectedValueOnce(
        new BackendHttpError({
          method: 'POST',
          path: '/api/teams/team-009-014/agents/lead-slot/driver',
          status: 409,
          body: {
            code: 'TEAM_DRIVER_SWITCH_SLOT_BUSY',
            error: 'Slot is executing a turn',
            details: { requiresInterrupt: true },
          },
        })
      )
      .mockRejectedValueOnce(
        new BackendHttpError({
          method: 'POST',
          path: '/api/teams/team-009-014/agents/lead-slot/driver',
          status: 409,
          body: {
            code: 'TEAM_DRIVER_SWITCH_FAILED_ROLLED_BACK',
            error: 'Target CLI failed warmup',
          },
        })
      )
      .mockResolvedValueOnce({
        slotId: 'lead-slot',
        outcome: 'switched',
        from: { backend: 'codex', model: 'gpt-6.2-astra' },
        to: { backend: 'antigravity', model: 'gemini-4-neon' },
        handoffState: null,
        contextResetEpoch: 2,
        reviewConflicts: ['task-1'],
      });

    renderWithSWR(<TeamPage team={makeTeam()} />);
    await screen.findByTestId('chat-view-lead-conv');

    // Open Switch driver from Leader's folded MoreOne menu
    expect(screen.queryByTestId('leader-switch-driver-lead-slot')).not.toBeInTheDocument();
    await user.click(screen.getByTestId('team-agent-actions-trigger-lead-slot'));
    const leaderSwitchItem = await screen.findByTestId('team-agent-action-switch-driver-lead-slot');
    await waitFor(() => expect(getComputedStyle(leaderSwitchItem).pointerEvents).not.toBe('none'));
    await user.click(leaderSwitchItem);
    await screen.findByTestId('team-switch-driver-modal');
    await waitFor(() => expect(screen.getByTestId('switch-driver-submit-btn')).toBeEnabled());

    // First attempt -> 409 SLOT_BUSY -> shows busy confirmation alert + Interrupt & switch button
    fireEvent.click(screen.getByTestId('switch-driver-submit-btn'));
    expect(await screen.findByTestId('switch-driver-busy-alert')).toHaveTextContent(
      'This slot is currently executing a turn. Interrupt the active turn and switch drivers now?'
    );

    // Confirm interrupt -> sends interruptRunning: true; simulate rollback error first
    fireEvent.click(screen.getByTestId('switch-driver-confirm-interrupt-btn'));
    await waitFor(() =>
      expect(switchAgentDriverMock).toHaveBeenNthCalledWith(
        2,
        expect.objectContaining({
          slot_id: 'lead-slot',
          interruptRunning: true,
        })
      )
    );
    expect(await screen.findByTestId('switch-driver-rollback-alert')).toHaveTextContent(
      /automatically rolled back to Codex/
    );

    // Retry submit -> succeeds and surfaces reviewConflicts warning
    fireEvent.click(screen.getByTestId('switch-driver-submit-btn'));
    expect(await screen.findByTestId('team-driver-switch-feedback')).toHaveTextContent(/task-1/);
  });

  it('shows stale dots and supports single-slot, leader, and whole-team assistant rules sync', async () => {
    const user = userEvent.setup();
    renderWithSWR(<TeamPage team={makeTeam()} />);
    await screen.findByTestId('chat-view-worker-conv');

    // Stale indicators show on leader, teammate, and team header sync button
    expect(await screen.findByTestId('slot-rules-stale-dot-lead-slot')).toBeInTheDocument();
    expect(screen.getByTestId('slot-rules-stale-dot-worker-slot')).toBeInTheDocument();
    expect(screen.getByTestId('team-sync-all-rules-stale-badge')).toHaveTextContent('2');

    // 1. Single teammate apply via actions menu
    await user.click(screen.getByTestId('team-agent-actions-trigger-worker-slot'));
    expect(await screen.findByTestId('menu-rules-stale-dot-worker-slot')).toBeInTheDocument();
    const applyMenuItem = screen.getByTestId('team-agent-action-apply-rules-worker-slot');
    await waitFor(() => expect(getComputedStyle(applyMenuItem).pointerEvents).not.toBe('none'));
    await user.click(applyMenuItem);

    await waitFor(() =>
      expect(applyAgentAssistantRulesMock).toHaveBeenCalledWith({
        team_id: 'team-009-014',
        slot_id: 'worker-slot',
      })
    );
    expect(await screen.findByTestId('team-rules-sync-feedback')).toHaveTextContent(
      'Applied latest assistant rules to 示例执行助手 (takes effect on the next turn).'
    );

    // 2. Leader apply via leader's folded MoreOne menu (with stale dot on both trigger and menu item)
    expect(screen.queryByTestId('leader-apply-rules-lead-slot')).not.toBeInTheDocument();
    applyAgentAssistantRulesMock.mockResolvedValueOnce({
      slotId: 'lead-slot',
      outcome: 'unchanged',
      rulesSha256: 'bbb',
      previousSha256: 'bbb',
      source: 'driver_specific',
      delivery: 'none',
    });
    await user.click(screen.getByTestId('team-agent-actions-trigger-lead-slot'));
    expect(await screen.findByTestId('menu-rules-stale-dot-lead-slot')).toBeInTheDocument();
    const leaderApplyItem = screen.getByTestId('team-agent-action-apply-rules-lead-slot');
    await waitFor(() => expect(getComputedStyle(leaderApplyItem).pointerEvents).not.toBe('none'));
    await user.click(leaderApplyItem);
    await waitFor(() =>
      expect(applyAgentAssistantRulesMock).toHaveBeenCalledWith({
        team_id: 'team-009-014',
        slot_id: 'lead-slot',
      })
    );
    expect(await screen.findByTestId('team-rules-sync-feedback')).toHaveTextContent(
      '规划队长 is already using the latest assistant rules.'
    );

    // 3. Whole-team sync via team header button
    await user.click(screen.getByTestId('team-sync-all-rules-btn'));
    await waitFor(() =>
      expect(applyTeamAssistantRulesMock).toHaveBeenCalledWith({
        team_id: 'team-009-014',
      })
    );
    expect(await screen.findByTestId('team-rules-sync-feedback')).toHaveTextContent(
      'Team rules synced: 2 applied (effective next turn), 0 unchanged, 0 skipped.'
    );
  });

  it('[R1-3] TeamCreateModal preserves non-4-driver assistant (qwen) as Assistant default without falling back to Codex, and only sends backend on explicit override', async () => {
    // Exact Core team_drivers.rs:14 response for a Qwen assistant: 4 override drivers, all isAssistantDefault=false
    getDriverOptionsMock.mockResolvedValueOnce({
      drivers: [
        {
          driverId: 'codex',
          backend: 'codex',
          label: 'Codex',
          teamSupported: true,
          inPlaceSwitchSupported: true,
          isAssistantDefault: false,
          hasCustomRule: false,
          defaultModelMode: 'auto',
          defaultModelValue: null,
        },
        {
          driverId: 'antigravity',
          backend: 'antigravity',
          label: 'Antigravity',
          teamSupported: true,
          inPlaceSwitchSupported: true,
          isAssistantDefault: false,
          hasCustomRule: false,
          defaultModelMode: 'auto',
          defaultModelValue: null,
        },
        {
          driverId: 'claude',
          backend: 'claude',
          label: 'Claude',
          teamSupported: true,
          inPlaceSwitchSupported: true,
          isAssistantDefault: false,
          hasCustomRule: false,
          defaultModelMode: 'auto',
          defaultModelValue: null,
        },
        {
          driverId: 'aionrs',
          backend: 'aionrs',
          label: 'AionRS',
          teamSupported: true,
          inPlaceSwitchSupported: false,
          isAssistantDefault: false,
          hasCustomRule: false,
          defaultModelMode: 'auto',
          defaultModelValue: null,
        },
      ],
    });

    renderWithSWR(<TeamCreateModal visible onClose={vi.fn()} onCreated={vi.fn()} />);

    fireEvent.change(screen.getByPlaceholderText('Team name'), { target: { value: 'Qwen Team' } });
    fireEvent.click(screen.getByTestId('team-create-agent-option-qwen-coder'));

    await waitFor(() => expect(getDriverOptionsMock).toHaveBeenCalledWith({ assistant_id: 'qwen-coder' }));
    const driverSelect = await screen.findByTestId(/team-create-member-driver-/);

    // Must preserve Qwen as Assistant default, NOT silently rewrite to Codex!
    expect(driverSelect).toHaveTextContent('Assistant default (qwen)');
    expect(driverSelect).not.toHaveTextContent('Codex');

    // Explicitly switch to Codex and back to Assistant default -> backend override clears back to omitted
    fireEvent.click(driverSelect);
    fireEvent.click(await screen.findByRole('option', { name: /Codex/ }));
    expect(driverSelect).toHaveTextContent('Codex');
    fireEvent.click(driverSelect);
    fireEvent.click(await screen.findByRole('option', { name: 'Assistant default (qwen)' }));
    expect(driverSelect).toHaveTextContent('Assistant default (qwen)');

    fireEvent.click(screen.getByRole('button', { name: 'Confirm Create' }));
    await waitFor(() => expect(createTeamMock).toHaveBeenCalledTimes(1));

    const submittedAgent = createTeamMock.mock.calls[0][0].agents[0];
    expect(submittedAgent).toEqual({
      role: 'leader',
      assistant_name: 'Qwen 编程助手',
      assistant_id: 'qwen-coder',
    });
    expect(submittedAgent).not.toHaveProperty('backend');
    expect(submittedAgent).not.toHaveProperty('model');
  });

  it('[R1-4] TeamCreateModal and TeamAddMemberPopover omit model on Auto (default) so Core C2 resolves driver fixed model A instead of assistant general model B', async () => {
    // Even if assistant detail has a general default model B, choosing "Auto (default)" must NOT send model B!
    const { ipcBridge } = await import('@/common');
    vi.mocked(ipcBridge.assistants.get.invoke).mockResolvedValue({
      id: 'exec-master',
      engine: { agent: { type: 'antigravity', source: 'builtin' } },
      defaults: { model: { mode: 'fixed', value: 'assistant-general-model-B' } },
      preferences: { last_model_id: 'assistant-general-model-B' },
    } as never);

    // 1. TeamCreateModal: switch model from prefilled fixed model A back to "Auto (default)"
    const createRender = renderWithSWR(<TeamCreateModal visible onClose={vi.fn()} onCreated={vi.fn()} />);
    fireEvent.change(screen.getByPlaceholderText('Team name'), { target: { value: 'Auto Model Team' } });
    fireEvent.click(screen.getByTestId('team-create-agent-option-exec-master'));

    const modelSelect = await screen.findByTestId(/team-create-member-model-/);
    await waitFor(() => expect(modelSelect).toHaveTextContent('Gemini 4 Neon'));

    fireEvent.click(modelSelect);
    fireEvent.click(await screen.findByRole('option', { name: 'Auto (default)' }));
    fireEvent.click(screen.getByRole('button', { name: 'Confirm Create' }));

    await waitFor(() => expect(createTeamMock).toHaveBeenCalledTimes(1));
    const createdAgent = createTeamMock.mock.calls[0][0].agents[0];
    expect(createdAgent).toEqual({
      role: 'leader',
      assistant_name: '示例执行助手',
      assistant_id: 'exec-master',
    });
    expect(createdAgent).not.toHaveProperty('model');
    expect(createdAgent).not.toHaveProperty('backend');
    createRender.unmount();

    // 2. TeamAddMemberPopover: switch model from prefilled fixed model A back to "Auto (default)"
    const team = makeTeam();
    renderWithSWR(
      <TeamTabsProvider
        assistants={team.assistants}
        statusMap={new Map()}
        defaultActiveSlotId='lead-slot'
        team_id={team.id}
        addAssistant={addAssistantMock}
      >
        <TeamAddMemberPopover>
          <button type='button' data-testid='open-add-popover-r4'>
            Add
          </button>
        </TeamAddMemberPopover>
      </TeamTabsProvider>
    );

    fireEvent.click(screen.getByTestId('open-add-popover-r4'));
    fireEvent.click(await screen.findByTestId('team-add-member-option-exec-master'));
    const configPanel = await screen.findByTestId('team-add-member-driver-config');
    const popModelSelect = within(configPanel).getByTestId('team-add-member-model-select');
    await waitFor(() => expect(popModelSelect).toHaveTextContent('Gemini 4 Neon'));

    fireEvent.click(popModelSelect);
    fireEvent.click(await screen.findByRole('option', { name: 'Auto (default)' }));
    fireEvent.click(within(configPanel).getByTestId('team-add-member-confirm-btn'));

    await waitFor(() => expect(addAssistantMock).toHaveBeenCalledTimes(1));
    const addedAgent = addAssistantMock.mock.calls[0][0];
    expect(addedAgent).toEqual({
      role: 'teammate',
      assistant_name: '示例执行助手',
      assistant_id: 'exec-master',
    });
    expect(addedAgent).not.toHaveProperty('model');
    expect(addedAgent).not.toHaveProperty('backend');
    expect(ipcBridge.assistants.get.invoke).not.toHaveBeenCalled();
  });

  it('folds leader toolbar actions into MoreOne dropdown in member order and keeps right-side controls visible and clickable in narrow layout (020)', async () => {
    const user = userEvent.setup();
    localStorage.setItem('team-view-mode-team-009-014', 'single');

    const { unmount } = renderWithSWR(<TeamPage team={makeTeam()} />);
    await screen.findByTestId('chat-view-lead-conv');

    const leaderHeader = screen.getByTestId('team-slot-header-lead-slot');
    const leaderActionsBar = screen.getByTestId('team-slot-header-actions-lead-slot');

    // Default folded: none of the 4 legacy flat leader controls are rendered inline.
    expect(screen.queryByTestId('restart-lead-conv')).not.toBeInTheDocument();
    expect(screen.queryByTestId('leader-context-reset-lead-slot')).not.toBeInTheDocument();
    expect(screen.queryByTestId('leader-apply-rules-lead-slot')).not.toBeInTheDocument();
    expect(screen.queryByTestId('leader-switch-driver-lead-slot')).not.toBeInTheDocument();
    expect(screen.queryByTestId('team-agent-action-apply-rules-lead-slot')).not.toBeInTheDocument();

    // Flex anti-crowding layout: header & right action bar allow shrinking while trigger & fullscreen stay intact.
    expect(leaderHeader.className).toContain('min-w-0');
    expect(leaderActionsBar.className).toContain('min-w-0');
    expect(leaderActionsBar.className).toContain('shrink');

    // Original right-side options (cron manager, model selector, folded MoreOne trigger, fullscreen toggle) remain visible & clickable.
    expect(within(leaderActionsBar).getByTestId('cron-manager')).toBeVisible();
    expect(within(leaderActionsBar).getByTestId('model-selector-lead-conv')).toBeVisible();
    const leaderTrigger = within(leaderActionsBar).getByTestId('team-agent-actions-trigger-lead-slot');
    expect(leaderTrigger).toBeVisible();
    expect(leaderTrigger).toHaveAccessibleName('team.agentActions.label');
    expect(await screen.findByTestId('slot-rules-stale-dot-lead-slot')).toBeVisible();

    const fullscreenToggle = within(leaderActionsBar).getByTestId('team-slot-fullscreen-toggle-lead-slot');
    expect(fullscreenToggle).toBeVisible();

    // Open leader MoreOne menu -> exact 4 actions in member-aligned order.
    await user.click(leaderTrigger);
    const applyItem = await screen.findByTestId('team-agent-action-apply-rules-lead-slot');
    const switchItem = screen.getByTestId('team-agent-action-switch-driver-lead-slot');
    const reconnectItem = screen.getByTestId('team-agent-action-reconnect-lead-slot');
    const resetItem = screen.getByTestId('team-agent-action-context-reset-lead-slot');

    const menuItems = Array.from(applyItem.closest('[role="menu"]')?.querySelectorAll('[role="menuitem"]') ?? []);
    expect(menuItems).toEqual([applyItem, switchItem, reconnectItem, resetItem]);
    expect(within(applyItem).getByTestId('menu-rules-stale-dot-lead-slot')).toBeInTheDocument();
    expect(resetItem).toHaveTextContent('team.agentActions.leaderResetTitle');
    expect(resetItem).toHaveStyle({ color: 'rgb(var(--danger-6))' });

    // Fullscreen toggle remains clickable and switches from single view back to parallel view.
    await user.click(fullscreenToggle);
    expect(await screen.findByTestId('team-slots-scroll-container')).toBeInTheDocument();
    unmount();

    // AionRS leader: shows only apply-rules & disabled switch-driver; hides ACP reconnect & leader context reset.
    localStorage.clear();
    const aionrsTeam: TTeam = {
      ...makeTeam(),
      id: 'team-aionrs-leader-fold',
      assistants: [
        {
          slot_id: 'lead-aionrs',
          conversation_id: 'lead-aionrs-conv',
          role: 'leader',
          assistant_id: 'exec-master',
          assistant_backend: 'aionrs',
          assistant_name: 'AionRS 队长',
          status: 'idle',
          context_reset: { supported: false, availability: 'leader_not_targetable' },
          leader_context_reset: { supported: false, availability: 'unsupported' },
        },
      ],
    };
    teamGetMock.mockResolvedValue(aionrsTeam);
    getConversationOrNullMock.mockResolvedValue({
      id: 'lead-aionrs-conv',
      type: 'aionrs',
      name: 'lead-aionrs-conv',
      created_at: 1,
      modified_at: 1,
      extra: { backend: 'aionrs' },
    });
    renderWithSWR(<TeamPage team={aionrsTeam} />);
    await screen.findByTestId('chat-view-lead-aionrs-conv');
    expect(screen.getByTestId('mock-aionrs-model-selector')).toBeVisible();

    await user.click(screen.getByTestId('team-agent-actions-trigger-lead-aionrs'));
    expect(await screen.findByTestId('team-agent-action-apply-rules-lead-aionrs')).toBeInTheDocument();
    const aionrsSwitchItem = screen.getByTestId('team-agent-action-switch-driver-lead-aionrs');
    expect(aionrsSwitchItem).toHaveClass('arco-dropdown-menu-disabled');
    expect(screen.queryByTestId('team-agent-action-reconnect-lead-aionrs')).not.toBeInTheDocument();
    expect(screen.queryByTestId('team-agent-action-context-reset-lead-aionrs')).not.toBeInTheDocument();
  });
});
