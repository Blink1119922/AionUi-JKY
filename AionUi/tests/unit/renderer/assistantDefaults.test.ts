/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { describe, expect, it } from 'vitest';
import { resolveGuidAssistantDefaults } from '@/renderer/pages/guid/utils/assistantDefaults';
import type { AssistantDetail } from '@/common/types/agent/assistantTypes';

const buildDetail = (
  overrides: Partial<AssistantDetail['defaults']> = {},
  preferences?: Partial<AssistantDetail['preferences']>,
  capabilities?: Partial<AssistantDetail['capabilities']>
): AssistantDetail =>
  ({
    id: 'assistant-1',
    source: 'user',
    profile: {
      name: 'Writer',
      name_i18n: {},
      description: 'desc',
      description_i18n: {},
      avatar: '🤖',
    },
    state: {
      enabled: true,
      sort_order: 1,
    },
    engine: {
      agent_backend: 'aionrs',
    },
    rules: {
      content: '',
      storage_mode: 'user_file',
    },
    prompts: {
      recommended: [],
      recommended_i18n: {},
    },
    defaults: {
      model: { mode: 'auto' },
      permission: { mode: 'auto' },
      thought_level: { mode: 'auto' },
      skills: { mode: 'fixed', value: [] },
      mcps: { mode: 'auto', value: [] },
      ...overrides,
    },
    capabilities: {
      default_skill_ids: [],
      custom_skill_names: [],
      default_disabled_builtin_skill_ids: [],
      ...capabilities,
    },
    preferences: {
      last_model_id: undefined,
      last_permission_value: undefined,
      last_thought_level_value: undefined,
      last_skill_ids: [],
      last_disabled_builtin_skill_ids: [],
      last_mcp_ids: [],
      ...preferences,
    },
  }) satisfies AssistantDetail;

describe('resolveGuidAssistantDefaults', () => {
  it('returns fixed defaults directly', () => {
    const resolved = resolveGuidAssistantDefaults(
      buildDetail({
        model: { mode: 'fixed', value: 'gemini-2.5-pro' },
        permission: { mode: 'fixed', value: 'yolo' },
        thought_level: { mode: 'fixed', value: 'medium' },
        skills: { mode: 'fixed', value: ['skill-fixed'] },
        mcps: { mode: 'fixed', value: ['mcp-a', 'mcp-b'] },
      }),
      {
        availableSkills: [
          { name: 'skill-fixed', isAuto: false },
          { name: 'other-skill', isAuto: false },
        ],
        availableMcpServers: [
          { id: 'mcp-a', name: 'A', enabled: true },
          { id: 'mcp-c', name: 'C', enabled: true },
        ],
      }
    );

    expect(resolved).toEqual({
      modelId: 'gemini-2.5-pro',
      permissionMode: 'yolo',
      thoughtLevel: 'medium',
      skillsMode: 'fixed',
      mcpsMode: 'fixed',
      skillIds: ['skill-fixed'],
      disabledBuiltinSkillIds: [],
      mcpIds: ['mcp-a', 'mcp-b'],
    });
  });

  it('resolves auto skills and MCP to all available selectable skills and enabled non-team MCPs while keeping remembered scalar defaults', () => {
    const resolved = resolveGuidAssistantDefaults(
      buildDetail(
        {
          model: { mode: 'auto' },
          permission: { mode: 'auto' },
          skills: { mode: 'auto', value: [] },
          mcps: { mode: 'auto', value: [] },
        },
        {
          last_model_id: 'claude-sonnet-4',
          last_permission_value: 'plan',
          last_thought_level_value: 'high',
          last_skill_ids: ['stale-remembered-skill'],
          last_disabled_builtin_skill_ids: ['auto-builtin'],
          last_mcp_ids: ['stale-remembered-mcp'],
        }
      ),
      {
        availableSkills: [
          { name: 'auto-builtin', isAuto: true },
          { name: 'opt-builtin', isAuto: false },
          { name: 'custom-skill', isAuto: false },
        ],
        availableMcpServers: [
          { id: 'mcp-1', name: 'Server 1', enabled: true },
          { id: 'mcp-2', name: 'Server 2', enabled: true },
          { id: 'mcp-disabled', name: 'Disabled', enabled: false },
          { id: 'aionui-team', name: 'aionui-team', enabled: true },
        ],
      }
    );

    expect(resolved).toEqual({
      modelId: 'claude-sonnet-4',
      permissionMode: 'plan',
      thoughtLevel: 'high',
      skillsMode: 'auto',
      mcpsMode: 'auto',
      skillIds: ['opt-builtin', 'custom-skill'],
      disabledBuiltinSkillIds: [],
      mcpIds: ['mcp-1', 'mcp-2'],
    });
  });

  it('uses fixed generated assistant skill defaults instead of remembered disabled builtins', () => {
    const detail = {
      ...buildDetail(
        {
          skills: { mode: 'fixed', value: [] },
          mcps: { mode: 'fixed', value: [] },
        },
        {
          last_skill_ids: ['custom-skill'],
          last_disabled_builtin_skill_ids: ['todo-tracker'],
        }
      ),
      source: 'generated',
    } satisfies AssistantDetail;

    const resolved = resolveGuidAssistantDefaults(detail, {
      availableSkills: [{ name: 'custom-skill', isAuto: false }],
      availableMcpServers: [{ id: 'mcp-1', name: 'Server 1', enabled: true }],
    });

    expect(resolved).toEqual({
      modelId: undefined,
      permissionMode: undefined,
      thoughtLevel: undefined,
      skillsMode: 'fixed',
      mcpsMode: 'fixed',
      skillIds: [],
      disabledBuiltinSkillIds: [],
      mcpIds: [],
    });
  });

  it('returns empty values when auto defaults have no catalog or remembered scalar values yet', () => {
    const resolved = resolveGuidAssistantDefaults(buildDetail());

    expect(resolved).toEqual({
      modelId: undefined,
      permissionMode: undefined,
      thoughtLevel: undefined,
      skillsMode: 'fixed',
      mcpsMode: 'auto',
      skillIds: [],
      disabledBuiltinSkillIds: [],
      mcpIds: [],
    });
  });

  it('returns fixed skill defaults from assistant detail including disabled builtin skills', () => {
    const resolved = resolveGuidAssistantDefaults(
      buildDetail(
        {
          skills: { mode: 'fixed', value: ['skill-fixed'] },
        },
        undefined,
        {
          default_disabled_builtin_skill_ids: ['auto-1'],
        }
      )
    );

    expect(resolved).toEqual({
      modelId: undefined,
      permissionMode: undefined,
      thoughtLevel: undefined,
      skillsMode: 'fixed',
      mcpsMode: 'auto',
      skillIds: ['skill-fixed'],
      disabledBuiltinSkillIds: ['auto-1'],
      mcpIds: [],
    });
  });
});
