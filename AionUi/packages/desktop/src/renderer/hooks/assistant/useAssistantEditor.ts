import { ipcBridge } from '@/common';
import type { IMcpServer } from '@/common/config/storage';
import {
  SUPPORTED_ASSISTANT_DRIVERS,
  assistantRuntimeKey,
  type Assistant,
  type AssistantDriverProfilesResponse,
  type CreateAssistantRequest,
  type SupportedAssistantDriverId,
  type UpdateAssistantRequest,
} from '@/common/types/agent/assistantTypes';
import type { AssistantRoleId, SkillGovernanceOverview } from '@/common/types/skillGovernance';
import {
  classifySkillGovernanceError,
  SKILL_GOVERNANCE_OVERVIEW_SWR_KEY,
} from '@/renderer/hooks/skills/useSkillGovernance';
import { getAssistantRoleLabel } from '@/renderer/pages/settings/SkillsSettings/SkillGovernanceBadges';
import { resolveRoleTemplateEffectiveSkills } from '@/renderer/pages/settings/SkillsSettings/skillGovernanceHelpers';
import type { Message } from '@arco-design/web-react';
import type {
  AssistantDriverProfileDraft,
  AssistantListItem,
  BuiltinAutoSkill,
  PendingSkill,
  SkillInfo,
} from '@/renderer/pages/settings/AssistantSettings/types';
import { ensureBackendMcpCatalog } from '@/renderer/hooks/mcp/catalog';
import { getSkillImportErrorMessage } from '@/renderer/pages/settings/SkillsSettings/skillImportMessages';
import { emitter } from '@/renderer/utils/emitter';
import { assistantOrderAfterToggle, selectableAssistants } from '@/renderer/utils/model/assistantSelection';
import { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { mutate as swrMutate } from 'swr';

type UseAssistantEditorParams = {
  localeKey: string;
  activeAssistant: AssistantListItem | null;
  setActiveAssistantId: (id: string | null) => void;
  loadAssistants: () => Promise<void>;
  assistants: AssistantListItem[];
  assistantOrder: readonly string[];
  setAssistantOrder: (nextOrder: readonly string[]) => Promise<void>;
  message: ReturnType<typeof Message.useMessage>[0];
};

type AssistantScalarDefaultMode = 'auto' | 'fixed';
type AssistantSkillsDefaultMode = 'auto' | 'fixed';
type AssistantMcpDefaultMode = 'auto' | 'fixed';

type EditorResourceLoadState = {
  status: 'idle' | 'loading' | 'ready' | 'error';
  mode: 'create' | 'edit' | 'duplicate' | null;
  assistantId: string | null;
  error: string | null;
};

const INITIAL_RESOURCE_LOAD_STATE: EditorResourceLoadState = {
  status: 'idle',
  mode: null,
  assistantId: null,
  error: null,
};

const isBuiltinAssistant = (assistant: Assistant | null | undefined): boolean => assistant?.source === 'builtin';
const isGeneratedAssistant = (assistant: Assistant | null | undefined): boolean => assistant?.source === 'generated';

const resolveLocalizedRecommendedPrompts = (
  detail: Awaited<ReturnType<typeof ipcBridge.assistants.get.invoke>>,
  localeKey: string
): string[] => {
  return (
    detail.prompts.recommended_i18n?.[localeKey] ??
    detail.prompts.recommended_i18n?.['en-US'] ??
    detail.prompts.recommended ??
    []
  );
};

const resolveLocalizedProfileField = (
  baseValue: string | undefined,
  localizedValues: Record<string, string> | undefined,
  localeKey: string,
  fallbackValue = ''
): string => localizedValues?.[localeKey] ?? localizedValues?.['en-US'] ?? baseValue ?? fallbackValue;

const isAutoInjectedBuiltinSkill = (skill: SkillInfo): boolean => skill.source === 'builtin' && skill.is_auto_inject;

const deriveBuiltinAutoSkills = (skills: SkillInfo[]): BuiltinAutoSkill[] =>
  skills.filter(isAutoInjectedBuiltinSkill).map((skill) => ({
    name: skill.name,
    description: skill.description,
  }));

type InternalDriverProfileDraft = AssistantDriverProfileDraft & {
  initialRuleContent: string;
};

type DriverProfileDraftMap = Record<SupportedAssistantDriverId, InternalDriverProfileDraft>;

const createEmptyDriverProfiles = (): DriverProfileDraftMap => ({
  codex: {
    ruleContent: '',
    defaultModelMode: 'auto',
    defaultModelValue: '',
    hasServerProfile: false,
    initialRuleContent: '',
  },
  antigravity: {
    ruleContent: '',
    defaultModelMode: 'auto',
    defaultModelValue: '',
    hasServerProfile: false,
    initialRuleContent: '',
  },
  claude: {
    ruleContent: '',
    defaultModelMode: 'auto',
    defaultModelValue: '',
    hasServerProfile: false,
    initialRuleContent: '',
  },
  aionrs: {
    ruleContent: '',
    defaultModelMode: 'auto',
    defaultModelValue: '',
    hasServerProfile: false,
    initialRuleContent: '',
  },
});

const hydrateDriverProfiles = (response: AssistantDriverProfilesResponse | null | undefined): DriverProfileDraftMap => {
  const next = createEmptyDriverProfiles();
  if (!response?.profiles) {
    return next;
  }

  for (const driverId of SUPPORTED_ASSISTANT_DRIVERS) {
    const profile = response.profiles[driverId];
    if (!profile) continue;
    const ruleContent = profile.hasCustomRule ? (profile.ruleContent ?? '') : '';
    next[driverId] = {
      ruleContent,
      defaultModelMode: profile.defaultModelMode === 'fixed' ? 'fixed' : 'auto',
      defaultModelValue: profile.defaultModelMode === 'fixed' ? (profile.defaultModelValue ?? '') : '',
      hasServerProfile: true,
      initialRuleContent: ruleContent,
    };
  }

  return next;
};

/**
 * Manages all assistant editing state and handlers:
 * create, edit, duplicate, save, delete, and toggle enabled.
 */
export const useAssistantEditor = ({
  localeKey,
  activeAssistant,
  setActiveAssistantId,
  loadAssistants,
  assistants,
  assistantOrder,
  setAssistantOrder,
  message,
}: UseAssistantEditorParams) => {
  const { t } = useTranslation();
  const previousLocaleKeyRef = useRef(localeKey);

  const [editVisible, setEditVisibleState] = useState(false);
  const [editName, setEditName] = useState('');
  const [editDescription, setEditDescription] = useState('');
  const [editContext, setEditContext] = useState('');
  const [editAvatar, setEditAvatar] = useState('');
  const [editAvatarPreview, setEditAvatarPreview] = useState<string | undefined>(undefined);
  const [editAgent, setEditAgentState] = useState<string>('');
  const [editRecommendedPromptsText, setEditRecommendedPromptsText] = useState('');
  const [defaultModelMode, setDefaultModelMode] = useState<AssistantScalarDefaultMode>('auto');
  const [defaultModelValue, setDefaultModelValue] = useState('');
  const [defaultPermissionMode, setDefaultPermissionMode] = useState<AssistantScalarDefaultMode>('auto');
  const [defaultPermissionValue, setDefaultPermissionValue] = useState('');
  const [defaultThoughtLevelMode, setDefaultThoughtLevelMode] = useState<AssistantScalarDefaultMode>('auto');
  const [defaultThoughtLevelValue, setDefaultThoughtLevelValue] = useState('');
  const [defaultSkillsMode, setDefaultSkillsMode] = useState<AssistantSkillsDefaultMode>('auto');
  const [defaultMcpMode, setDefaultMcpMode] = useState<AssistantMcpDefaultMode>('auto');
  const [availableMcpServers, setAvailableMcpServers] = useState<IMcpServer[]>([]);
  const [selectedMcpIds, setSelectedMcpIds] = useState<string[]>([]);
  const [isCreating, setIsCreating] = useState(false);
  const [deleteConfirmVisible, setDeleteConfirmVisible] = useState(false);
  const [promptViewMode, setPromptViewMode] = useState<'edit' | 'preview'>('preview');

  const [availableSkills, setAvailableSkills] = useState<SkillInfo[]>([]);
  const [customSkills, setCustomSkills] = useState<string[]>([]);
  const [selectedSkills, setSelectedSkills] = useState<string[]>([]);
  const [pendingSkills, setPendingSkills] = useState<PendingSkill[]>([]);
  const [deletePendingSkillName, setDeletePendingSkillName] = useState<string | null>(null);
  const [deleteCustomSkillName, setDeleteCustomSkillName] = useState<string | null>(null);

  const [builtinAutoSkills, setBuiltinAutoSkills] = useState<BuiltinAutoSkill[]>([]);
  const [disabledBuiltinSkills, setDisabledBuiltinSkills] = useState<string[]>([]);
  const [skillGovernanceOverview, setSkillGovernanceOverview] = useState<SkillGovernanceOverview | null>(null);
  const [assistantRole, setAssistantRoleState] = useState<AssistantRoleId | null>(null);
  const assistantRoleRef = useRef<AssistantRoleId | null>(null);
  const initialAssistantRoleRef = useRef<AssistantRoleId | null>(null);
  const assistantRoleDirtyRef = useRef(false);
  const skillGovernanceOverviewRef = useRef<SkillGovernanceOverview | null>(null);
  const [driverProfiles, setDriverProfilesState] = useState<DriverProfileDraftMap>(createEmptyDriverProfiles);
  const [driverDefaultDriver, setDriverDefaultDriver] = useState<string>('');
  const driverProfilesRef = useRef<DriverProfileDraftMap>(createEmptyDriverProfiles());
  const dirtyDriverIdsRef = useRef<Set<SupportedAssistantDriverId>>(new Set());
  const initialContextRef = useRef<string>('');
  const persistedRuleChangeInSessionRef = useRef(false);
  const [isSaving, setIsSaving] = useState(false);
  const isSavingRef = useRef(false);
  const [resourceLoadState, setResourceLoadState] = useState<EditorResourceLoadState>(INITIAL_RESOURCE_LOAD_STATE);
  const resourceLoadStateRef = useRef<EditorResourceLoadState>(INITIAL_RESOURCE_LOAD_STATE);
  const loadRequestSeqRef = useRef(0);
  const [createdAssistantId, setCreatedAssistantId] = useState<string | null>(null);
  const createdAssistantIdRef = useRef<string | null>(null);

  const setCreatedAssistantIdSynced = useCallback((id: string | null) => {
    createdAssistantIdRef.current = id;
    setCreatedAssistantId(id);
  }, []);

  const setDriverProfiles = useCallback((next: DriverProfileDraftMap) => {
    driverProfilesRef.current = next;
    setDriverProfilesState(next);
  }, []);

  const resetDriverProfilesState = useCallback(() => {
    dirtyDriverIdsRef.current = new Set();
    setDriverDefaultDriver('');
    setDriverProfiles(createEmptyDriverProfiles());
  }, [setDriverProfiles]);

  const setSkillGovernanceOverviewSynced = useCallback((next: SkillGovernanceOverview | null) => {
    skillGovernanceOverviewRef.current = next;
    setSkillGovernanceOverview(next);
  }, []);

  const resetAssistantRoleState = useCallback(() => {
    assistantRoleRef.current = null;
    initialAssistantRoleRef.current = null;
    assistantRoleDirtyRef.current = false;
    setAssistantRoleState(null);
  }, []);

  const setAssistantRole = useCallback(
    (nextRole: AssistantRoleId | null) => {
      assistantRoleRef.current = nextRole;
      setAssistantRoleState(nextRole);
      assistantRoleDirtyRef.current = isCreating ? nextRole !== null : nextRole !== initialAssistantRoleRef.current;
    },
    [isCreating]
  );

  const alignToRoleTemplate = useCallback(() => {
    const role = assistantRoleRef.current;
    const overview = skillGovernanceOverviewRef.current;
    if (!role || !overview?.roleTemplates?.[role]) return;
    const template = overview.roleTemplates[role];
    setDefaultSkillsMode('fixed');
    setSelectedSkills([...template.skills]);
    setDisabledBuiltinSkills([...template.disabledAutoInjectSkills]);
  }, []);

  const updateDriverProfileDraft = useCallback(
    (
      driverId: SupportedAssistantDriverId,
      updater: (previous: InternalDriverProfileDraft) => InternalDriverProfileDraft
    ) => {
      const current = driverProfilesRef.current;
      const updated: DriverProfileDraftMap = {
        ...current,
        [driverId]: updater(current[driverId]),
      };
      dirtyDriverIdsRef.current.add(driverId);
      setDriverProfiles(updated);
    },
    [setDriverProfiles]
  );

  const setDriverProfileRule = useCallback(
    (driverId: SupportedAssistantDriverId, ruleContent: string) => {
      updateDriverProfileDraft(driverId, (previous) => ({
        ...previous,
        ruleContent,
      }));
    },
    [updateDriverProfileDraft]
  );

  const setDriverProfileModelMode = useCallback(
    (driverId: SupportedAssistantDriverId, mode: 'auto' | 'fixed') => {
      updateDriverProfileDraft(driverId, (previous) => ({
        ...previous,
        defaultModelMode: mode,
        defaultModelValue: mode === 'auto' ? '' : previous.defaultModelValue,
      }));
    },
    [updateDriverProfileDraft]
  );

  const setDriverProfileModelValue = useCallback(
    (driverId: SupportedAssistantDriverId, value: string) => {
      updateDriverProfileDraft(driverId, (previous) => ({
        ...previous,
        defaultModelValue: value,
      }));
    },
    [updateDriverProfileDraft]
  );

  const resetDriverProfile = useCallback(
    (driverId: SupportedAssistantDriverId) => {
      updateDriverProfileDraft(driverId, (previous) => ({
        ...previous,
        ruleContent: '',
        defaultModelMode: 'auto',
        defaultModelValue: '',
      }));
    },
    [updateDriverProfileDraft]
  );

  const updateResourceLoadState = useCallback((next: EditorResourceLoadState) => {
    resourceLoadStateRef.current = next;
    setResourceLoadState(next);
  }, []);

  const setEditVisible = useCallback(
    (visible: boolean) => {
      setEditVisibleState(visible);
      if (!visible) {
        loadRequestSeqRef.current += 1;
        persistedRuleChangeInSessionRef.current = false;
        setCreatedAssistantIdSynced(null);
        updateResourceLoadState(INITIAL_RESOURCE_LOAD_STATE);
      }
    },
    [setCreatedAssistantIdSynced, updateResourceLoadState]
  );

  const isLoadingEditorResources = resourceLoadState.status === 'loading';
  const editorLoadError = resourceLoadState.status === 'error' ? resourceLoadState.error : null;
  const readyAssistantId =
    resourceLoadState.status === 'ready' && resourceLoadState.mode === 'edit' ? resourceLoadState.assistantId : null;
  const effectiveEditAssistantId = createdAssistantId ?? activeAssistant?.id ?? null;
  const isEditorReady = isCreating
    ? resourceLoadState.mode === 'duplicate'
      ? resourceLoadState.status === 'ready'
      : resourceLoadState.status !== 'error'
    : Boolean(effectiveEditAssistantId) &&
      resourceLoadState.status === 'ready' &&
      resourceLoadState.mode === 'edit' &&
      resourceLoadState.assistantId === effectiveEditAssistantId;
  const hasVerifiedSaveTarget = isCreating ? isEditorReady : Boolean(effectiveEditAssistantId) && isEditorReady;

  const loadAssistantDetail = useCallback(
    async (assistantId: string) => ipcBridge.assistants.get.invoke({ id: assistantId, locale: localeKey }),
    [localeKey]
  );

  const refreshAssistantCatalog = useCallback(async () => {
    await Promise.all([loadAssistants(), swrMutate('assistants.list')]);
  }, [loadAssistants]);

  const refreshAssistantDetailCaches = useCallback(
    async (assistantId: string | null | undefined) => {
      if (!assistantId) return;
      await swrMutate(`guid.assistant.detail.${assistantId}.${localeKey}`);
    },
    [localeKey]
  );

  const loadAssistantDriverProfiles = useCallback(
    async (assistantId: string): Promise<AssistantDriverProfilesResponse | null> => {
      if (!ipcBridge.assistants.getDriverProfiles?.invoke) {
        return null;
      }
      return ipcBridge.assistants.getDriverProfiles.invoke({ id: assistantId });
    },
    []
  );

  const loadSkillGovernanceOverview = useCallback(async (): Promise<SkillGovernanceOverview | null> => {
    if (!ipcBridge.skillGovernance?.overview?.invoke) {
      return null;
    }
    try {
      return await ipcBridge.skillGovernance.overview.invoke();
    } catch (error) {
      console.warn('Failed to load skill governance overview in assistant editor:', error);
      return null;
    }
  }, []);

  const loadEditorResources = useCallback(
    async (assistantId: string) => {
      const [detail, skillsList, mcpServers, driverProfilesResponse, governanceOverview] = await Promise.all([
        loadAssistantDetail(assistantId),
        ipcBridge.fs.listAvailableSkills.invoke(),
        ensureBackendMcpCatalog({ strict: true }).then(({ allServers }) => allServers),
        loadAssistantDriverProfiles(assistantId),
        loadSkillGovernanceOverview(),
      ]);
      return {
        detail,
        skillsList,
        autoSkills: deriveBuiltinAutoSkills(skillsList),
        mcpServers,
        driverProfilesResponse,
        governanceOverview,
      };
    },
    [loadAssistantDetail, loadAssistantDriverProfiles, loadSkillGovernanceOverview]
  );

  useEffect(() => {
    const localeChanged = previousLocaleKeyRef.current !== localeKey;
    previousLocaleKeyRef.current = localeKey;

    if (!localeChanged || !editVisible || isCreating || activeAssistant?.source !== 'builtin') {
      return;
    }

    let cancelled = false;

    void loadAssistantDetail(activeAssistant.id)
      .then((detail) => {
        if (cancelled) return;

        setEditName(
          resolveLocalizedProfileField(
            detail.profile.name,
            detail.profile.name_i18n,
            localeKey,
            activeAssistant.name_i18n?.[localeKey] || activeAssistant.name || ''
          )
        );
        setEditDescription(
          resolveLocalizedProfileField(
            detail.profile.description,
            detail.profile.description_i18n,
            localeKey,
            activeAssistant.description_i18n?.[localeKey] || activeAssistant.description || ''
          )
        );
        setEditContext(detail.rules.content || '');
        setEditRecommendedPromptsText(resolveLocalizedRecommendedPrompts(detail, localeKey).join('\n'));
      })
      .catch((error) => {
        console.error('Failed to refresh builtin assistant locale data:', error);
      });

    return () => {
      cancelled = true;
    };
  }, [activeAssistant, editVisible, isCreating, loadAssistantDetail, localeKey]);

  const resetSkillEditorState = useCallback(() => {
    setPendingSkills([]);
    setDeletePendingSkillName(null);
    setDeleteCustomSkillName(null);
    setSelectedSkills([]);
    setCustomSkills([]);
    setDisabledBuiltinSkills([]);
  }, []);

  const resetDefaultConfigState = useCallback(() => {
    setEditRecommendedPromptsText('');
    setDefaultModelMode('auto');
    setDefaultModelValue('');
    setDefaultPermissionMode('auto');
    setDefaultPermissionValue('');
    setDefaultThoughtLevelMode('auto');
    setDefaultThoughtLevelValue('');
    setDefaultSkillsMode('auto');
    setDefaultMcpMode('auto');
    setSelectedMcpIds([]);
  }, []);

  const resetModelAndPermissionDefaults = useCallback(() => {
    setDefaultModelMode('auto');
    setDefaultModelValue('');
    setDefaultPermissionMode('auto');
    setDefaultPermissionValue('');
    setDefaultThoughtLevelMode('auto');
    setDefaultThoughtLevelValue('');
  }, []);

  const setEditAgent = useCallback(
    (nextAgent: string) => {
      if (editAgent === nextAgent) {
        return;
      }

      resetModelAndPermissionDefaults();
      setEditAgentState(nextAgent);
    },
    [editAgent, resetModelAndPermissionDefaults]
  );

  const handleEdit = async (assistant: AssistantListItem) => {
    const requestId = ++loadRequestSeqRef.current;
    persistedRuleChangeInSessionRef.current = false;
    setCreatedAssistantIdSynced(null);
    updateResourceLoadState({
      status: 'loading',
      mode: 'edit',
      assistantId: assistant.id,
      error: null,
    });
    setIsCreating(false);
    setActiveAssistantId(assistant.id);
    setEditVisibleState(true);
    setPromptViewMode(isBuiltinAssistant(assistant) ? 'preview' : 'edit');
    setEditName(assistant.name || '');
    setEditDescription(assistant.description || '');
    setEditAvatar(assistant.avatar || '');
    setEditAvatarPreview(undefined);
    setEditAgent(assistant.agent_id || '');
    resetDefaultConfigState();
    resetSkillEditorState();
    resetDriverProfilesState();
    resetAssistantRoleState();
    initialContextRef.current = '';

    try {
      const { detail, skillsList, autoSkills, mcpServers, driverProfilesResponse, governanceOverview } =
        await loadEditorResources(assistant.id);
      if (loadRequestSeqRef.current !== requestId) {
        return;
      }
      setEditName(
        resolveLocalizedProfileField(detail.profile.name, detail.profile.name_i18n, localeKey, assistant.name || '')
      );
      setEditDescription(
        resolveLocalizedProfileField(
          detail.profile.description,
          detail.profile.description_i18n,
          localeKey,
          assistant.description || ''
        )
      );
      setEditAvatar(detail.profile.avatar || '');
      setEditAvatarPreview(undefined);
      setEditAgent(detail.engine.agent_id || assistant.agent_id || '');
      const loadedContext = detail.rules.content || '';
      initialContextRef.current = loadedContext;
      setEditContext(loadedContext);
      setEditRecommendedPromptsText(resolveLocalizedRecommendedPrompts(detail, localeKey).join('\n'));
      setDefaultModelMode(detail.defaults.model.mode === 'fixed' ? 'fixed' : 'auto');
      setDefaultModelValue(detail.defaults.model.value || '');
      setDefaultPermissionMode(detail.defaults.permission.mode === 'fixed' ? 'fixed' : 'auto');
      setDefaultPermissionValue(detail.defaults.permission.value || '');
      setDefaultThoughtLevelMode(detail.defaults.thought_level.mode === 'fixed' ? 'fixed' : 'auto');
      setDefaultThoughtLevelValue(detail.defaults.thought_level.value || '');
      const nextSkillsMode = detail.defaults.skills.mode === 'fixed' ? 'fixed' : 'auto';
      const nextMcpMode = detail.defaults.mcps.mode === 'fixed' ? 'fixed' : 'auto';
      setDefaultSkillsMode(nextSkillsMode);
      setDefaultMcpMode(nextMcpMode);
      setSelectedMcpIds(nextMcpMode === 'fixed' ? (detail.defaults.mcps.value ?? []) : []);
      setAvailableSkills(skillsList);
      setBuiltinAutoSkills(autoSkills);
      setAvailableMcpServers(mcpServers);
      setSelectedSkills(nextSkillsMode === 'fixed' ? (detail.capabilities.default_skill_ids ?? []) : []);
      setCustomSkills(detail.capabilities.custom_skill_names ?? []);
      setDisabledBuiltinSkills(
        nextSkillsMode === 'fixed' ? (detail.capabilities.default_disabled_builtin_skill_ids ?? []) : []
      );
      dirtyDriverIdsRef.current = new Set();
      setDriverDefaultDriver(
        driverProfilesResponse?.defaultDriver || assistantRuntimeKey({ agent: detail.engine.agent })
      );
      setDriverProfiles(hydrateDriverProfiles(driverProfilesResponse));
      setSkillGovernanceOverviewSynced(governanceOverview);
      const hydratedRole =
        governanceOverview?.assistants.find((item) => item.assistantId === assistant.id)?.role ?? null;
      assistantRoleRef.current = hydratedRole;
      initialAssistantRoleRef.current = hydratedRole;
      assistantRoleDirtyRef.current = false;
      setAssistantRoleState(hydratedRole);
      updateResourceLoadState({
        status: 'ready',
        mode: 'edit',
        assistantId: assistant.id,
        error: null,
      });
    } catch (error) {
      if (loadRequestSeqRef.current !== requestId) {
        return;
      }
      console.error('Failed to load assistant detail:', error);
      setEditContext('');
      initialContextRef.current = '';
      resetDefaultConfigState();
      setAvailableSkills([]);
      setBuiltinAutoSkills([]);
      setAvailableMcpServers([]);
      resetSkillEditorState();
      resetDriverProfilesState();
      updateResourceLoadState({
        status: 'error',
        mode: 'edit',
        assistantId: assistant.id,
        error: error instanceof Error ? error.message : String(error),
      });
    }
  };

  const handleCreate = async () => {
    const requestId = ++loadRequestSeqRef.current;
    persistedRuleChangeInSessionRef.current = false;
    setCreatedAssistantIdSynced(null);
    updateResourceLoadState({
      status: 'loading',
      mode: 'create',
      assistantId: null,
      error: null,
    });
    setIsCreating(true);
    setActiveAssistantId(null);
    setEditVisibleState(true);
    setPromptViewMode('edit');
    setEditName('');
    setEditDescription('');
    setEditContext('');
    initialContextRef.current = '';
    setEditAvatar('\u{1F916}');
    setEditAvatarPreview(undefined);
    setEditAgent('');
    resetDefaultConfigState();
    resetSkillEditorState();
    resetDriverProfilesState();
    resetAssistantRoleState();

    try {
      const [skillsList, mcpServers, governanceOverview] = await Promise.all([
        ipcBridge.fs.listAvailableSkills.invoke(),
        ensureBackendMcpCatalog({ strict: true }).then(({ allServers }) => allServers),
        loadSkillGovernanceOverview(),
      ]);
      if (loadRequestSeqRef.current !== requestId) {
        return;
      }
      setAvailableSkills(skillsList);
      setBuiltinAutoSkills(deriveBuiltinAutoSkills(skillsList));
      setAvailableMcpServers(mcpServers);
      setSkillGovernanceOverviewSynced(governanceOverview);
      updateResourceLoadState({
        status: 'ready',
        mode: 'create',
        assistantId: null,
        error: null,
      });
    } catch (error) {
      if (loadRequestSeqRef.current !== requestId) {
        return;
      }
      console.error('Failed to load skills:', error);
      setAvailableSkills([]);
      setBuiltinAutoSkills([]);
      setAvailableMcpServers([]);
      resetDriverProfilesState();
      updateResourceLoadState({
        status: 'error',
        mode: 'create',
        assistantId: null,
        error: error instanceof Error ? error.message : String(error),
      });
    }
  };

  const handleDuplicate = async (assistant: AssistantListItem) => {
    const requestId = ++loadRequestSeqRef.current;
    persistedRuleChangeInSessionRef.current = false;
    setCreatedAssistantIdSynced(null);
    updateResourceLoadState({
      status: 'loading',
      mode: 'duplicate',
      assistantId: assistant.id,
      error: null,
    });
    setIsCreating(true);
    setActiveAssistantId(null);
    setEditVisibleState(true);
    setPromptViewMode('edit');
    setEditName(`${assistant.name_i18n?.[localeKey] || assistant.name} (Copy)`);
    setEditDescription(assistant.description_i18n?.[localeKey] || assistant.description || '');
    setEditAvatar(assistant.avatar || '\u{1F916}');
    setEditAvatarPreview(undefined);
    setEditAgent(assistant.agent_id || '');
    resetDefaultConfigState();
    resetSkillEditorState();
    resetDriverProfilesState();
    resetAssistantRoleState();
    initialContextRef.current = '';

    try {
      const { detail, skillsList, autoSkills, mcpServers, driverProfilesResponse, governanceOverview } =
        await loadEditorResources(assistant.id);
      if (loadRequestSeqRef.current !== requestId) {
        return;
      }
      setEditContext(detail.rules.content || '');
      setEditRecommendedPromptsText(resolveLocalizedRecommendedPrompts(detail, localeKey).join('\n'));
      setDefaultModelMode(detail.defaults.model.mode === 'fixed' ? 'fixed' : 'auto');
      setDefaultModelValue(detail.defaults.model.value || '');
      setDefaultPermissionMode(detail.defaults.permission.mode === 'fixed' ? 'fixed' : 'auto');
      setDefaultPermissionValue(detail.defaults.permission.value || '');
      setDefaultThoughtLevelMode(detail.defaults.thought_level.mode === 'fixed' ? 'fixed' : 'auto');
      setDefaultThoughtLevelValue(detail.defaults.thought_level.value || '');
      const nextSkillsMode = detail.defaults.skills.mode === 'fixed' ? 'fixed' : 'auto';
      const nextMcpMode = detail.defaults.mcps.mode === 'fixed' ? 'fixed' : 'auto';
      setDefaultSkillsMode(nextSkillsMode);
      setDefaultMcpMode(nextMcpMode);
      setSelectedMcpIds(nextMcpMode === 'fixed' ? (detail.defaults.mcps.value ?? []) : []);
      setAvailableSkills(skillsList);
      setBuiltinAutoSkills(autoSkills);
      setAvailableMcpServers(mcpServers);
      setSelectedSkills(nextSkillsMode === 'fixed' ? (detail.capabilities.default_skill_ids ?? []) : []);
      setCustomSkills(detail.capabilities.custom_skill_names ?? []);
      setDisabledBuiltinSkills(
        nextSkillsMode === 'fixed' ? (detail.capabilities.default_disabled_builtin_skill_ids ?? []) : []
      );
      const hydratedDrivers = hydrateDriverProfiles(driverProfilesResponse);
      const duplicateDirtyDrivers = new Set<SupportedAssistantDriverId>();
      for (const driverId of SUPPORTED_ASSISTANT_DRIVERS) {
        const draft = hydratedDrivers[driverId];
        if (draft.ruleContent.trim() || draft.defaultModelMode === 'fixed') {
          draft.hasServerProfile = false;
          draft.initialRuleContent = '';
          duplicateDirtyDrivers.add(driverId);
        }
      }
      dirtyDriverIdsRef.current = duplicateDirtyDrivers;
      setDriverDefaultDriver(
        driverProfilesResponse?.defaultDriver || assistantRuntimeKey({ agent: detail.engine.agent })
      );
      setDriverProfiles(hydratedDrivers);
      setSkillGovernanceOverviewSynced(governanceOverview);
      const sourceRole = governanceOverview?.assistants.find((item) => item.assistantId === assistant.id)?.role ?? null;
      assistantRoleRef.current = sourceRole;
      initialAssistantRoleRef.current = null;
      assistantRoleDirtyRef.current = sourceRole !== null;
      setAssistantRoleState(sourceRole);
      updateResourceLoadState({
        status: 'ready',
        mode: 'duplicate',
        assistantId: assistant.id,
        error: null,
      });
    } catch (error) {
      if (loadRequestSeqRef.current !== requestId) {
        return;
      }
      console.error('Failed to load assistant content for duplication:', error);
      setEditContext('');
      resetDefaultConfigState();
      setAvailableSkills([]);
      setBuiltinAutoSkills([]);
      setAvailableMcpServers([]);
      resetSkillEditorState();
      resetDriverProfilesState();
      updateResourceLoadState({
        status: 'error',
        mode: 'duplicate',
        assistantId: assistant.id,
        error: error instanceof Error ? error.message : String(error),
      });
    }
  };

  const persistAssistantRules = useCallback(
    async (assistantId: string, rules: string) => {
      const trimmedRules = rules.trim();
      if (trimmedRules) {
        await ipcBridge.fs.writeAssistantRule.invoke({
          assistant_id: assistantId,
          locale: localeKey,
          content: rules,
        });
        return;
      }

      await ipcBridge.fs.deleteAssistantRule.invoke({ assistant_id: assistantId });
    },
    [localeKey]
  );

  const persistDirtyDriverProfiles = useCallback(
    async (assistantId: string): Promise<boolean> => {
      const dirtyIds = Array.from(dirtyDriverIdsRef.current);
      if (dirtyIds.length === 0) return false;

      let anyDriverRuleChanged = false;
      for (const driverId of dirtyIds) {
        const submittedDraft = driverProfilesRef.current[driverId];
        if (!submittedDraft) continue;

        const submittedRuleContent = submittedDraft.ruleContent;
        const submittedModelMode = submittedDraft.defaultModelMode;
        const submittedModelValue = submittedDraft.defaultModelValue;
        const trimmedRule = submittedRuleContent.trim();
        const trimmedModel = submittedModelValue.trim();
        const ruleChanged = trimmedRule !== submittedDraft.initialRuleContent.trim();

        const isInheritedEmpty = !trimmedRule && submittedModelMode === 'auto';
        if (isInheritedEmpty) {
          if (submittedDraft.hasServerProfile) {
            if (ipcBridge.assistants.deleteDriverProfile?.invoke) {
              await ipcBridge.assistants.deleteDriverProfile.invoke({ id: assistantId, driverId });
            } else if (ipcBridge.assistants.updateDriverProfile?.invoke) {
              await ipcBridge.assistants.updateDriverProfile.invoke({
                id: assistantId,
                driverId,
                ruleContent: null,
                defaultModelMode: 'auto',
                defaultModelValue: null,
              });
            }
          }
          if (ruleChanged) {
            anyDriverRuleChanged = true;
            persistedRuleChangeInSessionRef.current = true;
          }
          const latestDraft = driverProfilesRef.current[driverId];
          const matchesSubmitted =
            latestDraft !== undefined &&
            latestDraft.ruleContent === submittedRuleContent &&
            latestDraft.defaultModelMode === submittedModelMode &&
            latestDraft.defaultModelValue === submittedModelValue;
          if (matchesSubmitted) {
            dirtyDriverIdsRef.current.delete(driverId);
          } else {
            dirtyDriverIdsRef.current.add(driverId);
          }
          setDriverProfiles({
            ...driverProfilesRef.current,
            [driverId]: {
              ...(latestDraft ?? submittedDraft),
              hasServerProfile: false,
              initialRuleContent: '',
            },
          });
          continue;
        }

        if (ipcBridge.assistants.updateDriverProfile?.invoke) {
          await ipcBridge.assistants.updateDriverProfile.invoke({
            id: assistantId,
            driverId,
            ruleContent: trimmedRule ? submittedRuleContent : null,
            defaultModelMode: submittedModelMode,
            defaultModelValue: submittedModelMode === 'fixed' ? trimmedModel : null,
          });
        }
        if (ruleChanged) {
          anyDriverRuleChanged = true;
          persistedRuleChangeInSessionRef.current = true;
        }
        const latestDraft = driverProfilesRef.current[driverId];
        const matchesSubmitted =
          latestDraft !== undefined &&
          latestDraft.ruleContent === submittedRuleContent &&
          latestDraft.defaultModelMode === submittedModelMode &&
          latestDraft.defaultModelValue === submittedModelValue;
        if (matchesSubmitted) {
          dirtyDriverIdsRef.current.delete(driverId);
        } else {
          dirtyDriverIdsRef.current.add(driverId);
        }
        setDriverProfiles({
          ...driverProfilesRef.current,
          [driverId]: {
            ...(latestDraft ?? submittedDraft),
            hasServerProfile: true,
            initialRuleContent: trimmedRule ? submittedRuleContent : '',
          },
        });
      }

      return anyDriverRuleChanged;
    },
    [setDriverProfiles]
  );

  const persistDirtyAssistantRole = useCallback(
    async (assistantId: string): Promise<'skipped' | 'saved' | 'conflict'> => {
      if (!assistantRoleDirtyRef.current || !ipcBridge.skillGovernance?.apply?.invoke) {
        return 'skipped';
      }
      const submittedRole = assistantRoleRef.current;
      let revision = skillGovernanceOverviewRef.current?.revision;
      if (typeof revision !== 'number' && ipcBridge.skillGovernance?.overview?.invoke) {
        const fresh = await ipcBridge.skillGovernance.overview.invoke();
        setSkillGovernanceOverviewSynced(fresh);
        revision = fresh.revision;
      }
      if (typeof revision !== 'number') {
        return 'skipped';
      }

      const sendUpdate = (expectedRevision: number) =>
        ipcBridge.skillGovernance.apply.invoke({
          expectedRevision,
          action: {
            type: 'set_config',
            assistantRoles: { [assistantId]: submittedRole },
          },
        });

      const handleRoleConflictRefresh = async (conflictKind: 'revision_conflict' | 'assistant_conflict') => {
        if (!ipcBridge.skillGovernance?.overview?.invoke) {
          return 'conflict' as const;
        }
        const fresh = await ipcBridge.skillGovernance.overview.invoke();
        setSkillGovernanceOverviewSynced(fresh);
        const serverRole = fresh.assistants.find((item) => item.assistantId === assistantId)?.role ?? null;
        if (conflictKind === 'revision_conflict' && serverRole === initialAssistantRoleRef.current) {
          try {
            await sendUpdate(fresh.revision);
            return 'saved' as const;
          } catch (retryError) {
            const retryKind = classifySkillGovernanceError(retryError);
            if (retryKind !== 'revision_conflict' && retryKind !== 'assistant_conflict') {
              throw retryError;
            }
            const latest = await ipcBridge.skillGovernance.overview.invoke();
            setSkillGovernanceOverviewSynced(latest);
            const latestRole = latest.assistants.find((item) => item.assistantId === assistantId)?.role ?? null;
            initialAssistantRoleRef.current = latestRole;
            assistantRoleDirtyRef.current = assistantRoleRef.current !== latestRole;
            message.warning(
              t('settings.skillGovernance.assistantRoleConflictWarning', {
                role: getAssistantRoleLabel(latestRole, t),
                defaultValue:
                  'Assistant settings were saved, but the role was changed elsewhere to "{{role}}". Your draft was kept — review and save again to confirm.',
              })
            );
            await swrMutate(SKILL_GOVERNANCE_OVERVIEW_SWR_KEY);
            return 'conflict' as const;
          }
        }

        // Another client changed this assistant's role (or assistant definitions conflicted):
        // preserve the user's draft and ask them to review and re-confirm rather than silently overwriting.
        initialAssistantRoleRef.current = serverRole;
        assistantRoleDirtyRef.current = assistantRoleRef.current !== serverRole;
        message.warning(
          t('settings.skillGovernance.assistantRoleConflictWarning', {
            role: getAssistantRoleLabel(serverRole, t),
            defaultValue:
              'Assistant settings were saved, but the role was changed elsewhere to "{{role}}". Your draft was kept — review and save again to confirm.',
          })
        );
        await swrMutate(SKILL_GOVERNANCE_OVERVIEW_SWR_KEY);
        return 'conflict' as const;
      };

      try {
        await sendUpdate(revision);
      } catch (error) {
        const conflictKind = classifySkillGovernanceError(error);
        if (conflictKind === 'revision_conflict' || conflictKind === 'assistant_conflict') {
          const outcome = await handleRoleConflictRefresh(conflictKind);
          if (outcome === 'conflict') {
            return 'conflict';
          }
        } else {
          throw error;
        }
      }

      initialAssistantRoleRef.current = submittedRole;
      if (assistantRoleRef.current === submittedRole) {
        assistantRoleDirtyRef.current = false;
      }
      await swrMutate(SKILL_GOVERNANCE_OVERVIEW_SWR_KEY);
      return 'saved';
    },
    [message, setSkillGovernanceOverviewSynced, t]
  );

  const handleSave = async () => {
    if (isSavingRef.current) {
      return;
    }
    isSavingRef.current = true;
    setIsSaving(true);
    try {
      const currentLoadState = resourceLoadStateRef.current;
      const resumedCreatedId = createdAssistantIdRef.current;
      if (!isCreating) {
        const targetId = resumedCreatedId ?? activeAssistant?.id ?? null;
        if (
          !targetId ||
          currentLoadState.status !== 'ready' ||
          currentLoadState.mode !== 'edit' ||
          currentLoadState.assistantId !== targetId
        ) {
          message.error(t('common.failed', { defaultValue: 'Failed' }));
          return;
        }
      } else if (
        !resumedCreatedId &&
        ((currentLoadState.mode === 'duplicate' && currentLoadState.status !== 'ready') ||
          currentLoadState.status === 'error')
      ) {
        message.error(t('common.failed', { defaultValue: 'Failed' }));
        return;
      }

      if (!editName.trim()) {
        message.error(t('settings.assistantNameRequired', { defaultValue: 'Assistant name is required' }));
        return;
      }

      if (defaultModelMode === 'fixed' && !defaultModelValue.trim()) {
        message.error(
          t('settings.assistantDefaultModelRequired', {
            defaultValue: 'Please choose a default model when using a fixed value.',
          })
        );
        return;
      }

      if (defaultPermissionMode === 'fixed' && !defaultPermissionValue.trim()) {
        message.error(
          t('settings.assistantDefaultPermissionRequired', {
            defaultValue: 'Please choose a default permission when using a fixed value.',
          })
        );
        return;
      }

      if (defaultThoughtLevelMode === 'fixed' && !defaultThoughtLevelValue.trim()) {
        message.error(
          t('settings.assistantDefaultThoughtLevelRequired', {
            defaultValue: 'Please choose a default thought level when using a fixed value.',
          })
        );
        return;
      }

      for (const driverId of dirtyDriverIdsRef.current) {
        const draft = driverProfilesRef.current[driverId];
        if (draft && draft.defaultModelMode === 'fixed' && !draft.defaultModelValue.trim()) {
          message.error(
            t('settings.assistantDriverProfileModelRequired', {
              defaultValue: 'Please choose a default model when using a fixed model for a driver.',
            })
          );
          return;
        }
      }

      if (pendingSkills.length > 0) {
        const skillsToImport = pendingSkills.filter(
          (pending) => !availableSkills.some((available) => available.name === pending.name)
        );

        for (const pendingSkill of skillsToImport) {
          try {
            await ipcBridge.fs.importSkills.invoke({ skill_path: pendingSkill.path });
          } catch (error) {
            console.error(`Failed to import skill "${pendingSkill.name}":`, error);
            message.error(getSkillImportErrorMessage(error, t));
            return;
          }
        }

        if (skillsToImport.length > 0) {
          const skillsList = await ipcBridge.fs.listAvailableSkills.invoke();
          setAvailableSkills(skillsList);
        }
      }

      const pendingSkillNames = pendingSkills.map((skill) => skill.name);
      const finalCustomSkills = Array.from(new Set([...customSkills, ...pendingSkillNames]));
      const recommendedPrompts = editRecommendedPromptsText
        .split('\n')
        .map((prompt) => prompt.trim())
        .filter(Boolean);
      const defaults = {
        model:
          defaultModelMode === 'fixed'
            ? { mode: 'fixed', value: defaultModelValue.trim() }
            : { mode: defaultModelMode },
        permission:
          defaultPermissionMode === 'fixed'
            ? { mode: 'fixed', value: defaultPermissionValue.trim() }
            : { mode: defaultPermissionMode },
        thought_level:
          defaultThoughtLevelMode === 'fixed'
            ? { mode: 'fixed', value: defaultThoughtLevelValue.trim() }
            : { mode: defaultThoughtLevelMode },
        skills: { mode: defaultSkillsMode, value: selectedSkills },
        mcps: { mode: defaultMcpMode, value: selectedMcpIds },
      };

      if (isCreating && !resumedCreatedId) {
        const createRequest: CreateAssistantRequest = {
          name: editName,
          description: editDescription || undefined,
          avatar: editAvatar || undefined,
          agent_id: editAgent || undefined,
          enabled_skills: selectedSkills,
          custom_skill_names: finalCustomSkills,
          disabled_builtin_skills: disabledBuiltinSkills,
          recommended_prompts: recommendedPrompts,
          defaults,
        };
        const created = await ipcBridge.assistants.create.invoke(createRequest);
        // Immediately lock in the created ID and transition into edit mode before persisting rules
        // or per-driver profiles so any partial failure retries against the same assistant instead
        // of calling create() a second time.
        setCreatedAssistantIdSynced(created.id);
        setActiveAssistantId(created.id);
        setIsCreating(false);
        updateResourceLoadState({
          status: 'ready',
          mode: 'edit',
          assistantId: created.id,
          error: null,
        });

        let rolePersistOutcome: 'skipped' | 'saved' | 'conflict' = 'skipped';
        try {
          await persistAssistantRules(created.id, editContext);
          initialContextRef.current = editContext;
          await persistDirtyDriverProfiles(created.id);
          rolePersistOutcome = await persistDirtyAssistantRole(created.id);
        } catch (postCreateError) {
          await refreshAssistantCatalog().catch(() => {});
          throw postCreateError;
        }

        await refreshAssistantCatalog();
        await refreshAssistantDetailCaches(created.id);
        if (ipcBridge.skillGovernance?.overview?.invoke) {
          await swrMutate(SKILL_GOVERNANCE_OVERVIEW_SWR_KEY);
        }
        if (rolePersistOutcome === 'conflict') {
          persistedRuleChangeInSessionRef.current = false;
          setPendingSkills([]);
          return;
        }
        message.success(t('common.createSuccess', { defaultValue: 'Created successfully' }));
      } else {
        const targetId = resumedCreatedId ?? activeAssistant?.id ?? null;
        if (!targetId) return;
        const targetAssistant = activeAssistant?.id === targetId ? activeAssistant : null;

        let updateRequest: UpdateAssistantRequest;
        if (isBuiltinAssistant(targetAssistant)) {
          updateRequest = {
            id: targetId,
            agent_id: editAgent || undefined,
            enabled_skills: selectedSkills,
            custom_skill_names: finalCustomSkills,
            disabled_builtin_skills: disabledBuiltinSkills,
            defaults,
          };
        } else if (isGeneratedAssistant(targetAssistant)) {
          updateRequest = {
            id: targetId,
            description: editDescription || undefined,
            enabled_skills: selectedSkills,
            custom_skill_names: finalCustomSkills,
            disabled_builtin_skills: disabledBuiltinSkills,
            recommended_prompts: recommendedPrompts,
            defaults,
          };
        } else {
          updateRequest = {
            id: targetId,
            name: editName,
            description: editDescription || undefined,
            avatar: editAvatar || undefined,
            agent_id: editAgent || undefined,
            enabled_skills: selectedSkills,
            custom_skill_names: finalCustomSkills,
            disabled_builtin_skills: disabledBuiltinSkills,
            recommended_prompts: recommendedPrompts,
            defaults,
          };
        }
        await ipcBridge.assistants.update.invoke(updateRequest);

        if (!isBuiltinAssistant(targetAssistant)) {
          const submittedContext = editContext;
          const defaultRulesChanged = submittedContext !== initialContextRef.current;
          await persistAssistantRules(targetId, submittedContext);
          if (defaultRulesChanged) {
            persistedRuleChangeInSessionRef.current = true;
            initialContextRef.current = submittedContext;
          }
        }
        const driverRulesChanged = await persistDirtyDriverProfiles(targetId);
        const rolePersistOutcome = await persistDirtyAssistantRole(targetId);

        if (resumedCreatedId) {
          setActiveAssistantId(targetId);
        }
        await refreshAssistantCatalog();
        await refreshAssistantDetailCaches(targetId);
        if (ipcBridge.skillGovernance?.overview?.invoke) {
          await swrMutate(SKILL_GOVERNANCE_OVERVIEW_SWR_KEY);
        }
        emitter.emit('chat.history.refresh');
        if (rolePersistOutcome === 'conflict') {
          persistedRuleChangeInSessionRef.current = false;
          setPendingSkills([]);
          return;
        }
        if (persistedRuleChangeInSessionRef.current || driverRulesChanged) {
          message.success(
            t('settings.assistantRulesSavedTeamSyncHint', {
              defaultValue: 'Saved. You can apply the latest rules in existing teams with one click.',
            })
          );
        } else {
          message.success(t('common.saveSuccess', { defaultValue: 'Saved successfully' }));
        }
        persistedRuleChangeInSessionRef.current = false;
      }

      persistedRuleChangeInSessionRef.current = false;
      if (dirtyDriverIdsRef.current.size === 0) {
        setCreatedAssistantIdSynced(null);
        setEditVisibleState(false);
        setPendingSkills([]);
      }
    } catch (error) {
      console.error('Failed to save assistant:', error);
      message.error(t('common.failed', { defaultValue: 'Failed' }));
    } finally {
      isSavingRef.current = false;
      setIsSaving(false);
    }
  };

  const handleDeleteClick = () => {
    if (!activeAssistant) return;

    if (activeAssistant?.source !== 'user') {
      message.warning(t('settings.cannotDeleteBuiltin', { defaultValue: 'Cannot delete builtin assistants' }));
      return;
    }

    setDeleteConfirmVisible(true);
  };

  const handleDeleteRequest = (assistant: AssistantListItem) => {
    setActiveAssistantId(assistant.id);

    if (assistant.source !== 'user') {
      message.warning(t('settings.cannotDeleteBuiltin', { defaultValue: 'Cannot delete builtin assistants' }));
      return;
    }

    setDeleteConfirmVisible(true);
  };

  const handleDeleteConfirm = async () => {
    if (!activeAssistant) return;

    try {
      await ipcBridge.assistants.delete.invoke({ id: activeAssistant.id });
      await refreshAssistantCatalog();
      setDeleteConfirmVisible(false);
      setEditVisible(false);
      message.success(t('common.success', { defaultValue: 'Success' }));
    } catch (error) {
      console.error('Failed to delete assistant:', error);
      message.error(t('common.failed', { defaultValue: 'Failed' }));
    }
  };

  const handleToggleEnabled = async (assistant: AssistantListItem, enabled: boolean) => {
    const previousOrder = selectableAssistants(assistants, assistantOrder).map((item) => item.id);
    const nextOrder = assistantOrderAfterToggle(assistants, assistantOrder, assistant.id, enabled);
    let orderPersisted = false;

    try {
      await swrMutate(
        'assistants.list',
        (previousAssistants: Assistant[] | undefined) =>
          previousAssistants?.map((existingAssistant) =>
            existingAssistant.id === assistant.id ? { ...existingAssistant, enabled } : existingAssistant
          ),
        { revalidate: false }
      );
      await setAssistantOrder(nextOrder);
      orderPersisted = true;
      await ipcBridge.assistants.setState.invoke({ id: assistant.id, enabled });
      await refreshAssistantCatalog();
      await refreshAssistantDetailCaches(assistant.id);
    } catch (error) {
      console.error('Failed to toggle assistant:', error);
      if (orderPersisted) {
        try {
          await setAssistantOrder(previousOrder);
        } catch (rollbackError) {
          console.error('Failed to restore assistant order after toggle failure:', rollbackError);
        }
      }
      await swrMutate('assistants.list');
      message.error(t('common.failed', { defaultValue: 'Failed' }));
    }
  };

  return {
    editVisible,
    setEditVisible,
    editName,
    setEditName,
    editDescription,
    setEditDescription,
    editContext,
    setEditContext,
    editAvatar,
    setEditAvatar,
    editAvatarPreview,
    setEditAvatarPreview,
    editAgent,
    setEditAgent,
    editRecommendedPromptsText,
    setEditRecommendedPromptsText,
    defaultModelMode,
    setDefaultModelMode,
    defaultModelValue,
    setDefaultModelValue,
    defaultPermissionMode,
    setDefaultPermissionMode,
    defaultPermissionValue,
    setDefaultPermissionValue,
    defaultThoughtLevelMode,
    setDefaultThoughtLevelMode,
    defaultThoughtLevelValue,
    setDefaultThoughtLevelValue,
    defaultSkillsMode,
    setDefaultSkillsMode,
    defaultMcpMode,
    setDefaultMcpMode,
    availableMcpServers,
    selectedMcpIds,
    setSelectedMcpIds,
    isCreating,
    deleteConfirmVisible,
    setDeleteConfirmVisible,
    promptViewMode,
    setPromptViewMode,
    availableSkills,
    setAvailableSkills,
    customSkills,
    setCustomSkills,
    selectedSkills,
    setSelectedSkills,
    pendingSkills,
    setPendingSkills,
    deletePendingSkillName,
    setDeletePendingSkillName,
    deleteCustomSkillName,
    setDeleteCustomSkillName,
    builtinAutoSkills,
    disabledBuiltinSkills,
    setDisabledBuiltinSkills,
    skillGovernanceAvailable: skillGovernanceOverview !== null,
    assistantRole,
    setAssistantRole,
    assistantRoleTemplate:
      assistantRole && skillGovernanceOverview ? skillGovernanceOverview.roleTemplates[assistantRole] : null,
    assistantRoleTemplateEffectiveSkills:
      assistantRole && skillGovernanceOverview
        ? resolveRoleTemplateEffectiveSkills(
            skillGovernanceOverview.roleTemplates[assistantRole],
            skillGovernanceOverview.skills
          )
        : [],
    alignToRoleTemplate,
    driverDefaultDriver,
    driverProfiles,
    setDriverProfileRule,
    setDriverProfileModelMode,
    setDriverProfileModelValue,
    resetDriverProfile,
    createdAssistantId,
    hasVerifiedSaveTarget,
    isSaving,
    readyAssistantId,
    isLoadingEditorResources,
    editorLoadError,
    isEditorReady,
    handleEdit,
    handleCreate,
    handleDuplicate,
    handleSave,
    handleDeleteClick,
    handleDeleteRequest,
    handleDeleteConfirm,
    handleToggleEnabled,
  };
};
