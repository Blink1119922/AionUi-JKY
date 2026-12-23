import type { AssistantDetail } from '@/common/types/agent/assistantTypes';
import type { IMcpServer } from '@/common/config/storage';

export type GuidAvailableSkill = {
  name: string;
  isAuto?: boolean;
};

export type GuidAssistantDefaultsCatalog = {
  availableSkills?: ReadonlyArray<GuidAvailableSkill>;
  availableMcpServers?: ReadonlyArray<Pick<IMcpServer, 'id' | 'name' | 'enabled'>>;
};

export type ResolvedGuidAssistantDefaults = {
  modelId?: string;
  permissionMode?: string;
  thoughtLevel?: string;
  skillsMode: 'auto' | 'fixed';
  mcpsMode: 'auto' | 'fixed';
  skillIds: string[];
  disabledBuiltinSkillIds: string[];
  mcpIds: string[];
};

const isSelectableAutoMcpServer = (server: Pick<IMcpServer, 'id' | 'name' | 'enabled'>): boolean =>
  server.enabled !== false && server.id !== 'aionui-team' && server.name !== 'aionui-team';

export const resolveGuidAssistantDefaults = (
  detail: AssistantDetail | null | undefined,
  catalog?: GuidAssistantDefaultsCatalog
): ResolvedGuidAssistantDefaults => {
  if (!detail) {
    return {
      modelId: undefined,
      permissionMode: undefined,
      thoughtLevel: undefined,
      skillsMode: 'auto',
      mcpsMode: 'auto',
      skillIds: [],
      disabledBuiltinSkillIds: [],
      mcpIds: [],
    };
  }

  const modelId =
    detail.defaults.model.mode === 'fixed'
      ? detail.defaults.model.value
      : detail.defaults.model.mode === 'auto'
        ? detail.preferences.last_model_id
        : undefined;

  const permissionMode =
    detail.defaults.permission.mode === 'fixed'
      ? detail.defaults.permission.value
      : detail.defaults.permission.mode === 'auto'
        ? detail.preferences.last_permission_value
        : undefined;

  const thoughtLevelDefault = detail.defaults.thought_level ?? { mode: 'auto' };
  const thoughtLevel =
    thoughtLevelDefault.mode === 'fixed'
      ? thoughtLevelDefault.value
      : thoughtLevelDefault.mode === 'auto'
        ? detail.preferences.last_thought_level_value
        : undefined;

  const skillsMode: 'auto' | 'fixed' = detail.defaults.skills.mode === 'fixed' ? 'fixed' : 'auto';
  const mcpsMode: 'auto' | 'fixed' = detail.defaults.mcps.mode === 'fixed' ? 'fixed' : 'auto';

  const allSelectableOptionalSkillIds = (catalog?.availableSkills ?? [])
    .filter((skill) => !skill.isAuto)
    .map((skill) => skill.name);
  const allEnabledMcpIds = (catalog?.availableMcpServers ?? [])
    .filter(isSelectableAutoMcpServer)
    .map((server) => server.id);

  const skillIds =
    skillsMode === 'fixed'
      ? (detail.defaults.skills.value ?? detail.capabilities.default_skill_ids ?? [])
      : allSelectableOptionalSkillIds;

  const disabledBuiltinSkillIds =
    skillsMode === 'fixed' ? (detail.capabilities.default_disabled_builtin_skill_ids ?? []) : [];

  const mcpIds = mcpsMode === 'fixed' ? (detail.defaults.mcps.value ?? []) : allEnabledMcpIds;

  return {
    modelId: modelId || undefined,
    permissionMode: permissionMode || undefined,
    thoughtLevel: thoughtLevel || undefined,
    skillsMode,
    mcpsMode,
    skillIds,
    disabledBuiltinSkillIds,
    mcpIds,
  };
};
