/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 *
 * Unit tests for renderer/hooks/assistant/useAssistantEditor.ts (A2 in N4a).
 * Tests useAssistantEditor hook: core form state management and save/create/delete flows.
 */

import { describe, it, expect, beforeEach, vi } from 'vitest';
import { renderHook, act, waitFor } from '@testing-library/react';

const { getClientBusinessSettingMock, mcpListServersMock, skillGovOverviewMock, skillGovApplyMock } = vi.hoisted(
  () => ({
    getClientBusinessSettingMock: vi.fn(),
    mcpListServersMock: vi.fn(),
    skillGovOverviewMock: vi.fn(),
    skillGovApplyMock: vi.fn(),
  })
);

// Mock @/common
vi.mock('@/common', () => ({
  ipcBridge: {
    assistants: {
      get: { invoke: vi.fn() },
      create: { invoke: vi.fn() },
      update: { invoke: vi.fn() },
      delete: { invoke: vi.fn() },
      setState: { invoke: vi.fn() },
    },
    mcpService: {
      listServers: { invoke: mcpListServersMock },
    },
    skillGovernance: {
      overview: { invoke: skillGovOverviewMock },
      apply: { invoke: skillGovApplyMock },
    },
    fs: {
      readAssistantRule: { invoke: vi.fn() },
      listAvailableSkills: { invoke: vi.fn() },
      writeAssistantRule: { invoke: vi.fn() },
      deleteAssistantRule: { invoke: vi.fn() },
      importSkills: { invoke: vi.fn() },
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

// Mock react-i18next
vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (k: string) => k,
    i18n: { language: 'en' },
  }),
}));

vi.mock('swr', () => ({
  mutate: vi.fn(),
}));

import { useAssistantEditor } from '@/renderer/hooks/assistant/useAssistantEditor';
import { ipcBridge } from '@/common';
import type { AssistantListItem } from '@/renderer/pages/settings/AssistantSettings/types';
import { mutate as swrMutate } from 'swr';

describe('useAssistantEditor', () => {
  const mockAssistantDetail = {
    id: 'a1',
    source: 'user',
    profile: {
      name: 'TestAssistant',
      name_i18n: {},
      description: 'Test desc',
      description_i18n: {},
      avatar: '🤖',
    },
    state: {
      enabled: true,
      sort_order: 1,
    },
    engine: {
      agent_id: 'agent-claude',
      agent: { type: 'acp', source: 'builtin', acp_backend: 'claude' },
    },
    rules: {
      content: 'Rule content',
      storage_mode: 'user_file',
    },
    prompts: {
      recommended: ['Prompt one', 'Prompt two'],
      recommended_i18n: {},
    },
    defaults: {
      model: { mode: 'fixed', value: 'gemini-2.5-pro' },
      permission: { mode: 'fixed', value: 'acceptEdits' },
      thought_level: { mode: 'fixed', value: 'high' },
      skills: { mode: 'auto', value: ['skill-one'] },
      mcps: { mode: 'fixed', value: ['mcp-a'] },
    },
    capabilities: {
      default_skill_ids: ['skill-one'],
      custom_skill_names: [],
      default_disabled_builtin_skill_ids: [],
    },
    preferences: {
      last_model_id: undefined,
      last_permission_value: undefined,
      last_thought_level_value: undefined,
      last_skill_ids: [],
      last_disabled_builtin_skill_ids: [],
      last_mcp_ids: [],
    },
  } as const;

  const mockMessage = {
    success: vi.fn(),
    error: vi.fn(),
    warning: vi.fn(),
    info: vi.fn(),
  } as any;

  const defaultParams = {
    localeKey: 'en',
    activeAssistant: null,
    setActiveAssistantId: vi.fn(),
    loadAssistants: vi.fn(),
    assistants: [] as AssistantListItem[],
    assistantOrder: [] as string[],
    setAssistantOrder: vi.fn(async () => {}),
    message: mockMessage,
  };

  beforeEach(() => {
    vi.clearAllMocks();
    (ipcBridge.assistants.get.invoke as any).mockResolvedValue(mockAssistantDetail);
    (ipcBridge.fs.listAvailableSkills.invoke as any).mockResolvedValue([]);
    getClientBusinessSettingMock.mockResolvedValue([]);
    mcpListServersMock.mockResolvedValue([
      {
        id: 'mcp-a',
        name: 'Server A',
        enabled: true,
        transport: { type: 'stdio', command: 'server-a', args: [] },
        created_at: 1,
        updated_at: 1,
        original_json: '{}',
        builtin: false,
      },
    ]);
    (ipcBridge.fs.writeAssistantRule.invoke as any).mockResolvedValue(true);
    (ipcBridge.fs.deleteAssistantRule.invoke as any).mockResolvedValue(true);
    (ipcBridge.fs.importSkills.invoke as any).mockResolvedValue(true);
    skillGovOverviewMock.mockResolvedValue(null);
    skillGovApplyMock.mockResolvedValue({ revision: 2 });
  });

  it('initializes with default state (no active assistant)', () => {
    const { result } = renderHook(() => useAssistantEditor(defaultParams));

    expect(result.current.editVisible).toBe(false);
    expect(result.current.editName).toBe('');
    expect(result.current.isCreating).toBe(false);
    expect(result.current.defaultModelMode).toBe('auto');
    expect(result.current.defaultPermissionMode).toBe('auto');
    expect((result.current as any).defaultThoughtLevelMode).toBe('auto');
    expect(result.current.defaultSkillsMode).toBe('auto');
    expect(result.current.defaultMcpMode).toBe('auto');
  });

  it('handles handleEdit to populate form from active assistant', async () => {
    const assistant: AssistantListItem = {
      id: 'a1',
      name: 'TestAssistant',
      description: 'Test desc',
      avatar: '🤖',
      agent_id: 'agent-claude',
      agent: { type: 'acp', source: 'builtin', acp_backend: 'claude' },
      sort_order: 1,
      source: 'user',
      enabled: true,
    };

    const { result } = renderHook(() => useAssistantEditor(defaultParams));

    await act(async () => {
      await result.current.handleEdit(assistant);
    });

    await waitFor(() => expect(result.current.editVisible).toBe(true));

    expect(result.current.editName).toBe('TestAssistant');
    expect(result.current.editDescription).toBe('Test desc');
    expect(result.current.editAvatar).toBe('🤖');
    expect(result.current.editAgent).toBe('agent-claude');
    expect(result.current.editRecommendedPromptsText).toBe('Prompt one\nPrompt two');
    expect(result.current.defaultModelMode).toBe('fixed');
    expect(result.current.defaultModelValue).toBe('gemini-2.5-pro');
    expect(result.current.defaultPermissionMode).toBe('fixed');
    expect(result.current.defaultPermissionValue).toBe('acceptEdits');
    expect((result.current as any).defaultThoughtLevelMode).toBe('fixed');
    expect((result.current as any).defaultThoughtLevelValue).toBe('high');
    expect(result.current.defaultSkillsMode).toBe('auto');
    expect(result.current.defaultMcpMode).toBe('fixed');
    expect(result.current.selectedMcpIds).toEqual(['mcp-a']);
    expect(result.current.isCreating).toBe(false);
  });

  it('refreshes builtin localized detail when locale changes while editing', async () => {
    const builtinAssistant: AssistantListItem = {
      id: 'builtin-1',
      name: 'Academic Paper',
      name_i18n: { 'en-US': 'Academic Paper', 'zh-CN': '学术论文助手' },
      description: 'English description',
      description_i18n: { 'en-US': 'English description', 'zh-CN': '中文描述' },
      avatar: '📚',
      agent_id: 'agent-claude',
      agent: { type: 'acp', source: 'builtin', acp_backend: 'claude' },
      sort_order: 1,
      source: 'builtin',
      enabled: true,
    };

    (ipcBridge.assistants.get.invoke as any).mockImplementation(({ locale }: { locale: string }) =>
      Promise.resolve({
        ...mockAssistantDetail,
        id: 'builtin-1',
        source: 'builtin',
        profile:
          locale === 'zh-CN'
            ? {
                name: '学术论文助手',
                name_i18n: { 'en-US': 'Academic Paper', 'zh-CN': '学术论文助手' },
                description: '中文描述',
                description_i18n: { 'en-US': 'English description', 'zh-CN': '中文描述' },
                avatar: '📚',
              }
            : {
                name: 'Academic Paper',
                name_i18n: { 'en-US': 'Academic Paper', 'zh-CN': '学术论文助手' },
                description: 'English description',
                description_i18n: { 'en-US': 'English description', 'zh-CN': '中文描述' },
                avatar: '📚',
              },
        rules: {
          content: locale === 'zh-CN' ? '中文规则' : 'English rules',
          storage_mode: 'builtin_asset',
        },
        prompts: {
          recommended: ['English prompt'],
          recommended_i18n: {
            'en-US': ['English prompt'],
            'zh-CN': ['中文提示词'],
          },
        },
      })
    );

    const { result, rerender } = renderHook(
      ({ localeKey, activeAssistant }) =>
        useAssistantEditor({
          ...defaultParams,
          localeKey,
          activeAssistant,
        }),
      {
        initialProps: { localeKey: 'en-US', activeAssistant: builtinAssistant },
      }
    );

    await act(async () => {
      await result.current.handleEdit(builtinAssistant);
    });

    await waitFor(() => expect(result.current.editName).toBe('Academic Paper'));
    expect(result.current.editDescription).toBe('English description');
    expect(result.current.editContext).toBe('English rules');
    expect(result.current.editRecommendedPromptsText).toBe('English prompt');

    rerender({ localeKey: 'zh-CN', activeAssistant: builtinAssistant });

    await waitFor(() => expect(result.current.editName).toBe('学术论文助手'));
    expect(result.current.editDescription).toBe('中文描述');
    expect(result.current.editContext).toBe('中文规则');
    expect(result.current.editRecommendedPromptsText).toBe('中文提示词');
  });

  it('uses localized builtin profile fields when opening the editor', async () => {
    const builtinAssistant: AssistantListItem = {
      id: 'builtin-2',
      name: 'English Dashboard',
      name_i18n: { 'en-US': 'English Dashboard', 'zh-CN': '仪表板助手' },
      description: 'English description',
      description_i18n: { 'en-US': 'English description', 'zh-CN': '中文描述' },
      avatar: '📊',
      agent_id: 'agent-claude',
      agent: { type: 'acp', source: 'builtin', acp_backend: 'claude' },
      sort_order: 1,
      source: 'builtin',
      enabled: true,
    };

    (ipcBridge.assistants.get.invoke as any).mockResolvedValue({
      ...mockAssistantDetail,
      id: 'builtin-2',
      source: 'builtin',
      profile: {
        name: 'English Dashboard',
        name_i18n: { 'en-US': 'English Dashboard', 'zh-CN': '仪表板助手' },
        description: 'English description',
        description_i18n: { 'en-US': 'English description', 'zh-CN': '中文描述' },
        avatar: '📊',
      },
    });

    const { result } = renderHook(() =>
      useAssistantEditor({
        ...defaultParams,
        localeKey: 'zh-CN',
      })
    );

    await act(async () => {
      await result.current.handleEdit(builtinAssistant);
    });

    await waitFor(() => expect(result.current.editName).toBe('仪表板助手'));
    expect(result.current.editDescription).toBe('中文描述');
  });

  it('calls handleCreate and initializes empty form', async () => {
    const { result } = renderHook(() => useAssistantEditor(defaultParams));

    await act(async () => {
      await result.current.handleCreate();
    });

    expect(result.current.isCreating).toBe(true);
    expect(result.current.editVisible).toBe(true);
    expect(result.current.editName).toBe('');
    expect(result.current.editDescription).toBe('');
    expect(result.current.defaultModelMode).toBe('auto');
    expect(result.current.defaultPermissionMode).toBe('auto');
    expect((result.current as any).defaultThoughtLevelMode).toBe('auto');
    expect(result.current.defaultSkillsMode).toBe('auto');
    expect(result.current.defaultMcpMode).toBe('auto');
  });

  it('calls handleSave for creating new assistant', async () => {
    (ipcBridge.assistants.create.invoke as any).mockResolvedValue({ id: 'new-id' });

    const loadAssistantsMock = vi.fn();
    const setActiveAssistantIdMock = vi.fn();

    const { result } = renderHook(() =>
      useAssistantEditor({
        ...defaultParams,
        loadAssistants: loadAssistantsMock,
        setActiveAssistantId: setActiveAssistantIdMock,
      })
    );

    act(() => {
      result.current.handleCreate();
      result.current.setEditName('NewAssistant');
      result.current.setEditRecommendedPromptsText('Prompt A\n\nPrompt B');
      result.current.setDefaultModelMode('fixed');
      result.current.setDefaultModelValue('gpt-4.1');
      result.current.setDefaultPermissionMode('fixed');
      result.current.setDefaultPermissionValue('plan');
      (result.current as any).setDefaultThoughtLevelMode('fixed');
      (result.current as any).setDefaultThoughtLevelValue('high');
      result.current.setDefaultSkillsMode('auto');
      result.current.setSelectedSkills(['skill-one']);
      result.current.setDefaultMcpMode('fixed');
      result.current.setSelectedMcpIds(['mcp-a']);
    });

    await act(async () => {
      await result.current.handleSave();
    });

    await waitFor(() => expect(ipcBridge.assistants.create.invoke).toHaveBeenCalled());
    expect(ipcBridge.assistants.create.invoke).toHaveBeenCalledWith(
      expect.objectContaining({
        recommended_prompts: ['Prompt A', 'Prompt B'],
        defaults: {
          model: { mode: 'fixed', value: 'gpt-4.1' },
          permission: { mode: 'fixed', value: 'plan' },
          thought_level: { mode: 'fixed', value: 'high' },
          skills: { mode: 'auto', value: ['skill-one'] },
          mcps: { mode: 'fixed', value: ['mcp-a'] },
        },
      })
    );
    expect(mockMessage.success).toHaveBeenCalled();
    expect(loadAssistantsMock).toHaveBeenCalled();
    expect(setActiveAssistantIdMock).toHaveBeenCalledWith('new-id');
    expect(swrMutate).toHaveBeenCalledWith('assistants.list');
    expect(result.current.editVisible).toBe(false);
  });

  it('calls handleSave for updating existing assistant', async () => {
    const assistant: AssistantListItem = {
      id: 'a1',
      name: 'Existing',
      sort_order: 1,
      source: 'user',
      enabled: true,
    };

    (ipcBridge.assistants.update.invoke as any).mockResolvedValue({ id: 'a1' });

    const loadAssistantsMock = vi.fn();

    const { result } = renderHook(() =>
      useAssistantEditor({
        ...defaultParams,
        loadAssistants: loadAssistantsMock,
        activeAssistant: assistant,
      })
    );

    await act(async () => {
      await result.current.handleEdit(assistant);
    });

    act(() => {
      result.current.setEditName('UpdatedName');
    });

    await act(async () => {
      await result.current.handleSave();
    });

    await waitFor(() => expect(ipcBridge.assistants.update.invoke).toHaveBeenCalled());
    expect(mockMessage.success).toHaveBeenCalled();
    expect(loadAssistantsMock).toHaveBeenCalled();
    expect(swrMutate).toHaveBeenCalledWith('assistants.list');
    expect(swrMutate).toHaveBeenCalledWith('guid.assistant.detail.a1.en');
  });

  it('clears model and permission defaults when the main agent changes', async () => {
    const assistant: AssistantListItem = {
      id: 'a1',
      name: 'TestAssistant',
      description: 'Test desc',
      avatar: '🤖',
      agent_id: 'agent-claude',
      agent: { type: 'acp', source: 'builtin', acp_backend: 'claude' },
      sort_order: 1,
      source: 'user',
      enabled: true,
    };

    const { result } = renderHook(() => useAssistantEditor(defaultParams));

    await act(async () => {
      await result.current.handleEdit(assistant);
    });

    expect(result.current.defaultModelMode).toBe('fixed');
    expect(result.current.defaultModelValue).toBe('gemini-2.5-pro');
    expect(result.current.defaultPermissionMode).toBe('fixed');
    expect(result.current.defaultPermissionValue).toBe('acceptEdits');
    expect((result.current as any).defaultThoughtLevelMode).toBe('fixed');
    expect((result.current as any).defaultThoughtLevelValue).toBe('high');

    act(() => {
      result.current.setEditAgent('agent-gemini');
    });

    expect(result.current.editAgent).toBe('agent-gemini');
    expect(result.current.defaultModelMode).toBe('auto');
    expect(result.current.defaultModelValue).toBe('');
    expect(result.current.defaultPermissionMode).toBe('auto');
    expect(result.current.defaultPermissionValue).toBe('');
    expect((result.current as any).defaultThoughtLevelMode).toBe('auto');
    expect((result.current as any).defaultThoughtLevelValue).toBe('');
  });

  it('allows builtin assistants to persist main agent plus default model, permission, skills, and MCP', async () => {
    const builtinDetail = {
      ...mockAssistantDetail,
      source: 'builtin',
      prompts: {
        recommended: ['Builtin prompt'],
        recommended_i18n: {},
      },
      defaults: {
        model: { mode: 'auto' as const, value: undefined },
        permission: { mode: 'auto' as const, value: undefined },
        thought_level: { mode: 'auto' as const, value: undefined },
        skills: { mode: 'fixed' as const, value: ['skill-one'] },
        mcps: { mode: 'auto' as const, value: [] },
      },
      capabilities: {
        default_skill_ids: ['skill-one'],
        custom_skill_names: ['custom-one'],
        default_disabled_builtin_skill_ids: ['auto-skill-1'],
      },
    };
    (ipcBridge.assistants.get.invoke as any).mockResolvedValue(builtinDetail);
    (ipcBridge.assistants.update.invoke as any).mockResolvedValue({ id: 'builtin-1' });

    const assistant: AssistantListItem = {
      id: 'builtin-1',
      name: 'Builtin',
      sort_order: 1,
      source: 'builtin',
      enabled: true,
      agent_id: 'agent-claude',
      agent: { type: 'acp', source: 'builtin', acp_backend: 'claude' },
    };

    const { result } = renderHook(() =>
      useAssistantEditor({
        ...defaultParams,
        activeAssistant: assistant,
      })
    );

    await act(async () => {
      await result.current.handleEdit(assistant);
    });

    expect(result.current.customSkills).toEqual(['custom-one']);
    expect(result.current.disabledBuiltinSkills).toEqual(['auto-skill-1']);

    act(() => {
      result.current.setEditAgent('agent-gemini');
      result.current.setDefaultModelMode('fixed');
      result.current.setDefaultModelValue('gemini-2.5-pro');
      result.current.setDefaultPermissionMode('fixed');
      result.current.setDefaultPermissionValue('default');
      (result.current as any).setDefaultThoughtLevelMode('fixed');
      (result.current as any).setDefaultThoughtLevelValue('high');
      result.current.setEditRecommendedPromptsText('Should not be sent');
      result.current.setDefaultSkillsMode('fixed');
      result.current.setSelectedSkills(['skill-two']);
      result.current.setDisabledBuiltinSkills([]);
      result.current.setDefaultMcpMode('fixed');
      result.current.setSelectedMcpIds(['mcp-b']);
    });

    await act(async () => {
      await result.current.handleSave();
    });

    expect(ipcBridge.assistants.update.invoke).toHaveBeenCalledWith({
      id: 'builtin-1',
      agent_id: 'agent-gemini',
      enabled_skills: ['skill-two'],
      custom_skill_names: ['custom-one'],
      disabled_builtin_skills: [],
      defaults: {
        model: { mode: 'fixed', value: 'gemini-2.5-pro' },
        permission: { mode: 'fixed', value: 'default' },
        thought_level: { mode: 'fixed', value: 'high' },
        skills: { mode: 'fixed', value: ['skill-two'] },
        mcps: { mode: 'fixed', value: ['mcp-b'] },
      },
    });
    expect(ipcBridge.fs.writeAssistantRule.invoke).not.toHaveBeenCalled();
  });

  it('submits empty disabled_builtin_skills array when clearing previously disabled auto-injected skills on generated and user assistants', async () => {
    for (const source of ['generated', 'user'] as const) {
      vi.clearAllMocks();
      const detail = {
        ...mockAssistantDetail,
        id: `${source}-1`,
        source,
        defaults: {
          ...mockAssistantDetail.defaults,
          skills: { mode: 'fixed' as const, value: ['custom-a'] },
          mcps: { mode: 'fixed' as const, value: ['mcp-a'] },
        },
        capabilities: {
          default_skill_ids: ['custom-a'],
          custom_skill_names: ['custom-a'],
          default_disabled_builtin_skill_ids: ['auto-1'],
        },
      };
      (ipcBridge.assistants.get.invoke as any).mockResolvedValue(detail);
      (ipcBridge.assistants.update.invoke as any).mockResolvedValue({ id: `${source}-1` });

      const assistant: AssistantListItem = {
        id: `${source}-1`,
        name: 'Test',
        sort_order: 1,
        source,
        enabled: true,
        agent_id: 'agent-claude',
        agent: { type: 'acp', source: 'builtin', acp_backend: 'claude' },
      };

      const { result } = renderHook(() =>
        useAssistantEditor({
          ...defaultParams,
          activeAssistant: assistant,
        })
      );

      await act(async () => {
        await result.current.handleEdit(assistant);
      });

      expect(result.current.disabledBuiltinSkills).toEqual(['auto-1']);

      act(() => {
        result.current.setDisabledBuiltinSkills([]);
      });

      await act(async () => {
        await result.current.handleSave();
      });

      expect(ipcBridge.assistants.update.invoke).toHaveBeenCalledWith(
        expect.objectContaining({
          id: `${source}-1`,
          disabled_builtin_skills: [],
        })
      );
    }
  });

  it('explicitly sends disabled_builtin_skills: [] after switching from exclude-builtin back to select-all and saving', async () => {
    for (const source of ['builtin', 'generated', 'user'] as const) {
      vi.clearAllMocks();
      const detail = {
        ...mockAssistantDetail,
        id: `toggle-${source}`,
        source,
        defaults: {
          ...mockAssistantDetail.defaults,
          skills: { mode: 'auto' as const, value: [] },
          mcps: { mode: 'auto' as const, value: [] },
        },
        capabilities: {
          default_skill_ids: [],
          custom_skill_names: ['custom-a'],
          default_disabled_builtin_skill_ids: [],
        },
      };
      (ipcBridge.assistants.get.invoke as any).mockResolvedValue(detail);
      (ipcBridge.assistants.update.invoke as any).mockResolvedValue({ id: `toggle-${source}` });

      const assistant: AssistantListItem = {
        id: `toggle-${source}`,
        name: 'Toggle Assistant',
        sort_order: 1,
        source,
        enabled: true,
        agent_id: 'agent-claude',
        agent: { type: 'acp', source: 'builtin', acp_backend: 'claude' },
      };

      const { result } = renderHook(() =>
        useAssistantEditor({
          ...defaultParams,
          activeAssistant: assistant,
        })
      );

      await act(async () => {
        await result.current.handleEdit(assistant);
      });

      // Step 1: Select all excluding built-in skills
      act(() => {
        result.current.setDefaultSkillsMode('fixed');
        result.current.setSelectedSkills(['custom-a']);
        result.current.setDisabledBuiltinSkills(['auto-builtin-1']);
      });

      await act(async () => {
        await result.current.handleSave();
      });

      expect(ipcBridge.assistants.update.invoke).toHaveBeenLastCalledWith(
        expect.objectContaining({
          id: `toggle-${source}`,
          enabled_skills: ['custom-a'],
          disabled_builtin_skills: ['auto-builtin-1'],
        })
      );

      // Step 2: Switch back to Select all -> disabled_builtin_skills MUST be explicitly []
      act(() => {
        result.current.setDefaultSkillsMode('fixed');
        result.current.setSelectedSkills(['custom-a', 'opt-builtin-1']);
        result.current.setDisabledBuiltinSkills([]);
      });

      await act(async () => {
        await result.current.handleSave();
      });

      const lastPayload = (ipcBridge.assistants.update.invoke as any).mock.calls.at(-1)[0];
      expect(Object.prototype.hasOwnProperty.call(lastPayload, 'disabled_builtin_skills')).toBe(true);
      expect(lastPayload.disabled_builtin_skills).toEqual([]);
      expect(lastPayload.enabled_skills).toEqual(['custom-a', 'opt-builtin-1']);
    }
  });

  it('loads builtin auto defaults when no fixed values are configured', async () => {
    const builtinDetail = {
      ...mockAssistantDetail,
      source: 'builtin',
      defaults: {
        model: { mode: 'auto' as const, value: undefined },
        permission: { mode: 'auto' as const, value: undefined },
        thought_level: { mode: 'auto' as const, value: undefined },
        skills: { mode: 'fixed' as const, value: ['skill-one'] },
        mcps: { mode: 'auto' as const, value: [] },
      },
    };
    (ipcBridge.assistants.get.invoke as any).mockResolvedValue(builtinDetail);

    const assistant: AssistantListItem = {
      id: 'builtin-1',
      name: 'Builtin',
      sort_order: 1,
      source: 'builtin',
      enabled: true,
      agent_id: 'agent-claude',
      agent: { type: 'acp', source: 'builtin', acp_backend: 'claude' },
    };

    const { result } = renderHook(() =>
      useAssistantEditor({
        ...defaultParams,
        activeAssistant: assistant,
      })
    );

    await act(async () => {
      await result.current.handleEdit(assistant);
    });

    expect(result.current.defaultModelMode).toBe('auto');
    expect(result.current.defaultModelValue).toBe('');
    expect(result.current.defaultPermissionMode).toBe('auto');
    expect(result.current.defaultPermissionValue).toBe('');
    expect((result.current as any).defaultThoughtLevelMode).toBe('auto');
    expect((result.current as any).defaultThoughtLevelValue).toBe('');
    expect(result.current.defaultMcpMode).toBe('auto');
    expect(result.current.selectedMcpIds).toEqual([]);
  });

  it('optimistically updates and revalidates the shared assistant list when toggling enabled', async () => {
    const assistant: AssistantListItem = {
      id: 'builtin-1',
      name: 'Builtin',
      sort_order: 1,
      source: 'builtin',
      enabled: true,
    };
    (ipcBridge.assistants.setState.invoke as any).mockResolvedValue(undefined);

    const loadAssistantsMock = vi.fn();
    const { result } = renderHook(() =>
      useAssistantEditor({
        ...defaultParams,
        loadAssistants: loadAssistantsMock,
      })
    );

    await act(async () => {
      await result.current.handleToggleEnabled(assistant, false);
    });

    expect(swrMutate).toHaveBeenNthCalledWith(1, 'assistants.list', expect.any(Function), { revalidate: false });
    expect(ipcBridge.assistants.setState.invoke).toHaveBeenCalledWith({ id: 'builtin-1', enabled: false });
    expect(loadAssistantsMock).toHaveBeenCalled();
    expect(swrMutate).toHaveBeenCalledWith('guid.assistant.detail.builtin-1.en');
  });

  it('appends a re-enabled assistant to the shared enabled order', async () => {
    const cli = {
      id: 'cli',
      name: 'CLI',
      sort_order: 1,
      source: 'generated',
      enabled: true,
    } as AssistantListItem;
    const custom = {
      id: 'custom',
      name: 'Custom',
      sort_order: 2,
      source: 'user',
      enabled: true,
    } as AssistantListItem;
    const official = {
      id: 'official',
      name: 'Official',
      sort_order: 3,
      source: 'builtin',
      enabled: false,
    } as AssistantListItem;
    const setAssistantOrder = vi.fn(async () => {});
    (ipcBridge.assistants.setState.invoke as any).mockResolvedValue(undefined);

    const { result } = renderHook(() =>
      useAssistantEditor({
        ...defaultParams,
        assistants: [cli, custom, official],
        assistantOrder: ['custom', 'cli'],
        setAssistantOrder,
      })
    );

    await act(async () => {
      await result.current.handleToggleEnabled(official, true);
    });

    expect(setAssistantOrder).toHaveBeenCalledWith(['custom', 'cli', 'official']);
    expect(ipcBridge.assistants.setState.invoke).toHaveBeenCalledWith({ id: 'official', enabled: true });
  });

  it('revalidates the shared assistant list if toggle enabled fails', async () => {
    const assistant: AssistantListItem = {
      id: 'builtin-1',
      name: 'Builtin',
      sort_order: 1,
      source: 'builtin',
      enabled: true,
    };
    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    (ipcBridge.assistants.setState.invoke as any).mockRejectedValue(new Error('toggle failed'));

    const { result } = renderHook(() => useAssistantEditor(defaultParams));

    await act(async () => {
      await result.current.handleToggleEnabled(assistant, false);
    });

    expect(consoleErrorSpy).toHaveBeenCalled();
    expect(mockMessage.error).toHaveBeenCalled();
    expect(swrMutate).toHaveBeenNthCalledWith(1, 'assistants.list', expect.any(Function), { revalidate: false });

    consoleErrorSpy.mockRestore();
  });

  it('logs error when save fails', async () => {
    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    (ipcBridge.assistants.create.invoke as any).mockRejectedValue(new Error('Backend error'));

    const { result } = renderHook(() => useAssistantEditor(defaultParams));

    act(() => {
      result.current.handleCreate();
      result.current.setEditName('NewAssistant');
    });

    await act(async () => {
      await result.current.handleSave();
    });

    await waitFor(() => expect(consoleErrorSpy).toHaveBeenCalled());
    expect(mockMessage.error).toHaveBeenCalled();

    consoleErrorSpy.mockRestore();
  });

  it('shows backend skill import failure detail while saving pending skills', async () => {
    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    (ipcBridge.fs.importSkills.invoke as any).mockRejectedValue(
      Object.assign(new Error('wrapped import failure'), {
        name: 'BackendHttpError',
        status: 400,
        code: 'SKILL_IMPORT_FILE_TOO_LARGE',
      })
    );

    const { result } = renderHook(() => useAssistantEditor(defaultParams));

    act(() => {
      result.current.handleCreate();
      result.current.setEditName('NewAssistant');
      result.current.setPendingSkills([{ name: 'huge-skill', path: '/tmp/huge-skill' }]);
    });

    await act(async () => {
      await result.current.handleSave();
    });

    expect(mockMessage.error).toHaveBeenCalledWith('settings.skillsHub.importErrors.SKILL_IMPORT_FILE_TOO_LARGE');
    expect(ipcBridge.assistants.create.invoke).not.toHaveBeenCalled();

    consoleErrorSpy.mockRestore();
  });

  it('blocks saving while assistant detail or catalogs are still loading and unlocks once all resources succeed', async () => {
    const fixedDetail = {
      ...mockAssistantDetail,
      id: 'builtin-fixed',
      source: 'builtin' as const,
      defaults: {
        ...mockAssistantDetail.defaults,
        skills: { mode: 'fixed' as const, value: ['custom-a'] },
        mcps: { mode: 'fixed' as const, value: ['mcp-a'] },
      },
      capabilities: {
        default_skill_ids: ['custom-a'],
        custom_skill_names: ['custom-a'],
        default_disabled_builtin_skill_ids: ['auto-1'],
      },
    };
    let resolveMcp!: (value: unknown[]) => void;
    const pendingMcpPromise = new Promise<unknown[]>((resolve) => {
      resolveMcp = resolve;
    });
    (ipcBridge.assistants.get.invoke as any).mockResolvedValue(fixedDetail);
    mcpListServersMock.mockReturnValueOnce(pendingMcpPromise);
    (ipcBridge.assistants.update.invoke as any).mockResolvedValue({ id: 'builtin-fixed' });

    const assistant: AssistantListItem = {
      id: 'builtin-fixed',
      name: 'Builtin Fixed',
      sort_order: 1,
      source: 'builtin',
      enabled: true,
      agent_id: 'agent-claude',
    };

    const { result } = renderHook(() =>
      useAssistantEditor({
        ...defaultParams,
        activeAssistant: assistant,
      })
    );

    let editPromise!: Promise<void>;
    act(() => {
      editPromise = result.current.handleEdit(assistant);
    });

    // While MCP catalog is still pending, editor must not be ready and handleSave must refuse to overwrite fixed config
    expect(result.current.isLoadingEditorResources).toBe(true);
    expect(result.current.isEditorReady).toBe(false);
    expect(result.current.editorLoadError).toBeNull();

    await act(async () => {
      await result.current.handleSave();
    });

    expect(ipcBridge.assistants.update.invoke).not.toHaveBeenCalled();
    expect(mockMessage.error).toHaveBeenCalled();

    // Resolve catalog -> fixed config hydrates and saving becomes allowed
    await act(async () => {
      resolveMcp([
        {
          id: 'mcp-a',
          name: 'Server A',
          enabled: true,
          transport: { type: 'stdio', command: 'server-a', args: [] },
          created_at: 1,
          updated_at: 1,
          original_json: '{}',
          builtin: false,
        },
      ]);
      await editPromise;
    });

    expect(result.current.isLoadingEditorResources).toBe(false);
    expect(result.current.isEditorReady).toBe(true);
    expect(result.current.readyAssistantId).toBe('builtin-fixed');
    expect(result.current.defaultSkillsMode).toBe('fixed');
    expect(result.current.defaultMcpMode).toBe('fixed');
    expect(result.current.selectedMcpIds).toEqual(['mcp-a']);
    expect(result.current.disabledBuiltinSkills).toEqual(['auto-1']);

    await act(async () => {
      await result.current.handleSave();
    });

    expect(ipcBridge.assistants.update.invoke).toHaveBeenCalledTimes(1);
    expect(ipcBridge.assistants.update.invoke).toHaveBeenCalledWith(
      expect.objectContaining({
        id: 'builtin-fixed',
        disabled_builtin_skills: ['auto-1'],
        defaults: expect.objectContaining({
          skills: { mode: 'fixed', value: ['custom-a'] },
          mcps: { mode: 'fixed', value: ['mcp-a'] },
        }),
      })
    );
  });

  it('blocks saving when detail, skill catalog, user MCP catalog, or builtin MCP catalog rejects so fixed config is never overwritten with auto', async () => {
    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const assistant: AssistantListItem = {
      id: 'a1',
      name: 'Fixed Custom',
      sort_order: 1,
      source: 'user',
      enabled: true,
    };

    const failureCases = [
      {
        label: 'assistant detail',
        setup: () => {
          (ipcBridge.assistants.get.invoke as any).mockRejectedValueOnce(new Error('detail failed'));
        },
      },
      {
        label: 'skills catalog',
        setup: () => {
          (ipcBridge.fs.listAvailableSkills.invoke as any).mockRejectedValueOnce(new Error('skills failed'));
        },
      },
      {
        label: 'user MCP catalog',
        setup: () => {
          mcpListServersMock.mockRejectedValueOnce(new Error('mcp failed'));
        },
      },
      {
        label: 'builtin MCP catalog',
        setup: () => {
          getClientBusinessSettingMock.mockRejectedValueOnce(new Error('builtin mcp failed'));
        },
      },
    ];

    for (const { setup } of failureCases) {
      vi.clearAllMocks();
      (ipcBridge.assistants.get.invoke as any).mockResolvedValue(mockAssistantDetail);
      (ipcBridge.fs.listAvailableSkills.invoke as any).mockResolvedValue([]);
      getClientBusinessSettingMock.mockResolvedValue([]);
      mcpListServersMock.mockResolvedValue([
        {
          id: 'mcp-a',
          name: 'Server A',
          enabled: true,
          transport: { type: 'stdio', command: 'server-a', args: [] },
          created_at: 1,
          updated_at: 1,
          original_json: '{}',
          builtin: false,
        },
      ]);
      setup();

      const { result } = renderHook(() =>
        useAssistantEditor({
          ...defaultParams,
          activeAssistant: assistant,
        })
      );

      await act(async () => {
        await result.current.handleEdit(assistant);
      });

      expect(result.current.isEditorReady).toBe(false);
      expect(result.current.readyAssistantId).toBeNull();
      expect(result.current.editorLoadError).toBeTruthy();

      await act(async () => {
        await result.current.handleSave();
      });

      expect(ipcBridge.assistants.update.invoke).not.toHaveBeenCalled();
      expect(ipcBridge.fs.writeAssistantRule.invoke).not.toHaveBeenCalled();
    }

    consoleErrorSpy.mockRestore();
  });

  it('ignores stale responses from an earlier assistant edit request and prevents cross-assistant save overwrite', async () => {
    let resolveSlowA!: (value: unknown) => void;
    const slowAPromise = new Promise((resolve) => {
      resolveSlowA = resolve;
    });

    const assistantA: AssistantListItem = {
      id: 'assistant-a',
      name: 'Assistant A',
      sort_order: 1,
      source: 'user',
      enabled: true,
    };
    const assistantB: AssistantListItem = {
      id: 'assistant-b',
      name: 'Assistant B',
      sort_order: 2,
      source: 'user',
      enabled: true,
    };

    const detailB = {
      ...mockAssistantDetail,
      id: 'assistant-b',
      profile: { ...mockAssistantDetail.profile, name: 'Assistant B' },
      defaults: {
        ...mockAssistantDetail.defaults,
        mcps: { mode: 'fixed' as const, value: ['mcp-b'] },
      },
    };

    (ipcBridge.assistants.get.invoke as any).mockImplementation(({ id }: { id: string }) =>
      id === 'assistant-a' ? slowAPromise : Promise.resolve(detailB)
    );

    const { result, rerender } = renderHook(
      ({ activeAssistant }) =>
        useAssistantEditor({
          ...defaultParams,
          activeAssistant,
        }),
      { initialProps: { activeAssistant: assistantA } }
    );

    let editAPromise!: Promise<void>;
    act(() => {
      editAPromise = result.current.handleEdit(assistantA);
    });
    expect(result.current.isEditorReady).toBe(false);

    rerender({ activeAssistant: assistantB });
    await act(async () => {
      await result.current.handleEdit(assistantB);
    });
    expect(result.current.isEditorReady).toBe(true);
    expect(result.current.readyAssistantId).toBe('assistant-b');
    expect(result.current.selectedMcpIds).toEqual(['mcp-b']);

    // Stale A response finishes late -> must NOT overwrite B's loaded state
    await act(async () => {
      resolveSlowA({
        ...mockAssistantDetail,
        id: 'assistant-a',
        profile: { ...mockAssistantDetail.profile, name: 'Stale A' },
        defaults: {
          ...mockAssistantDetail.defaults,
          mcps: { mode: 'auto' as const, value: [] },
        },
      });
      await editAPromise;
    });

    expect(result.current.editName).toBe('Assistant B');
    expect(result.current.defaultMcpMode).toBe('fixed');
    expect(result.current.selectedMcpIds).toEqual(['mcp-b']);
    expect(result.current.readyAssistantId).toBe('assistant-b');
  });

  it('blocks creating a duplicate when source assistant resources fail to load', async () => {
    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    mcpListServersMock.mockRejectedValueOnce(new Error('catalog down'));

    const sourceAssistant: AssistantListItem = {
      id: 'a1',
      name: 'Source',
      sort_order: 1,
      source: 'user',
      enabled: true,
    };

    const { result } = renderHook(() => useAssistantEditor(defaultParams));

    await act(async () => {
      await result.current.handleDuplicate(sourceAssistant);
    });

    expect(result.current.isCreating).toBe(true);
    expect(result.current.isEditorReady).toBe(false);
    expect(result.current.editorLoadError).toBe('catalog down');

    await act(async () => {
      await result.current.handleSave();
    });

    expect(ipcBridge.assistants.create.invoke).not.toHaveBeenCalled();
    consoleErrorSpy.mockRestore();
  });

  it('propagates builtin MCP config read failure from getClientBusinessSetting across edit, duplicate, and create save guards', async () => {
    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const assistant: AssistantListItem = {
      id: 'a1',
      name: 'Source',
      sort_order: 1,
      source: 'user',
      enabled: true,
    };

    const fixedWithBuiltinDetail = {
      ...mockAssistantDetail,
      defaults: {
        ...mockAssistantDetail.defaults,
        mcps: { mode: 'fixed' as const, value: ['mcp-a', 'mcp-builtin-b'] },
      },
    };
    (ipcBridge.assistants.get.invoke as any).mockResolvedValue(fixedWithBuiltinDetail);

    // Edit path: user MCP list succeeds with [mcp-a], builtin mcp.config fails -> must stay unready
    // and refuse to overwrite persisted [mcp-a, mcp-builtin-b] with [mcp-a]
    getClientBusinessSettingMock.mockRejectedValueOnce(new Error('builtin mcp config unavailable'));
    const editHook = renderHook(() =>
      useAssistantEditor({
        ...defaultParams,
        activeAssistant: assistant,
      })
    );

    await act(async () => {
      await editHook.result.current.handleEdit(assistant);
    });

    expect(getClientBusinessSettingMock).toHaveBeenCalledWith('mcp.config');
    expect(editHook.result.current.isEditorReady).toBe(false);
    expect(editHook.result.current.readyAssistantId).toBeNull();
    expect(editHook.result.current.availableMcpServers).toEqual([]);
    expect(editHook.result.current.editorLoadError).toBe('builtin mcp config unavailable');

    // Simulate attempting a "select all" of only user MCP [mcp-a] and saving -> still hard-blocked
    act(() => {
      editHook.result.current.setDefaultMcpMode('fixed');
      editHook.result.current.setSelectedMcpIds(['mcp-a']);
    });

    await act(async () => {
      await editHook.result.current.handleSave();
    });

    expect(ipcBridge.assistants.update.invoke).not.toHaveBeenCalled();
    expect(ipcBridge.fs.writeAssistantRule.invoke).not.toHaveBeenCalled();

    // Duplicate path: builtin mcp.config fails -> must stay unready and block create
    getClientBusinessSettingMock.mockRejectedValueOnce(new Error('builtin mcp duplicate failure'));
    const duplicateHook = renderHook(() => useAssistantEditor(defaultParams));

    await act(async () => {
      await duplicateHook.result.current.handleDuplicate(assistant);
    });

    expect(duplicateHook.result.current.isEditorReady).toBe(false);
    expect(duplicateHook.result.current.editorLoadError).toBe('builtin mcp duplicate failure');

    await act(async () => {
      await duplicateHook.result.current.handleSave();
    });

    expect(ipcBridge.assistants.create.invoke).not.toHaveBeenCalled();

    // Create path: builtin mcp.config fails -> must mark error and block create
    getClientBusinessSettingMock.mockRejectedValueOnce(new Error('builtin mcp create failure'));
    const createHook = renderHook(() => useAssistantEditor(defaultParams));

    await act(async () => {
      await createHook.result.current.handleCreate();
    });

    act(() => {
      createHook.result.current.setEditName('Blocked Create');
    });

    expect(createHook.result.current.isEditorReady).toBe(false);
    expect(createHook.result.current.editorLoadError).toBe('builtin mcp create failure');

    await act(async () => {
      await createHook.result.current.handleSave();
    });

    expect(ipcBridge.assistants.create.invoke).not.toHaveBeenCalled();
    consoleErrorSpy.mockRestore();
  });

  it('hydrates assistant role from skill governance, aligns to role template, and persists dirty role changes on save', async () => {
    const builtinAssistant: AssistantListItem = {
      id: 'builtin-role-1',
      name: 'Builtin Leader',
      sort_order: 1,
      source: 'builtin',
      enabled: true,
      agent_id: 'agent-claude',
    };
    (ipcBridge.assistants.get.invoke as any).mockResolvedValue({
      ...mockAssistantDetail,
      id: 'builtin-role-1',
      source: 'builtin',
    });
    (ipcBridge.assistants.update.invoke as any).mockResolvedValue({ id: 'builtin-role-1' });
    skillGovOverviewMock.mockResolvedValue({
      revision: 7,
      settings: { observationDays: 21 },
      indexFixedChars: 312,
      skills: [
        { name: 'tdd', isAutoInject: false },
        { name: 'cron', isAutoInject: true },
      ],
      roleTemplates: {
        controller: { skills: ['tdd'], disabledAutoInjectSkills: ['cron'] },
        executor: { skills: ['ast-grep'], disabledAutoInjectSkills: [] },
        scout: { skills: [], disabledAutoInjectSkills: [] },
        specialist: { skills: [], disabledAutoInjectSkills: [] },
      },
      assistants: [
        {
          assistantId: 'builtin-role-1',
          name: 'Builtin Leader',
          source: 'builtin',
          enabled: true,
          role: 'controller',
          skillsMode: 'auto',
          effectiveSkills: ['tdd', 'cron'],
          templateDiff: { added: ['cron'], removed: [] },
        },
      ],
      auditSnapshot: null,
      lastBackup: null,
      dormantExtras: [],
    });

    const { result } = renderHook(() =>
      useAssistantEditor({
        ...defaultParams,
        activeAssistant: builtinAssistant,
      })
    );

    await act(async () => {
      await result.current.handleEdit(builtinAssistant);
    });

    expect(result.current.skillGovernanceAvailable).toBe(true);
    expect(result.current.assistantRole).toBe('controller');
    expect(result.current.assistantRoleTemplateEffectiveSkills).toEqual(['tdd']);

    // Align to template updates editor skills to fixed mode matching template
    act(() => {
      result.current.alignToRoleTemplate();
    });
    expect(result.current.defaultSkillsMode).toBe('fixed');
    expect(result.current.selectedSkills).toEqual(['tdd']);
    expect(result.current.disabledBuiltinSkills).toEqual(['cron']);

    // Change role to executor -> marks dirty and persists via skillGovernance.apply on save
    act(() => {
      result.current.setAssistantRole('executor');
    });

    await act(async () => {
      await result.current.handleSave();
    });

    expect(ipcBridge.assistants.update.invoke).toHaveBeenCalledTimes(1);
    expect(skillGovApplyMock).toHaveBeenCalledWith({
      expectedRevision: 7,
      action: {
        type: 'set_config',
        assistantRoles: { 'builtin-role-1': 'executor' },
      },
    });
  });

  it('retries dirty assistant role persistence once after a 409 revision conflict', async () => {
    const assistant: AssistantListItem = {
      id: 'a-role-retry',
      name: 'Retry Role Assistant',
      sort_order: 1,
      source: 'user',
      enabled: true,
    };
    (ipcBridge.assistants.get.invoke as any).mockResolvedValue({
      ...mockAssistantDetail,
      id: 'a-role-retry',
    });
    (ipcBridge.assistants.update.invoke as any).mockResolvedValue({ id: 'a-role-retry' });
    skillGovOverviewMock
      .mockResolvedValueOnce({
        revision: 3,
        settings: { observationDays: 21 },
        indexFixedChars: 312,
        skills: [],
        roleTemplates: {
          controller: { skills: [], disabledAutoInjectSkills: [] },
          executor: { skills: [], disabledAutoInjectSkills: [] },
          scout: { skills: [], disabledAutoInjectSkills: [] },
          specialist: { skills: [], disabledAutoInjectSkills: [] },
        },
        assistants: [],
        auditSnapshot: null,
        lastBackup: null,
        dormantExtras: [],
      })
      .mockResolvedValueOnce({
        revision: 4,
        settings: { observationDays: 21 },
        indexFixedChars: 312,
        skills: [],
        roleTemplates: {
          controller: { skills: [], disabledAutoInjectSkills: [] },
          executor: { skills: [], disabledAutoInjectSkills: [] },
          scout: { skills: [], disabledAutoInjectSkills: [] },
          specialist: { skills: [], disabledAutoInjectSkills: [] },
        },
        assistants: [],
        auditSnapshot: null,
        lastBackup: null,
        dormantExtras: [],
      });
    skillGovApplyMock
      .mockRejectedValueOnce(
        Object.assign(new Error('revision conflict'), {
          name: 'BackendHttpError',
          status: 409,
          code: 'SKILL_GOVERNANCE_REVISION_CONFLICT',
        })
      )
      .mockResolvedValueOnce({ revision: 5 });

    const { result } = renderHook(() =>
      useAssistantEditor({
        ...defaultParams,
        activeAssistant: assistant,
      })
    );

    await act(async () => {
      await result.current.handleEdit(assistant);
    });
    act(() => {
      result.current.setAssistantRole('scout');
    });
    await act(async () => {
      await result.current.handleSave();
    });

    expect(skillGovApplyMock).toHaveBeenNthCalledWith(1, {
      expectedRevision: 3,
      action: { type: 'set_config', assistantRoles: { 'a-role-retry': 'scout' } },
    });
    expect(skillGovApplyMock).toHaveBeenNthCalledWith(2, {
      expectedRevision: 4,
      action: { type: 'set_config', assistantRoles: { 'a-role-retry': 'scout' } },
    });
  });

  it('refuses to silently overwrite assistant role on 409 when another client changed this assistant role (B3)', async () => {
    const assistant: AssistantListItem = {
      id: 'a-role-conflict',
      name: 'Conflict Role Assistant',
      sort_order: 1,
      source: 'user',
      enabled: true,
    };
    (ipcBridge.assistants.get.invoke as any).mockResolvedValue({
      ...mockAssistantDetail,
      id: 'a-role-conflict',
    });
    (ipcBridge.assistants.update.invoke as any).mockResolvedValue({ id: 'a-role-conflict' });
    skillGovOverviewMock
      .mockResolvedValueOnce({
        revision: 3,
        settings: { observationDays: 21 },
        indexFixedChars: 312,
        skills: [],
        roleTemplates: {
          controller: { skills: [], disabledAutoInjectSkills: [] },
          executor: { skills: [], disabledAutoInjectSkills: [] },
          scout: { skills: [], disabledAutoInjectSkills: [] },
          specialist: { skills: [], disabledAutoInjectSkills: [] },
        },
        assistants: [
          {
            assistantId: 'a-role-conflict',
            name: 'Conflict Role Assistant',
            source: 'user',
            enabled: true,
            role: 'controller',
            skillsMode: 'fixed',
            effectiveSkills: [],
            templateDiff: { added: [], removed: [] },
          },
        ],
        auditSnapshot: null,
        lastBackup: null,
        dormantExtras: [],
      })
      .mockResolvedValueOnce({
        revision: 4,
        settings: { observationDays: 21 },
        indexFixedChars: 312,
        skills: [],
        roleTemplates: {
          controller: { skills: [], disabledAutoInjectSkills: [] },
          executor: { skills: [], disabledAutoInjectSkills: [] },
          scout: { skills: [], disabledAutoInjectSkills: [] },
          specialist: { skills: [], disabledAutoInjectSkills: [] },
        },
        assistants: [
          {
            assistantId: 'a-role-conflict',
            name: 'Conflict Role Assistant',
            source: 'user',
            enabled: true,
            role: 'executor',
            skillsMode: 'fixed',
            effectiveSkills: [],
            templateDiff: { added: [], removed: [] },
          },
        ],
        auditSnapshot: null,
        lastBackup: null,
        dormantExtras: [],
      });
    skillGovApplyMock
      .mockRejectedValueOnce(
        Object.assign(new Error('revision conflict'), {
          name: 'BackendHttpError',
          status: 409,
          code: 'SKILL_GOVERNANCE_REVISION_CONFLICT',
        })
      )
      .mockResolvedValueOnce({ revision: 5 });

    const { result } = renderHook(() =>
      useAssistantEditor({
        ...defaultParams,
        activeAssistant: assistant,
      })
    );

    await act(async () => {
      await result.current.handleEdit(assistant);
    });
    expect(result.current.assistantRole).toBe('controller');

    act(() => {
      result.current.setAssistantRole('scout');
    });

    await act(async () => {
      await result.current.handleSave();
    });

    // Regular assistant settings were saved, but role conflict MUST NOT silently resend and overwrite executor!
    expect(ipcBridge.assistants.update.invoke).toHaveBeenCalledTimes(1);
    expect(skillGovApplyMock).toHaveBeenCalledTimes(1);
    expect(skillGovApplyMock).toHaveBeenCalledWith({
      expectedRevision: 3,
      action: { type: 'set_config', assistantRoles: { 'a-role-conflict': 'scout' } },
    });
    expect(result.current.assistantRole).toBe('scout');
    expect(result.current.editVisible).toBe(true);
    expect(defaultParams.message.warning).toHaveBeenCalledWith('settings.skillGovernance.assistantRoleConflictWarning');
    expect(defaultParams.message.success).not.toHaveBeenCalled();

    // Explicit second save after reviewing conflict sends at refreshed revision 4
    await act(async () => {
      await result.current.handleSave();
    });
    expect(skillGovApplyMock).toHaveBeenCalledTimes(2);
    expect(skillGovApplyMock).toHaveBeenNthCalledWith(2, {
      expectedRevision: 4,
      action: { type: 'set_config', assistantRoles: { 'a-role-conflict': 'scout' } },
    });
  });

  it('performs zero governance writes on save when assistant role is unchanged (B3)', async () => {
    const assistant: AssistantListItem = {
      id: 'a-role-clean',
      name: 'Clean Role Assistant',
      sort_order: 1,
      source: 'user',
      enabled: true,
    };
    (ipcBridge.assistants.get.invoke as any).mockResolvedValue({
      ...mockAssistantDetail,
      id: 'a-role-clean',
    });
    (ipcBridge.assistants.update.invoke as any).mockResolvedValue({ id: 'a-role-clean' });
    skillGovOverviewMock.mockResolvedValueOnce({
      revision: 3,
      settings: { observationDays: 21 },
      indexFixedChars: 312,
      skills: [],
      roleTemplates: {
        controller: { skills: [], disabledAutoInjectSkills: [] },
        executor: { skills: [], disabledAutoInjectSkills: [] },
        scout: { skills: [], disabledAutoInjectSkills: [] },
        specialist: { skills: [], disabledAutoInjectSkills: [] },
      },
      assistants: [
        {
          assistantId: 'a-role-clean',
          name: 'Clean Role Assistant',
          source: 'user',
          enabled: true,
          role: 'controller',
          skillsMode: 'fixed',
          effectiveSkills: [],
          templateDiff: { added: [], removed: [] },
        },
      ],
      auditSnapshot: null,
      lastBackup: null,
      dormantExtras: [],
    });

    const { result } = renderHook(() =>
      useAssistantEditor({
        ...defaultParams,
        activeAssistant: assistant,
      })
    );

    await act(async () => {
      await result.current.handleEdit(assistant);
    });
    await act(async () => {
      await result.current.handleSave();
    });

    expect(ipcBridge.assistants.update.invoke).toHaveBeenCalledTimes(1);
    expect(skillGovApplyMock).not.toHaveBeenCalled();
  });
});
