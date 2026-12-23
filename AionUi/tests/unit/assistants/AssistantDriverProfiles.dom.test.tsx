import React from 'react';
import { act, fireEvent, render, renderHook, screen, waitFor } from '@testing-library/react';
import { ConfigProvider } from '@arco-design/web-react';
import { MemoryRouter } from 'react-router-dom';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { Message } from '@arco-design/web-react';
import type { ManagedAgent } from '@/renderer/utils/model/agentTypes';
import type { AssistantListItem } from '@/renderer/pages/settings/AssistantSettings/types';

const {
  listAssistantsMock,
  getAssistantMock,
  updateAssistantMock,
  createAssistantMock,
  getDriverProfilesMock,
  updateDriverProfileMock,
  deleteDriverProfileMock,
  listAvailableSkillsMock,
  writeAssistantRuleMock,
  deleteAssistantRuleMock,
  mcpListServersMock,
  getClientBusinessSettingMock,
} = vi.hoisted(() => ({
  listAssistantsMock: vi.fn(),
  getAssistantMock: vi.fn(),
  updateAssistantMock: vi.fn(),
  createAssistantMock: vi.fn(),
  getDriverProfilesMock: vi.fn(),
  updateDriverProfileMock: vi.fn(),
  deleteDriverProfileMock: vi.fn(),
  listAvailableSkillsMock: vi.fn(),
  writeAssistantRuleMock: vi.fn(),
  deleteAssistantRuleMock: vi.fn(),
  mcpListServersMock: vi.fn(),
  getClientBusinessSettingMock: vi.fn(),
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    assistants: {
      list: { invoke: (...args: unknown[]) => listAssistantsMock(...args) },
      get: { invoke: (...args: unknown[]) => getAssistantMock(...args) },
      create: { invoke: (...args: unknown[]) => createAssistantMock(...args) },
      update: { invoke: (...args: unknown[]) => updateAssistantMock(...args) },
      delete: { invoke: vi.fn() },
      setState: { invoke: vi.fn() },
      getDriverProfiles: { invoke: (...args: unknown[]) => getDriverProfilesMock(...args) },
      updateDriverProfile: { invoke: (...args: unknown[]) => updateDriverProfileMock(...args) },
      deleteDriverProfile: { invoke: (...args: unknown[]) => deleteDriverProfileMock(...args) },
    },
    mcpService: {
      listServers: { invoke: mcpListServersMock },
    },
    fs: {
      listAvailableSkills: { invoke: listAvailableSkillsMock },
      writeAssistantRule: { invoke: writeAssistantRuleMock },
      deleteAssistantRule: { invoke: deleteAssistantRuleMock },
      importSkills: { invoke: vi.fn() },
      getImageBase64: { invoke: vi.fn() },
    },
    dialog: {
      showOpen: { invoke: vi.fn() },
    },
  },
}));

vi.mock('@/common/adapter/ipcBridge', () => ({
  mcpService: {
    listServers: { invoke: mcpListServersMock },
  },
}));

vi.mock('@/renderer/services/clientBusinessSettings', () => ({
  getClientBusinessSetting: getClientBusinessSettingMock,
}));

vi.mock('@/common/config/configService', () => ({
  configService: {
    whenReady: () => Promise.resolve(),
    get: () => undefined,
    set: () => Promise.resolve(),
    setLocal: () => {},
  },
}));

vi.mock('@/renderer/hooks/agent/useManagedAgents', () => ({
  useManagedAgentRuntimeCatalog: () => [
    {
      id: 'agent-codex',
      backend: 'codex',
      agent_type: 'acp',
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
      id: 'agent-agy',
      backend: 'antigravity',
      agent_type: 'antigravity',
      enabled: true,
      status: 'online',
      available_models: {
        current_model_id: 'gemini-4-neon',
        available_models: [{ id: 'gemini-4-neon', label: 'Gemini 4 Neon' }],
      },
    },
  ],
}));

vi.mock('@/renderer/hooks/agent/useModelProviderList', () => ({
  useModelProviderList: () => ({
    providers: [{ id: 'p1', name: 'OpenAI', models: ['o4-mini'], enabled: true }],
    getAvailableModels: (provider: { models?: string[] }) => provider.models ?? [],
  }),
}));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: { defaultValue?: string }) => options?.defaultValue ?? key,
    i18n: { language: 'zh-CN' },
  }),
}));

vi.mock('swr', () => ({
  mutate: vi.fn().mockResolvedValue(undefined),
}));

vi.mock('@/renderer/hooks/assistant/useAssistantOrder', () => ({
  useAssistantOrder: () => ({
    assistantOrder: [],
    setAssistantOrder: vi.fn(async () => {}),
  }),
}));

vi.mock('@/renderer/utils/model/agentLogo', () => ({
  useAgentLogos: () => ({}),
  resolveAgentAvatar: () => ({ kind: 'fallback', value: '' }),
}));

vi.mock('@/renderer/components/chat/EmojiPicker', () => ({
  default: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}));

vi.mock('@/renderer/components/Markdown', () => ({
  default: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
}));

import { useAssistantEditor } from '@/renderer/hooks/assistant/useAssistantEditor';
import { useAssistantList } from '@/renderer/hooks/assistant/useAssistantList';
import AssistantEditorPage from '@/renderer/pages/settings/AssistantSettings/AssistantEditorPage';
import DriverProfilesSection from '@/renderer/pages/settings/AssistantSettings/editor/DriverProfilesSection';
import type { AssistantEditorViewModel } from '@/renderer/pages/settings/AssistantSettings/types';

const baseDetail = {
  id: 'builtin-leader',
  source: 'builtin' as const,
  profile: {
    name: '团队规划大师',
    name_i18n: {},
    description: 'Plan teams',
    description_i18n: {},
    avatar: '🧭',
  },
  state: { enabled: true, sort_order: 1 },
  engine: {
    agent_id: 'agent-codex',
    agent: { type: 'acp', source: 'builtin' as const, acp_backend: 'codex' },
  },
  rules: { content: 'Default rules', storage_mode: 'builtin_asset' },
  prompts: { recommended: [], recommended_i18n: {} },
  defaults: {
    model: { mode: 'auto' as const },
    permission: { mode: 'auto' as const },
    thought_level: { mode: 'auto' as const },
    skills: { mode: 'auto' as const, value: [] },
    mcps: { mode: 'auto' as const, value: [] },
  },
  capabilities: {
    default_skill_ids: [],
    custom_skill_names: [],
    default_disabled_builtin_skill_ids: [],
  },
  preferences: {
    last_skill_ids: [],
    last_disabled_builtin_skill_ids: [],
    last_mcp_ids: [],
  },
};

const builtinAssistant: AssistantListItem = {
  id: 'builtin-leader',
  source: 'builtin',
  name: '团队规划大师',
  name_i18n: {},
  description_i18n: {},
  enabled: true,
  sort_order: 1,
  agent_id: 'agent-codex',
  agent: { type: 'acp', source: 'builtin', acp_backend: 'codex' },
  enabled_skills: [],
  custom_skill_names: [],
  disabled_builtin_skills: [],
  context_i18n: {},
  prompts: [],
  prompts_i18n: {},
  models: [],
  agent_status: 'online',
  team_selectable: true,
  deletable: false,
};

describe('Assistant per-driver configuration (014 + 009 save hint)', () => {
  const mockMessage = {
    success: vi.fn(),
    error: vi.fn(),
    warning: vi.fn(),
    info: vi.fn(),
  } as unknown as ReturnType<typeof Message.useMessage>[0];

  beforeEach(() => {
    vi.clearAllMocks();
    listAssistantsMock.mockResolvedValue([builtinAssistant]);
    getAssistantMock.mockResolvedValue(baseDetail);
    updateAssistantMock.mockResolvedValue({ id: 'builtin-leader' });
    createAssistantMock.mockResolvedValue({ id: 'custom-new' });
    listAvailableSkillsMock.mockResolvedValue([]);
    mcpListServersMock.mockResolvedValue([]);
    getClientBusinessSettingMock.mockResolvedValue([]);
    writeAssistantRuleMock.mockResolvedValue(true);
    deleteAssistantRuleMock.mockResolvedValue(true);
    getDriverProfilesMock.mockResolvedValue({
      assistantId: 'builtin-leader',
      defaultDriver: 'codex',
      profiles: {
        codex: {
          driverId: 'codex',
          hasCustomRule: true,
          ruleContent: 'Codex specific rules',
          defaultModelMode: 'fixed',
          defaultModelValue: 'gpt-6.2-astra',
          updatedAt: 100,
        },
      },
    });
    updateDriverProfileMock.mockResolvedValue({
      driverId: 'antigravity',
      hasCustomRule: true,
      ruleContent: 'AGY specific rules',
      defaultModelMode: 'fixed',
      defaultModelValue: 'gemini-4-neon',
      updatedAt: 200,
    });
    deleteDriverProfileMock.mockResolvedValue({ deleted: true });
  });

  it('loads per-driver profiles for builtin assistants, saves edits with team-sync hint, and deletes cleared inherited overrides', async () => {
    const { result } = renderHook(() =>
      useAssistantEditor({
        localeKey: 'zh-CN',
        activeAssistant: builtinAssistant,
        setActiveAssistantId: vi.fn(),
        loadAssistants: vi.fn(async () => {}),
        assistants: [builtinAssistant],
        assistantOrder: ['builtin-leader'],
        setAssistantOrder: vi.fn(async () => {}),
        message: mockMessage,
      })
    );

    await act(async () => {
      await result.current.handleEdit(builtinAssistant);
    });

    expect(result.current.isEditorReady).toBe(true);
    expect(result.current.driverDefaultDriver).toBe('codex');
    expect(result.current.driverProfiles.codex).toMatchObject({
      ruleContent: 'Codex specific rules',
      defaultModelMode: 'fixed',
      defaultModelValue: 'gpt-6.2-astra',
      hasServerProfile: true,
    });
    expect(result.current.driverProfiles.antigravity).toMatchObject({
      ruleContent: '',
      defaultModelMode: 'auto',
      defaultModelValue: '',
      hasServerProfile: false,
    });

    // Edit antigravity override AND reset codex override back to inherited empty + auto
    act(() => {
      result.current.setDriverProfileRule('antigravity', 'AGY specific rules');
      result.current.setDriverProfileModelMode('antigravity', 'fixed');
      result.current.setDriverProfileModelValue('antigravity', 'gemini-4-neon');
      result.current.resetDriverProfile('codex');
    });

    await act(async () => {
      await result.current.handleSave();
    });

    expect(updateDriverProfileMock).toHaveBeenCalledWith({
      id: 'builtin-leader',
      driverId: 'antigravity',
      ruleContent: 'AGY specific rules',
      defaultModelMode: 'fixed',
      defaultModelValue: 'gemini-4-neon',
    });
    expect(deleteDriverProfileMock).toHaveBeenCalledWith({
      id: 'builtin-leader',
      driverId: 'codex',
    });
    expect(mockMessage.success).toHaveBeenCalledWith(
      'Saved. You can apply the latest rules in existing teams with one click.'
    );
  });

  it('keeps the save guard active when driver profiles fail to load so config is never overwritten', async () => {
    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    getDriverProfilesMock.mockRejectedValueOnce(new Error('driver profiles unavailable'));

    const { result } = renderHook(() =>
      useAssistantEditor({
        localeKey: 'zh-CN',
        activeAssistant: builtinAssistant,
        setActiveAssistantId: vi.fn(),
        loadAssistants: vi.fn(async () => {}),
        assistants: [builtinAssistant],
        assistantOrder: ['builtin-leader'],
        setAssistantOrder: vi.fn(async () => {}),
        message: mockMessage,
      })
    );

    await act(async () => {
      await result.current.handleEdit(builtinAssistant);
    });

    expect(result.current.isEditorReady).toBe(false);
    expect(result.current.editorLoadError).toBe('driver profiles unavailable');

    await act(async () => {
      await result.current.handleSave();
    });

    expect(updateAssistantMock).not.toHaveBeenCalled();
    expect(updateDriverProfileMock).not.toHaveBeenCalled();
    expect(deleteDriverProfileMock).not.toHaveBeenCalled();
    consoleErrorSpy.mockRestore();
  });

  it.each(['builtin', 'custom'] as const)('controls model creation for a %s catalog', async (source) => {
    const setModelValue = vi.fn();
    const draft = {
      ruleContent: '',
      defaultModelMode: 'fixed' as const,
      defaultModelValue: 'current',
      hasServerProfile: true,
    };
    render(
      <DriverProfilesSection
        defaultDriver='codex'
        profiles={{ codex: draft, antigravity: draft, claude: draft, aionrs: draft }}
        setRuleContent={vi.fn()}
        setModelMode={vi.fn()}
        setModelValue={setModelValue}
        resetDriver={vi.fn()}
        managedAgentRuntimeCatalog={[
          {
            id: 'agent-codex',
            backend: 'codex',
            agent_source: source,
            available_models: {
              available_models: [
                { id: 'current', label: 'Current' },
                { id: 'other', label: 'Other' },
              ],
            },
          } as ManagedAgent,
        ]}
        providers={[]}
        getAvailableModels={() => []}
        availableBackends={[]}
      />
    );
    const select = screen.getByTestId('driver-profile-model-select-codex');
    fireEvent.click(select);
    await screen.findByText('Other');
    const input = select.querySelector('input')!;
    fireEvent.change(input, { target: { value: 'delisted' } });
    if (source === 'custom') {
      fireEvent.click(await screen.findByRole('option', { name: 'delisted' }));
      expect(setModelValue).toHaveBeenCalledWith('codex', 'delisted');
    } else {
      await waitFor(() => expect(screen.queryByText('Other')).toBeNull());
      expect(screen.queryByRole('option', { name: 'delisted' })).toBeNull();
      fireEvent.keyDown(input, { key: 'Enter', keyCode: 13 });
      expect(setModelValue).not.toHaveBeenCalled();
    }
  });

  it('renders DriverProfilesSection with inherit-default badge when empty and switches across all four drivers', async () => {
    const setRuleContent = vi.fn();
    const setModelMode = vi.fn();
    const setModelValue = vi.fn();
    const resetDriver = vi.fn();

    render(
      <MemoryRouter>
        <ConfigProvider>
          <DriverProfilesSection
            defaultDriver='codex'
            profiles={{
              codex: {
                ruleContent: 'Codex custom instructions',
                defaultModelMode: 'fixed',
                defaultModelValue: 'gpt-6.2-astra',
                hasServerProfile: true,
              },
              antigravity: {
                ruleContent: '',
                defaultModelMode: 'auto',
                defaultModelValue: '',
                hasServerProfile: false,
              },
              claude: {
                ruleContent: '',
                defaultModelMode: 'auto',
                defaultModelValue: '',
                hasServerProfile: false,
              },
              aionrs: {
                ruleContent: '',
                defaultModelMode: 'auto',
                defaultModelValue: '',
                hasServerProfile: false,
              },
            }}
            setRuleContent={setRuleContent}
            setModelMode={setModelMode}
            setModelValue={setModelValue}
            resetDriver={resetDriver}
            managedAgentRuntimeCatalog={[
              {
                id: 'agent-codex',
                backend: 'codex',
                agent_type: 'acp',
                name: 'Codex',
                enabled: true,
                status: 'online',
                available_models: {
                  current_model_id: 'gpt-6.2-astra',
                  available_models: [{ id: 'gpt-6.2-astra', label: 'GPT-6.2 Astra' }],
                },
              } as unknown as ManagedAgent,
            ]}
            providers={[]}
            getAvailableModels={() => []}
            availableBackends={[]}
          />
        </ConfigProvider>
      </MemoryRouter>
    );

    // Default tab is codex with custom rules active
    expect(screen.getByTestId('driver-profile-tab-codex')).toHaveAttribute('aria-selected', 'true');
    expect(screen.getByTestId('driver-profile-rule-custom-badge')).toHaveTextContent('Custom rules active');

    // Switch to antigravity -> empty rule clearly shows "Inherits default rules"
    fireEvent.click(screen.getByTestId('driver-profile-tab-antigravity'));
    expect(screen.getByTestId('driver-profile-tab-antigravity')).toHaveAttribute('aria-selected', 'true');
    expect(screen.getByTestId('driver-profile-rule-inherit-badge')).toHaveTextContent('Inherits default rules');

    fireEvent.change(screen.getByTestId('driver-profile-rule-input-antigravity'), {
      target: { value: 'New AGY rule' },
    });
    expect(setRuleContent).toHaveBeenCalledWith('antigravity', 'New AGY rule');

    // Switch back to codex and click "Use default rules" -> clears to empty string
    fireEvent.click(screen.getByTestId('driver-profile-tab-codex'));
    fireEvent.click(screen.getByTestId('driver-profile-clear-rule-codex'));
    expect(setRuleContent).toHaveBeenCalledWith('codex', '');

    // All 4 drivers are rendered
    expect(screen.getByTestId('driver-profile-tab-claude')).toBeInTheDocument();
    expect(screen.getByTestId('driver-profile-tab-aionrs')).toBeInTheDocument();
    await waitFor(() => expect(screen.getByTestId('driver-profile-model-select-codex')).toBeInTheDocument());
  });

  it('[R1-6] retains created assistant ID on partial driver-profile write failure during create so retry updates instead of creating duplicates', async () => {
    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const setActiveAssistantIdMock = vi.fn();
    createAssistantMock.mockResolvedValue({ id: 'created-once-id' });
    updateAssistantMock.mockResolvedValue({ id: 'created-once-id' });
    // First driver succeeds, second driver fails on attempt 1, succeeds on attempt 2
    updateDriverProfileMock
      .mockResolvedValueOnce({
        driverId: 'codex',
        hasCustomRule: true,
        ruleContent: 'Codex create rule',
        defaultModelMode: 'fixed',
        defaultModelValue: 'gpt-6.2-astra',
        updatedAt: 100,
      })
      .mockRejectedValueOnce(new Error('temporary driver write error'))
      .mockResolvedValueOnce({
        driverId: 'antigravity',
        hasCustomRule: true,
        ruleContent: 'AGY create rule',
        defaultModelMode: 'fixed',
        defaultModelValue: 'gemini-4-neon',
        updatedAt: 200,
      });

    const { result } = renderHook(() =>
      useAssistantEditor({
        localeKey: 'zh-CN',
        activeAssistant: null,
        setActiveAssistantId: setActiveAssistantIdMock,
        loadAssistants: vi.fn(async () => {}),
        assistants: [],
        assistantOrder: [],
        setAssistantOrder: vi.fn(async () => {}),
        message: mockMessage,
      })
    );

    await act(async () => {
      await result.current.handleCreate();
    });

    act(() => {
      result.current.setEditName('新建多驱动助手');
      result.current.setEditContext('Default rule');
      result.current.setDriverProfileRule('codex', 'Codex create rule');
      result.current.setDriverProfileModelMode('codex', 'fixed');
      result.current.setDriverProfileModelValue('codex', 'gpt-6.2-astra');
      result.current.setDriverProfileRule('antigravity', 'AGY create rule');
      result.current.setDriverProfileModelMode('antigravity', 'fixed');
      result.current.setDriverProfileModelValue('antigravity', 'gemini-4-neon');
    });

    // Save #1: create succeeds, codex profile succeeds, antigravity profile fails
    await act(async () => {
      await result.current.handleSave();
    });

    expect(createAssistantMock).toHaveBeenCalledTimes(1);
    expect(setActiveAssistantIdMock).toHaveBeenCalledWith('created-once-id');
    expect(result.current.isCreating).toBe(false);
    expect(result.current.isEditorReady).toBe(true);
    expect(result.current.editVisible).toBe(true);
    expect(mockMessage.error).toHaveBeenCalledTimes(1);

    // Save #2 (retry): MUST NOT call create() again; updates created-once-id and finishes remaining antigravity profile
    await act(async () => {
      await result.current.handleSave();
    });

    expect(createAssistantMock).toHaveBeenCalledTimes(1);
    expect(updateAssistantMock).toHaveBeenCalledWith(
      expect.objectContaining({
        id: 'created-once-id',
        name: '新建多驱动助手',
      })
    );
    expect(updateDriverProfileMock).toHaveBeenCalledTimes(3);
    expect(updateDriverProfileMock).toHaveBeenLastCalledWith({
      id: 'created-once-id',
      driverId: 'antigravity',
      ruleContent: 'AGY create rule',
      defaultModelMode: 'fixed',
      defaultModelValue: 'gemini-4-neon',
    });
    expect(result.current.editVisible).toBe(false);
    consoleErrorSpy.mockRestore();
  });

  it('[R1-6] retains created assistant ID on partial driver-profile write failure during duplicate so retry never creates a second copy', async () => {
    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const setActiveAssistantIdMock = vi.fn();
    createAssistantMock.mockResolvedValue({ id: 'duplicated-once-id' });
    updateAssistantMock.mockResolvedValue({ id: 'duplicated-once-id' });
    updateDriverProfileMock.mockRejectedValueOnce(new Error('codex profile write failed')).mockResolvedValueOnce({
      driverId: 'codex',
      hasCustomRule: true,
      ruleContent: 'Codex specific rules',
      defaultModelMode: 'fixed',
      defaultModelValue: 'gpt-6.2-astra',
      updatedAt: 300,
    });

    const { result } = renderHook(() =>
      useAssistantEditor({
        localeKey: 'zh-CN',
        activeAssistant: null,
        setActiveAssistantId: setActiveAssistantIdMock,
        loadAssistants: vi.fn(async () => {}),
        assistants: [builtinAssistant],
        assistantOrder: ['builtin-leader'],
        setAssistantOrder: vi.fn(async () => {}),
        message: mockMessage,
      })
    );

    await act(async () => {
      await result.current.handleDuplicate(builtinAssistant);
    });

    expect(result.current.isCreating).toBe(true);
    expect(result.current.isEditorReady).toBe(true);

    // Save #1 fails during driver profile copy
    await act(async () => {
      await result.current.handleSave();
    });

    expect(createAssistantMock).toHaveBeenCalledTimes(1);
    expect(setActiveAssistantIdMock).toHaveBeenCalledWith('duplicated-once-id');
    expect(result.current.isCreating).toBe(false);
    expect(result.current.isEditorReady).toBe(true);
    expect(result.current.editVisible).toBe(true);

    // Save #2 retries against duplicated-once-id without calling create() a second time
    await act(async () => {
      await result.current.handleSave();
    });

    expect(createAssistantMock).toHaveBeenCalledTimes(1);
    expect(updateAssistantMock).toHaveBeenCalledWith(
      expect.objectContaining({
        id: 'duplicated-once-id',
      })
    );
    expect(updateDriverProfileMock).toHaveBeenLastCalledWith({
      id: 'duplicated-once-id',
      driverId: 'codex',
      ruleContent: 'Codex specific rules',
      defaultModelMode: 'fixed',
      defaultModelValue: 'gpt-6.2-astra',
    });
    expect(result.current.editVisible).toBe(false);
    consoleErrorSpy.mockRestore();
  });

  type RealHarnessHandle = {
    editor: ReturnType<typeof useAssistantEditor>;
    activeAssistant: AssistantListItem | null;
  };

  const RealAssistantEditorHarness: React.FC<{
    message: ReturnType<typeof Message.useMessage>[0];
    onHandle?: (handle: RealHarnessHandle) => void;
  }> = ({ message, onHandle }) => {
    const {
      assistants,
      activeAssistantId,
      setActiveAssistantId,
      activeAssistant,
      loadAssistants,
      assistantOrder,
      setAssistantOrder,
      localeKey,
    } = useAssistantList();

    const editor = useAssistantEditor({
      localeKey,
      activeAssistant,
      setActiveAssistantId,
      loadAssistants,
      assistants,
      assistantOrder,
      setAssistantOrder,
      message,
    });

    onHandle?.({ editor, activeAssistant });

    const effectiveEditorAssistant =
      editor.createdAssistantId && activeAssistant?.id !== editor.createdAssistantId ? null : activeAssistant;
    const showEditor =
      editor.editVisible && (editor.isCreating || activeAssistantId !== null || Boolean(editor.hasVerifiedSaveTarget));

    const viewModel: AssistantEditorViewModel = {
      isCreating: editor.isCreating,
      isSaving: editor.isSaving,
      loadState: {
        isReady: editor.isEditorReady,
        isLoading: editor.isLoadingEditorResources,
        error: editor.editorLoadError,
        hasVerifiedTarget: editor.hasVerifiedSaveTarget,
      },
      profile: {
        name: editor.editName,
        setName: editor.setEditName,
        description: editor.editDescription,
        setDescription: editor.setEditDescription,
        avatar: editor.editAvatar,
        setAvatar: editor.setEditAvatar,
        setAvatarPreview: editor.setEditAvatarPreview,
        builtinAvatarOptions: [],
      },
      agent: {
        value: editor.editAgent,
        setValue: editor.setEditAgent,
        availableBackends: [
          {
            id: 'agent-codex',
            name: 'Codex',
            runtimeKey: 'codex',
            modelOptions: [{ value: 'gpt-6.2-astra', label: 'GPT-6.2 Astra' }],
          },
        ],
      },
      prompts: {
        text: editor.editRecommendedPromptsText,
        setText: editor.setEditRecommendedPromptsText,
      },
      defaults: {
        model: {
          mode: editor.defaultModelMode,
          setMode: editor.setDefaultModelMode,
          value: editor.defaultModelValue,
          setValue: editor.setDefaultModelValue,
        },
        permission: {
          mode: editor.defaultPermissionMode,
          setMode: editor.setDefaultPermissionMode,
          value: editor.defaultPermissionValue,
          setValue: editor.setDefaultPermissionValue,
        },
        thoughtLevel: {
          mode: editor.defaultThoughtLevelMode,
          setMode: editor.setDefaultThoughtLevelMode,
          value: editor.defaultThoughtLevelValue,
          setValue: editor.setDefaultThoughtLevelValue,
        },
        skills: {
          mode: editor.defaultSkillsMode,
          setMode: editor.setDefaultSkillsMode,
        },
        mcps: {
          mode: editor.defaultMcpMode,
          setMode: editor.setDefaultMcpMode,
          availableServers: editor.availableMcpServers,
          selectedIds: editor.selectedMcpIds,
          setSelectedIds: editor.setSelectedMcpIds,
        },
      },
      rules: {
        content: editor.editContext,
        setContent: editor.setEditContext,
        viewMode: editor.promptViewMode,
        setViewMode: editor.setPromptViewMode,
      },
      driverProfiles: {
        defaultDriver: editor.driverDefaultDriver,
        profiles: editor.driverProfiles,
        setRuleContent: editor.setDriverProfileRule,
        setModelMode: editor.setDriverProfileModelMode,
        setModelValue: editor.setDriverProfileModelValue,
        resetDriver: editor.resetDriverProfile,
      },
      skills: {
        availableSkills: editor.availableSkills,
        selectedSkills: editor.selectedSkills,
        setSelectedSkills: editor.setSelectedSkills,
        pendingSkills: editor.pendingSkills,
        setDeletePendingSkillName: editor.setDeletePendingSkillName,
        setDeleteCustomSkillName: editor.setDeleteCustomSkillName,
        builtinAutoSkills: editor.builtinAutoSkills,
        disabledBuiltinSkills: editor.disabledBuiltinSkills,
        setDisabledBuiltinSkills: editor.setDisabledBuiltinSkills,
      },
      actions: {
        save: editor.handleSave,
        requestDelete: editor.handleDeleteClick,
        duplicate: (assistant) => void editor.handleDuplicate(assistant),
      },
    };

    return (
      <div>
        <button type='button' data-testid='harness-open-create' onClick={() => void editor.handleCreate()}>
          open-create
        </button>
        <button
          type='button'
          data-testid='harness-open-edit'
          onClick={() => {
            setActiveAssistantId(builtinAssistant.id);
            void editor.handleEdit(builtinAssistant);
          }}
        >
          open-edit
        </button>
        <button
          type='button'
          data-testid='harness-open-duplicate'
          onClick={() => void editor.handleDuplicate(builtinAssistant)}
        >
          open-duplicate
        </button>
        {showEditor ? (
          <AssistantEditorPage
            editor={viewModel}
            activeAssistant={effectiveEditorAssistant}
            onBack={() => editor.setEditVisible(false)}
          />
        ) : null}
      </div>
    );
  };

  it('[R2-B] locks per-driver controls while saving and never overwrites newer in-flight rule edits with stale request snapshots', async () => {
    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    let latestHandle!: RealHarnessHandle;
    let resolveCodexV1!: (value: unknown) => void;

    updateDriverProfileMock
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveCodexV1 = resolve;
          })
      )
      .mockRejectedValueOnce(new Error('antigravity transient failure'))
      .mockResolvedValueOnce({
        driverId: 'codex',
        hasCustomRule: true,
        ruleContent: 'Codex rule V2',
        defaultModelMode: 'fixed',
        defaultModelValue: 'gpt-6.2-astra',
        updatedAt: 300,
      })
      .mockResolvedValueOnce({
        driverId: 'antigravity',
        hasCustomRule: true,
        ruleContent: 'AGY rule V1',
        defaultModelMode: 'auto',
        defaultModelValue: null,
        updatedAt: 301,
      });

    render(
      <MemoryRouter>
        <ConfigProvider>
          <RealAssistantEditorHarness
            message={mockMessage}
            onHandle={(handle) => {
              latestHandle = handle;
            }}
          />
        </ConfigProvider>
      </MemoryRouter>
    );

    await waitFor(() => expect(listAssistantsMock).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByTestId('harness-open-edit'));

    const codexRuleInput = (await screen.findByTestId('driver-profile-rule-input-codex')) as HTMLTextAreaElement;
    await waitFor(() => expect(screen.getByTestId('btn-save-assistant')).not.toBeDisabled());

    // Edit Codex rule to V1 and Antigravity rule to V1
    fireEvent.change(codexRuleInput, { target: { value: 'Codex rule V1' } });
    fireEvent.click(screen.getByTestId('driver-profile-tab-antigravity'));
    fireEvent.change(screen.getByTestId('driver-profile-rule-input-antigravity'), {
      target: { value: 'AGY rule V1' },
    });
    fireEvent.click(screen.getByTestId('driver-profile-tab-codex'));

    // Click real Save button -> Codex V1 request is in-flight
    fireEvent.click(screen.getByTestId('btn-save-assistant'));
    await waitFor(() => expect(updateDriverProfileMock).toHaveBeenCalledTimes(1));

    // Defense 1: While saving, Save button, driver rule textarea, clear/reset buttons, and model controls are all disabled
    expect(screen.getByTestId('btn-save-assistant')).toBeDisabled();
    expect(screen.getByTestId('driver-profile-rule-input-codex')).toBeDisabled();
    expect(screen.getByTestId('driver-profile-clear-rule-codex')).toBeDisabled();
    expect(screen.getByTestId('driver-profile-reset-codex')).toBeDisabled();
    const modelRadios = screen
      .getByTestId('driver-profile-model-mode-codex')
      .querySelectorAll<HTMLInputElement>('input[type="radio"]');
    expect(modelRadios.length).toBeGreaterThan(0);
    modelRadios.forEach((radio) => expect(radio).toBeDisabled());
    expect(screen.getByTestId('driver-profile-model-select-codex').className).toContain('arco-select-disabled');

    // Defense 2: Simulate concurrent in-flight draft mutation to V2 before Codex V1 response returns
    act(() => {
      latestHandle.editor.setDriverProfileRule('codex', 'Codex rule V2');
    });

    // Resolve Codex V1 -> Antigravity fails -> editor stays open
    await act(async () => {
      resolveCodexV1({
        driverId: 'codex',
        hasCustomRule: true,
        ruleContent: 'Codex rule V1',
        defaultModelMode: 'fixed',
        defaultModelValue: 'gpt-6.2-astra',
        updatedAt: 200,
      });
    });

    await waitFor(() => expect(mockMessage.error).toHaveBeenCalledTimes(1));
    // Codex textarea MUST preserve V2 (never overwritten back to V1!) and controls unlock after save settles
    expect((screen.getByTestId('driver-profile-rule-input-codex') as HTMLTextAreaElement).value).toBe('Codex rule V2');
    expect(screen.getByTestId('driver-profile-rule-input-codex')).not.toBeDisabled();
    expect(screen.getByTestId('btn-save-assistant')).not.toBeDisabled();

    // Retry via real Save button -> MUST write Codex V2 (still dirty!) and Antigravity V1
    fireEvent.click(screen.getByTestId('btn-save-assistant'));
    await waitFor(() => expect(updateDriverProfileMock).toHaveBeenCalledTimes(4));

    const writeSequence = updateDriverProfileMock.mock.calls.map((call) => {
      const payload = call[0] as { driverId: string; ruleContent: string | null };
      return `${payload.driverId}:${payload.ruleContent}`;
    });
    expect(writeSequence).toEqual([
      'codex:Codex rule V1',
      'antigravity:AGY rule V1',
      'codex:Codex rule V2',
      'antigravity:AGY rule V1',
    ]);
    await waitFor(() => expect(screen.queryByTestId('assistant-editor-page')).toBeNull());
    consoleErrorSpy.mockRestore();
  });

  it('[R2-D] keeps the real Save button clickable for create and duplicate retries even when catalog refresh fails after ID creation, while preserving existing-edit load-error protection', async () => {
    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    let latestHandle!: RealHarnessHandle;

    // 1) CREATE flow: create succeeds -> driver write fails -> catalog refresh fails (activeAssistant stays null)
    const createdAssistantItem: AssistantListItem = {
      ...builtinAssistant,
      id: 'created-flaky-id',
      name: '网络波动新建助手',
      source: 'user',
      deletable: true,
    };
    listAssistantsMock
      .mockResolvedValueOnce([builtinAssistant]) // initial mount
      .mockRejectedValueOnce(new Error('network still flaky')) // postCreateError refresh fails -> old list lacks new ID!
      .mockResolvedValueOnce([builtinAssistant, createdAssistantItem]); // retry success refresh
    createAssistantMock.mockResolvedValueOnce({ id: 'created-flaky-id' });
    updateAssistantMock.mockResolvedValue({ id: 'created-flaky-id' });
    updateDriverProfileMock
      .mockResolvedValueOnce({
        driverId: 'codex',
        hasCustomRule: true,
        ruleContent: 'Codex flaky rule',
        defaultModelMode: 'auto',
        defaultModelValue: null,
        updatedAt: 100,
      })
      .mockRejectedValueOnce(new Error('antigravity write timeout'))
      .mockResolvedValueOnce({
        driverId: 'antigravity',
        hasCustomRule: true,
        ruleContent: 'AGY flaky rule',
        defaultModelMode: 'auto',
        defaultModelValue: null,
        updatedAt: 101,
      });

    const { unmount } = render(
      <MemoryRouter>
        <ConfigProvider>
          <RealAssistantEditorHarness
            message={mockMessage}
            onHandle={(handle) => {
              latestHandle = handle;
            }}
          />
        </ConfigProvider>
      </MemoryRouter>
    );

    await waitFor(() => expect(listAssistantsMock).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByTestId('harness-open-create'));
    await screen.findByTestId('assistant-editor-page');

    act(() => {
      latestHandle.editor.setEditName('网络波动新建助手');
      latestHandle.editor.setDriverProfileRule('codex', 'Codex flaky rule');
      latestHandle.editor.setDriverProfileRule('antigravity', 'AGY flaky rule');
    });

    // Click real Save button (Attempt 1)
    fireEvent.click(screen.getByTestId('btn-save-assistant'));
    await waitFor(() => expect(mockMessage.error).toHaveBeenCalledTimes(1));

    // New ID locked in edit mode, catalog object is null because refresh failed, YET real Save button MUST stay enabled!
    expect(createAssistantMock).toHaveBeenCalledTimes(1);
    expect(latestHandle.editor.isCreating).toBe(false);
    expect(latestHandle.activeAssistant).toBeNull();
    expect(latestHandle.editor.isEditorReady).toBe(true);
    expect(screen.getByTestId('btn-save-assistant')).not.toBeDisabled();

    // Click real Save button (Attempt 2 retry) -> reuses created-flaky-id, NEVER calls create() again
    fireEvent.click(screen.getByTestId('btn-save-assistant'));
    await waitFor(() => expect(screen.queryByTestId('assistant-editor-page')).toBeNull());
    expect(createAssistantMock).toHaveBeenCalledTimes(1);
    expect(updateAssistantMock).toHaveBeenCalledWith(expect.objectContaining({ id: 'created-flaky-id' }));
    expect(updateDriverProfileMock).toHaveBeenLastCalledWith({
      id: 'created-flaky-id',
      driverId: 'antigravity',
      ruleContent: 'AGY flaky rule',
      defaultModelMode: 'auto',
      defaultModelValue: null,
    });
    unmount();

    // 2) DUPLICATE flow: create succeeds -> driver write fails -> catalog refresh fails -> real Save button still clickable
    vi.clearAllMocks();
    const duplicatedAssistantItem: AssistantListItem = {
      ...builtinAssistant,
      id: 'duplicated-flaky-id',
      name: '团队规划大师 (Copy)',
      source: 'user',
      deletable: true,
    };
    listAssistantsMock
      .mockResolvedValueOnce([builtinAssistant])
      .mockRejectedValueOnce(new Error('catalog refresh failed during duplicate'))
      .mockResolvedValueOnce([builtinAssistant, duplicatedAssistantItem]);
    getAssistantMock.mockResolvedValue(baseDetail);
    listAvailableSkillsMock.mockResolvedValue([]);
    mcpListServersMock.mockResolvedValue([]);
    getClientBusinessSettingMock.mockResolvedValue([]);
    writeAssistantRuleMock.mockResolvedValue(true);
    getDriverProfilesMock.mockResolvedValue({
      assistantId: 'builtin-leader',
      defaultDriver: 'codex',
      profiles: {
        codex: {
          driverId: 'codex',
          hasCustomRule: true,
          ruleContent: 'Codex specific rules',
          defaultModelMode: 'fixed',
          defaultModelValue: 'gpt-6.2-astra',
          updatedAt: 100,
        },
      },
    });
    createAssistantMock.mockResolvedValueOnce({ id: 'duplicated-flaky-id' });
    updateAssistantMock.mockResolvedValue({ id: 'duplicated-flaky-id' });
    updateDriverProfileMock.mockRejectedValueOnce(new Error('duplicate driver write error')).mockResolvedValueOnce({
      driverId: 'codex',
      hasCustomRule: true,
      ruleContent: 'Codex specific rules',
      defaultModelMode: 'fixed',
      defaultModelValue: 'gpt-6.2-astra',
      updatedAt: 200,
    });

    const dupRender = render(
      <MemoryRouter>
        <ConfigProvider>
          <RealAssistantEditorHarness
            message={mockMessage}
            onHandle={(handle) => {
              latestHandle = handle;
            }}
          />
        </ConfigProvider>
      </MemoryRouter>
    );

    await waitFor(() => expect(listAssistantsMock).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByTestId('harness-open-duplicate'));
    await waitFor(() => expect(screen.getByTestId('btn-save-assistant')).not.toBeDisabled());

    fireEvent.click(screen.getByTestId('btn-save-assistant'));
    await waitFor(() => expect(mockMessage.error).toHaveBeenCalledTimes(1));
    expect(createAssistantMock).toHaveBeenCalledTimes(1);
    expect(latestHandle.activeAssistant).toBeNull();
    expect(screen.getByTestId('btn-save-assistant')).not.toBeDisabled();

    fireEvent.click(screen.getByTestId('btn-save-assistant'));
    await waitFor(() => expect(screen.queryByTestId('assistant-editor-page')).toBeNull());
    expect(createAssistantMock).toHaveBeenCalledTimes(1);
    expect(updateAssistantMock).toHaveBeenCalledWith(expect.objectContaining({ id: 'duplicated-flaky-id' }));
    dupRender.unmount();

    // 3) EXISTING-EDIT load-failure protection MUST remain intact (Save button stays disabled)
    vi.clearAllMocks();
    listAssistantsMock.mockResolvedValue([builtinAssistant]);
    getAssistantMock.mockResolvedValue(baseDetail);
    listAvailableSkillsMock.mockResolvedValue([]);
    mcpListServersMock.mockResolvedValue([]);
    getClientBusinessSettingMock.mockResolvedValue([]);
    getDriverProfilesMock.mockRejectedValueOnce(new Error('catalog load failed'));

    render(
      <MemoryRouter>
        <ConfigProvider>
          <RealAssistantEditorHarness message={mockMessage} />
        </ConfigProvider>
      </MemoryRouter>
    );

    await waitFor(() => expect(listAssistantsMock).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByTestId('harness-open-edit'));
    await screen.findByTestId('assistant-editor-load-error');
    const disabledSaveButton = screen.getByTestId('btn-save-assistant');
    expect(disabledSaveButton).toBeDisabled();
    fireEvent.click(disabledSaveButton);
    expect(updateAssistantMock).not.toHaveBeenCalled();
    consoleErrorSpy.mockRestore();
  });

  it('[R2-F] preserves the team-rules sync hint across partial-failure retries and resets it for subsequent model-only saves', async () => {
    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    let latestHandle!: RealHarnessHandle;

    updateDriverProfileMock
      // Attempt 1: codex rule change succeeds, antigravity model-only change fails
      .mockResolvedValueOnce({
        driverId: 'codex',
        hasCustomRule: true,
        ruleContent: 'Codex updated rules for team',
        defaultModelMode: 'fixed',
        defaultModelValue: 'gpt-6.2-astra',
        updatedAt: 200,
      })
      .mockRejectedValueOnce(new Error('antigravity model write failed'))
      // Attempt 2 (retry): only antigravity model-only change runs and succeeds
      .mockResolvedValueOnce({
        driverId: 'antigravity',
        hasCustomRule: false,
        ruleContent: null,
        defaultModelMode: 'fixed',
        defaultModelValue: 'gemini-4-neon',
        updatedAt: 201,
      })
      // Session 2 (pure model-only edit, no rule change at all)
      .mockResolvedValueOnce({
        driverId: 'codex',
        hasCustomRule: true,
        ruleContent: 'Codex specific rules',
        defaultModelMode: 'fixed',
        defaultModelValue: 'gpt-5.4-codex',
        updatedAt: 300,
      });

    render(
      <MemoryRouter>
        <ConfigProvider>
          <RealAssistantEditorHarness
            message={mockMessage}
            onHandle={(handle) => {
              latestHandle = handle;
            }}
          />
        </ConfigProvider>
      </MemoryRouter>
    );

    await waitFor(() => expect(listAssistantsMock).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByTestId('harness-open-edit'));
    await waitFor(() => expect(screen.getByTestId('btn-save-assistant')).not.toBeDisabled());

    // Change Codex rule AND change Antigravity model only (no rule change on Antigravity)
    fireEvent.change(screen.getByTestId('driver-profile-rule-input-codex'), {
      target: { value: 'Codex updated rules for team' },
    });
    act(() => {
      latestHandle.editor.setDriverProfileModelMode('antigravity', 'fixed');
      latestHandle.editor.setDriverProfileModelValue('antigravity', 'gemini-4-neon');
    });

    // Save #1: Codex rule succeeds, Antigravity model fails
    fireEvent.click(screen.getByTestId('btn-save-assistant'));
    await waitFor(() => expect(mockMessage.error).toHaveBeenCalledTimes(1));
    expect(screen.getByTestId('assistant-editor-page')).toBeInTheDocument();

    // Save #2 (retry): only Antigravity model remains -> MUST still show team-rules sync hint!
    fireEvent.click(screen.getByTestId('btn-save-assistant'));
    await waitFor(() => expect(screen.queryByTestId('assistant-editor-page')).toBeNull());
    expect(mockMessage.success).toHaveBeenLastCalledWith(
      'Saved. You can apply the latest rules in existing teams with one click.'
    );

    // Next edit session: pure model-only change (NO rule change at all) -> MUST show normal 'Saved successfully'
    mockMessage.success.mockClear();
    fireEvent.click(screen.getByTestId('harness-open-edit'));
    await waitFor(() => expect(screen.getByTestId('btn-save-assistant')).not.toBeDisabled());
    act(() => {
      latestHandle.editor.setDriverProfileModelValue('codex', 'gpt-5.4-codex');
    });
    fireEvent.click(screen.getByTestId('btn-save-assistant'));
    await waitFor(() => expect(screen.queryByTestId('assistant-editor-page')).toBeNull());
    expect(mockMessage.success).toHaveBeenLastCalledWith('Saved successfully');
    consoleErrorSpy.mockRestore();
  });
});
