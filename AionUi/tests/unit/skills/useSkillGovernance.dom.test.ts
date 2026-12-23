/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React from 'react';
import { act, renderHook, waitFor } from '@testing-library/react';
import { SWRConfig } from 'swr';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { SkillGovernanceOverview } from '@/common/types/skillGovernance';

const {
  overviewInvoke,
  previewInvoke,
  applyInvoke,
  rollbackInvoke,
  refreshSuggestionsInvoke,
  coldStandbyInvoke,
  swrMutateMock,
  messageWarningMock,
} = vi.hoisted(() => ({
  overviewInvoke: vi.fn(),
  previewInvoke: vi.fn(),
  applyInvoke: vi.fn(),
  rollbackInvoke: vi.fn(),
  refreshSuggestionsInvoke: vi.fn(),
  coldStandbyInvoke: vi.fn(),
  swrMutateMock: vi.fn(),
  messageWarningMock: vi.fn(),
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    skillGovernance: {
      overview: { invoke: overviewInvoke },
      preview: { invoke: previewInvoke },
      apply: { invoke: applyInvoke },
      rollback: { invoke: rollbackInvoke },
      refreshSuggestions: { invoke: refreshSuggestionsInvoke },
      coldStandby: { invoke: coldStandbyInvoke },
    },
  },
}));

vi.mock('swr', async (importOriginal) => {
  const actual = await importOriginal<typeof import('swr')>();
  return {
    ...actual,
    mutate: (...args: unknown[]) => swrMutateMock(...args),
  };
});

vi.mock('@arco-design/web-react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@arco-design/web-react')>();
  return {
    ...actual,
    Message: {
      ...actual.Message,
      warning: messageWarningMock,
    },
  };
});

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: Record<string, unknown>) => {
      const template = typeof options?.defaultValue === 'string' ? options.defaultValue : key;
      return template.replace(/\{\{(\w+)\}\}/g, (_, k: string) => String(options?.[k] ?? ''));
    },
    i18n: { language: 'en-US' },
  }),
}));

import {
  SKILL_GOVERNANCE_OVERVIEW_SWR_KEY,
  SKILL_GOVERNANCE_RELATED_SWR_KEYS,
  classifySkillGovernanceError,
  extractUndoConflicts,
  isAssistantConflictError,
  isNoBackupError,
  isRevisionConflictError,
  isUndoConflictError,
  useSkillGovernance,
} from '@/renderer/hooks/skills/useSkillGovernance';
import {
  computeTemplateDiff,
  estimateRoleTemplatePromptChars,
  resolveSkillUsageBadge,
  resolveUsedByAssistants,
} from '@/renderer/pages/settings/SkillsSettings/skillGovernanceHelpers';

const sampleOverview: SkillGovernanceOverview = {
  revision: 12,
  settings: { observationDays: 21 },
  indexFixedChars: 312,
  skills: [
    {
      name: 'ast-grep',
      description: 'Structural code search.',
      source: 'custom',
      isBuiltin: false,
      isAutoInject: false,
      tier: 'role',
      tierSource: 'default',
      promptCost: {
        rawDescriptionChars: 23,
        injectedDescriptionChars: 23,
        indexLineChars: 40,
        truncated: false,
      },
      usage30d: {
        status: 'ok',
        runtimeSessions: 5,
        runtimeShowCount: 6,
        runtimeCatCount: 2,
        memorySessions: 3,
        observedActiveDays: 4,
        lastUsedAt: 1797870000000,
        ageDays: 40,
        observationDays: 21,
        silentReadsUnobserved: true,
      },
      usedByAssistantIds: ['a-auto', 'a-fixed'],
      usedByDisabledAssistantCount: 0,
      canArchiveToExtra: false,
      archiveBlockers: ['STILL_ATTACHED'],
    },
    {
      name: 'cron',
      description: 'Auto injected cron.',
      source: 'builtin',
      isBuiltin: true,
      isAutoInject: true,
      tier: 'core',
      tierSource: 'default',
      promptCost: {
        rawDescriptionChars: 19,
        injectedDescriptionChars: 19,
        indexLineChars: 35,
        truncated: false,
      },
      usage30d: {
        status: 'observing',
        runtimeSessions: 0,
        runtimeShowCount: 0,
        runtimeCatCount: 0,
        memorySessions: 0,
        observedActiveDays: 0,
        lastUsedAt: null,
        ageDays: 8,
        observationDays: 21,
        silentReadsUnobserved: true,
      },
      usedByAssistantIds: ['a-auto'],
      usedByDisabledAssistantCount: 0,
      canArchiveToExtra: false,
      archiveBlockers: ['BUILTIN_SKILL'],
    },
  ],
  roleTemplates: {
    controller: { skills: ['ast-grep'], disabledAutoInjectSkills: [] },
    executor: { skills: ['ast-grep'], disabledAutoInjectSkills: ['cron'] },
    scout: { skills: [], disabledAutoInjectSkills: [] },
    specialist: { skills: [], disabledAutoInjectSkills: [] },
  },
  assistants: [
    {
      assistantId: 'a-auto',
      name: 'Auto Helper',
      source: 'builtin',
      enabled: true,
      role: 'controller',
      skillsMode: 'auto',
      effectiveSkills: ['ast-grep', 'cron'],
      templateDiff: { added: [], removed: [] },
    },
    {
      assistantId: 'a-fixed',
      name: 'Fixed Coder',
      source: 'user',
      enabled: true,
      role: 'executor',
      skillsMode: 'fixed',
      effectiveSkills: ['ast-grep'],
      templateDiff: { added: [], removed: [] },
    },
  ],
  auditSnapshot: null,
  lastBackup: {
    backupId: 'bk-1',
    createdAt: 1797871000000,
    summary: 'Synced executor role',
    canRollback: true,
  },
  dormantExtras: [],
};

const createWrapper = () => {
  return ({ children }: { children: React.ReactNode }) =>
    React.createElement(SWRConfig, { value: { provider: () => new Map(), dedupingInterval: 0 } }, children);
};

describe('useSkillGovernance', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    overviewInvoke.mockResolvedValue(sampleOverview);
    swrMutateMock.mockResolvedValue(undefined);
  });

  it('loads overview via SWR and sends expectedRevision on preview and apply while revalidating related keys', async () => {
    previewInvoke.mockResolvedValue({
      revision: 12,
      planDigest: 'digest-1',
      affectedAssistants: [],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: -40,
    });
    applyInvoke.mockResolvedValue({
      revision: 13,
      operationId: 'op-1',
      backupId: 'bk-2',
      updatedAssistantIds: ['a-fixed'],
      skippedSuggestions: [],
      warnings: [],
    });

    const { result } = renderHook(() => useSkillGovernance(), { wrapper: createWrapper() });

    await waitFor(() => expect(result.current.overview?.revision).toBe(12));
    expect(overviewInvoke).toHaveBeenCalledTimes(1);

    const action = {
      type: 'sync_role' as const,
      role: 'executor' as const,
      skills: ['ast-grep'],
      disabledAutoInjectSkills: ['cron'],
      syncMode: 'preserve_overrides' as const,
    };

    await act(async () => {
      await result.current.previewAction(action);
    });
    expect(previewInvoke).toHaveBeenCalledWith({ expectedRevision: 12, action });

    await act(async () => {
      await result.current.applyAction(action);
    });
    expect(applyInvoke).toHaveBeenCalledWith({ expectedRevision: 12, action });

    for (const key of SKILL_GOVERNANCE_RELATED_SWR_KEYS) {
      expect(swrMutateMock).toHaveBeenCalledWith(key);
    }
  });

  it('auto-refreshes overview and warns on 409 revision conflict', async () => {
    const conflictError = Object.assign(new Error('revision conflict'), {
      name: 'BackendHttpError',
      status: 409,
      code: 'SKILL_GOVERNANCE_REVISION_CONFLICT',
    });
    applyInvoke.mockRejectedValueOnce(conflictError);

    const { result } = renderHook(() => useSkillGovernance(), { wrapper: createWrapper() });
    await waitFor(() => expect(result.current.overview?.revision).toBe(12));

    let caught: unknown;
    await act(async () => {
      try {
        await result.current.applyAction({ type: 'set_config', observationDays: 14 });
      } catch (err) {
        caught = err;
      }
    });

    expect(isRevisionConflictError(caught)).toBe(true);
    expect(isUndoConflictError(caught)).toBe(false);
    expect(messageWarningMock).toHaveBeenCalledTimes(1);
    expect(swrMutateMock).toHaveBeenCalledWith(SKILL_GOVERNANCE_OVERVIEW_SWR_KEY);
  });

  it('preserves structured conflicts on 409 SKILL_GOVERNANCE_UNDO_CONFLICT without swallowing error', async () => {
    const undoConflictError = Object.assign(new Error('undo conflict'), {
      name: 'BackendHttpError',
      status: 409,
      code: 'SKILL_GOVERNANCE_UNDO_CONFLICT',
      details: {
        conflicts: [{ assistantId: 'a-fixed', name: 'Fixed Coder', reason: 'modified_after_apply' }],
      },
    });
    rollbackInvoke.mockRejectedValueOnce(undoConflictError);

    const { result } = renderHook(() => useSkillGovernance(), { wrapper: createWrapper() });
    await waitFor(() => expect(result.current.overview?.revision).toBe(12));

    let caught: unknown;
    await act(async () => {
      try {
        await result.current.rollback();
      } catch (err) {
        caught = err;
      }
    });

    expect(isUndoConflictError(caught)).toBe(true);
    expect(isRevisionConflictError(caught)).toBe(false);
    expect(extractUndoConflicts(caught)).toEqual([
      { assistantId: 'a-fixed', name: 'Fixed Coder', reason: 'modified_after_apply' },
    ]);
    expect(swrMutateMock).toHaveBeenCalledWith(SKILL_GOVERNANCE_OVERVIEW_SWR_KEY);
  });

  it('recognizes SKILL_GOVERNANCE_ASSISTANT_CONFLICT and SKILL_GOVERNANCE_NO_BACKUP with refresh warning (A1)', async () => {
    const assistantConflictError = Object.assign(new Error('assistant conflict'), {
      name: 'BackendHttpError',
      status: 409,
      code: 'SKILL_GOVERNANCE_ASSISTANT_CONFLICT',
    });
    const noBackupError = Object.assign(new Error('no backup'), {
      name: 'BackendHttpError',
      status: 409,
      code: 'SKILL_GOVERNANCE_NO_BACKUP',
    });
    applyInvoke.mockRejectedValueOnce(assistantConflictError);
    rollbackInvoke.mockRejectedValueOnce(noBackupError);

    const { result } = renderHook(() => useSkillGovernance(), { wrapper: createWrapper() });
    await waitFor(() => expect(result.current.overview?.revision).toBe(12));

    let caughtAssistant: unknown;
    await act(async () => {
      try {
        await result.current.applyAction({ type: 'set_config', observationDays: 18 });
      } catch (err) {
        caughtAssistant = err;
      }
    });
    expect(isAssistantConflictError(caughtAssistant)).toBe(true);
    expect(classifySkillGovernanceError(caughtAssistant)).toBe('assistant_conflict');
    expect(messageWarningMock).toHaveBeenCalledTimes(1);
    expect(swrMutateMock).toHaveBeenCalledWith(SKILL_GOVERNANCE_OVERVIEW_SWR_KEY);

    let caughtNoBackup: unknown;
    await act(async () => {
      try {
        await result.current.rollback({ expectedRevision: 12 });
      } catch (err) {
        caughtNoBackup = err;
      }
    });
    expect(isNoBackupError(caughtNoBackup)).toBe(true);
    expect(classifySkillGovernanceError(caughtNoBackup)).toBe('no_backup');
    expect(messageWarningMock).toHaveBeenCalledTimes(2);
  });

  it('does not revalidate assistant lists on coldStandby dryRun but revalidates on real archive', async () => {
    coldStandbyInvoke.mockResolvedValue({
      dryRun: true,
      revision: 12,
      skillName: 'ast-grep',
      location: 'primary',
      blockers: ['STILL_ATTACHED'],
      cliTargets: [],
    });

    const { result } = renderHook(() => useSkillGovernance(), { wrapper: createWrapper() });
    await waitFor(() => expect(result.current.overview?.revision).toBe(12));

    await act(async () => {
      await result.current.coldStandby({ action: 'archive', skillName: 'ast-grep', dryRun: true });
    });
    expect(coldStandbyInvoke).toHaveBeenCalledWith({
      expectedRevision: 12,
      action: 'archive',
      skillName: 'ast-grep',
      dryRun: true,
    });
    expect(swrMutateMock).not.toHaveBeenCalledWith('assistants.list');

    coldStandbyInvoke.mockResolvedValueOnce({
      dryRun: false,
      revision: 13,
      skillName: 'ast-grep',
      location: 'extra',
      blockers: [],
      cliTargets: [],
    });

    await act(async () => {
      await result.current.coldStandby({ action: 'archive', skillName: 'ast-grep', dryRun: false });
    });
    for (const key of SKILL_GOVERNANCE_RELATED_SWR_KEYS) {
      expect(swrMutateMock).toHaveBeenCalledWith(key);
    }
  });
});

describe('skillGovernanceHelpers', () => {
  it('resolves all 5 usage badge states accurately including Core exempt and runtime active override', () => {
    expect(resolveSkillUsageBadge(sampleOverview.skills[0]!.usage30d, null).kind).toBe('active');
    expect(
      resolveSkillUsageBadge(
        {
          ...sampleOverview.skills[0]!.usage30d,
          status: 'insufficient_data',
          runtimeSessions: 2,
          memorySessions: 0,
        },
        null
      ).kind
    ).toBe('active');
    expect(
      resolveSkillUsageBadge(
        {
          ...sampleOverview.skills[0]!.usage30d,
          status: 'exempt',
          runtimeSessions: 0,
          memorySessions: 0,
          lastUsedAt: 0,
        },
        null
      ).kind
    ).toBe('exempt');
    expect(resolveSkillUsageBadge(sampleOverview.skills[1]!.usage30d, null)).toMatchObject({
      kind: 'observing',
      ageDays: 8,
      observationDays: 21,
    });
    expect(
      resolveSkillUsageBadge(
        { ...sampleOverview.skills[0]!.usage30d, status: 'insufficient_data', runtimeSessions: 0, memorySessions: 0 },
        null
      ).kind
    ).toBe('insufficient_data');
    expect(
      resolveSkillUsageBadge(
        { ...sampleOverview.skills[0]!.usage30d, status: 'ok', runtimeSessions: 0, memorySessions: 0, ageDays: 40 },
        {
          runId: 'r1',
          generatedAt: '2026-12-22T06:30:00+09:00',
          stale: false,
          coverage: { runtimeLedger: true, memoryComplete: true, gaps: [] },
          suggestions: [],
        }
      ).kind
    ).toBe('low');
    expect(
      resolveSkillUsageBadge(
        { ...sampleOverview.skills[0]!.usage30d, status: 'ok', runtimeSessions: 0, memorySessions: 0, ageDays: 40 },
        {
          runId: 'r1',
          generatedAt: '2026-12-22T06:30:00+09:00',
          stale: false,
          coverage: { runtimeLedger: true, memoryComplete: false, gaps: ['index_missing'] },
          suggestions: [],
        }
      ).kind
    ).toBe('insufficient_data');
    expect(
      resolveSkillUsageBadge(
        { ...sampleOverview.skills[0]!.usage30d, status: 'ok', runtimeSessions: 0, memorySessions: 0, ageDays: 40 },
        {
          runId: 'r2',
          generatedAt: '2026-12-22T06:30:00+09:00',
          stale: false,
          coverage: { runtimeLedger: false, memoryComplete: true, gaps: ['runtime_ledger_missing'] },
          suggestions: [],
        }
      ).kind
    ).toBe('insufficient_data');
  });

  it('estimates role template prompt characters including auto-inject minus disabledAutoInjectSkills', () => {
    expect(estimateRoleTemplatePromptChars(sampleOverview.roleTemplates.controller, sampleOverview.skills, 312)).toBe(
      312 + 40 + 35
    );
    expect(estimateRoleTemplatePromptChars(sampleOverview.roleTemplates.executor, sampleOverview.skills, 312)).toBe(
      312 + 40
    );
  });

  it('computes template diff cleanly and resolves authoritative auto-mode used-by assistants', () => {
    expect(computeTemplateDiff(['ast-grep', 'tdd'], ['ast-grep', 'cron'])).toEqual({
      added: ['tdd'],
      removed: ['cron'],
    });

    const resolved = resolveUsedByAssistants(
      'ast-grep',
      [
        { id: 'a-auto', name: 'Auto Helper', source: 'builtin', enabled_skills: [], custom_skill_names: [] } as never,
        {
          id: 'a-fixed',
          name: 'Fixed Coder',
          source: 'user',
          enabled_skills: ['ast-grep'],
          custom_skill_names: [],
        } as never,
      ],
      sampleOverview.skills[0],
      sampleOverview.assistants
    );
    expect(resolved.map((a) => a.id)).toEqual(['a-auto', 'a-fixed']);
  });
});
