/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React from 'react';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type {
  SkillGovernanceColdStandbyResponse,
  SkillGovernanceOverview,
  SkillGovernancePreviewResponse,
} from '@/common/types/skillGovernance';

const messageMocks = vi.hoisted(() => ({
  success: vi.fn(),
  error: vi.fn(),
  warning: vi.fn(),
  info: vi.fn(),
}));

vi.mock('@arco-design/web-react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@arco-design/web-react')>();
  return {
    ...actual,
    Message: {
      ...actual.Message,
      success: messageMocks.success,
      error: messageMocks.error,
      warning: messageMocks.warning,
      info: messageMocks.info,
    },
  };
});

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (k: string, options?: Record<string, unknown>) => {
      const template = typeof options?.defaultValue === 'string' ? options.defaultValue : k;
      return template.replace(/\{\{(\w+)\}\}/g, (_, key: string) => String(options?.[key] ?? ''));
    },
    i18n: { language: 'en-US' },
  }),
}));

import SkillColdStandbyModal from '@/renderer/pages/settings/SkillsSettings/SkillColdStandbyModal';
import SkillRoleMatrixTab from '@/renderer/pages/settings/SkillsSettings/SkillRoleMatrixTab';
import SkillSuggestionsDrawer from '@/renderer/pages/settings/SkillsSettings/SkillSuggestionsDrawer';

function createDeferred<T>() {
  let resolve!: (val: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

const overviewFixture: SkillGovernanceOverview = {
  revision: 15,
  settings: { observationDays: 21 },
  indexFixedChars: 300,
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
        indexLineChars: 50,
        truncated: false,
      },
      usage30d: {
        status: 'ok',
        runtimeSessions: 3,
        runtimeShowCount: 4,
        runtimeCatCount: 0,
        memorySessions: 2,
        observedActiveDays: 3,
        lastUsedAt: 1797870000000,
        ageDays: 45,
        observationDays: 21,
        silentReadsUnobserved: true,
      },
      usedByAssistantIds: ['a-exec', 'b-ctrl'],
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
        indexLineChars: 40,
        truncated: false,
      },
      usage30d: {
        status: 'ok',
        runtimeSessions: 1,
        runtimeShowCount: 1,
        runtimeCatCount: 0,
        memorySessions: 0,
        observedActiveDays: 1,
        lastUsedAt: 1797870000000,
        ageDays: 60,
        observationDays: 21,
        silentReadsUnobserved: true,
      },
      usedByAssistantIds: ['b-ctrl'],
      usedByDisabledAssistantCount: 0,
      canArchiveToExtra: false,
      archiveBlockers: ['BUILTIN_SKILL'],
    },
  ],
  roleTemplates: {
    controller: { skills: [], disabledAutoInjectSkills: [] },
    executor: { skills: ['ast-grep'], disabledAutoInjectSkills: ['cron'] },
    scout: { skills: [], disabledAutoInjectSkills: [] },
    specialist: { skills: [], disabledAutoInjectSkills: [] },
  },
  assistants: [
    {
      assistantId: 'b-ctrl',
      name: 'Lead Builtin',
      source: 'builtin',
      enabled: true,
      role: 'controller',
      skillsMode: 'auto',
      effectiveSkills: ['ast-grep', 'cron'],
      templateDiff: { added: ['ast-grep'], removed: [] },
    },
    {
      assistantId: 'a-exec',
      name: 'Coder One',
      source: 'user',
      enabled: true,
      role: 'executor',
      skillsMode: 'fixed',
      effectiveSkills: ['ast-grep'],
      templateDiff: { added: [], removed: [] },
    },
    {
      assistantId: 'a-unassigned',
      name: 'Helper Free',
      source: 'user',
      enabled: true,
      role: null,
      skillsMode: 'fixed',
      effectiveSkills: [],
      templateDiff: { added: [], removed: [] },
    },
  ],
  auditSnapshot: {
    runId: 'gov-daily-20261222',
    generatedAt: '2026-12-22T06:30:10+09:00',
    stale: false,
    coverage: { runtimeLedger: true, memoryComplete: true, gaps: [] },
    suggestions: [
      {
        id: 'sug-demote-old',
        skillName: 'old-skill',
        action: 'demote_to_dormant',
        reason: 'unused_30d',
        estimatedSavedChars: 160,
        affectedAssistantIds: ['a-exec'],
        canSuggestArchive: true,
      },
    ],
  },
  lastBackup: null,
  dormantExtras: [],
};

describe('SkillRoleMatrixTab', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('groups assistants by role, recalculates column prompt chars live, switches syncMode in preview modal, and applies with preview revision', async () => {
    const previewPreserve: SkillGovernancePreviewResponse = {
      revision: 15,
      planDigest: 'd1',
      affectedAssistants: [
        {
          assistantId: 'b-ctrl',
          name: 'Lead Builtin',
          isBuiltin: true,
          willCreateClone: true,
          modeChange: 'auto → fixed',
          beforeCount: 2,
          afterCount: 1,
          added: ['ast-grep'],
          removed: ['cron'],
          preservedOverrides: ['tdd'],
          charDelta: -40,
        },
      ],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: -40,
    };
    const previewReset: SkillGovernancePreviewResponse = {
      ...previewPreserve,
      planDigest: 'd2',
      affectedAssistants: [
        {
          ...previewPreserve.affectedAssistants[0]!,
          preservedOverrides: [],
          charDelta: -90,
        },
      ],
      totalCharDelta: -90,
    };

    const onPreviewAction = vi.fn().mockResolvedValueOnce(previewPreserve).mockResolvedValueOnce(previewReset);
    const onApplyAction = vi.fn().mockResolvedValue({ revision: 16 });

    render(
      <SkillRoleMatrixTab overview={overviewFixture} onPreviewAction={onPreviewAction} onApplyAction={onApplyAction} />
    );

    // Assistants grouped properly and diff shown for b-ctrl (+1 / -0)
    expect(screen.getByTestId('role-group-controller')).toHaveTextContent('Lead Builtin');
    expect(screen.getByTestId('assistant-template-diff-b-ctrl')).toHaveTextContent('Overrides +1 / -0');
    expect(screen.getByTestId('role-group-unassigned')).toHaveTextContent('Helper Free');

    // Controller initially has cron auto-inject enabled (300 + 40 = 340 chars)
    expect(screen.getByTestId('role-col-chars-controller')).toHaveTextContent('~340 chars');

    // Check ast-grep (+50) and uncheck auto-inject cron (-40) -> 300 + 50 = 350 chars
    const astCell = screen.getByTestId('matrix-cell-controller-ast-grep');
    fireEvent.click(astCell.querySelector('input') ?? astCell);
    const cronCell = screen.getByTestId('matrix-cell-controller-cron');
    fireEvent.click(cronCell.querySelector('input') ?? cronCell);
    expect(screen.getByTestId('role-col-chars-controller')).toHaveTextContent('~350 chars');

    // Click Preview & sync -> opens modal in default preserve_overrides mode
    fireEvent.click(screen.getByTestId('btn-preview-sync-role-controller'));
    await waitFor(() =>
      expect(onPreviewAction).toHaveBeenCalledWith({
        type: 'sync_role',
        role: 'controller',
        skills: ['ast-grep'],
        disabledAutoInjectSkills: ['cron'],
        syncMode: 'preserve_overrides',
      })
    );

    expect(await screen.findByTestId('preview-clone-badge-b-ctrl')).toHaveTextContent('First-time built-in clone');
    expect(screen.getByTestId('preview-mode-change-b-ctrl')).toHaveTextContent('auto → fixed');
    expect(screen.getByTestId('preview-preserved-b-ctrl')).toHaveTextContent('tdd');

    // Switch to reset_to_template -> re-fetches preview
    const resetRadio = screen.getByTestId('radio-sync-reset');
    fireEvent.click(resetRadio.querySelector('input') ?? resetRadio);
    await waitFor(() =>
      expect(onPreviewAction).toHaveBeenLastCalledWith({
        type: 'sync_role',
        role: 'controller',
        skills: ['ast-grep'],
        disabledAutoInjectSkills: ['cron'],
        syncMode: 'reset_to_template',
      })
    );

    // Confirm apply -> calls onApplyAction with exact preview revision
    fireEvent.click(screen.getByTestId('btn-confirm-governance-apply'));
    await waitFor(() =>
      expect(onApplyAction).toHaveBeenCalledWith(
        {
          type: 'sync_role',
          role: 'controller',
          skills: ['ast-grep'],
          disabledAutoInjectSkills: ['cron'],
          syncMode: 'reset_to_template',
        },
        15
      )
    );
  });

  it('previews and applies single-assistant align_role when clicking Align to template', async () => {
    const onPreviewAction = vi.fn().mockResolvedValue({
      revision: 15,
      planDigest: 'align-1',
      affectedAssistants: [
        {
          assistantId: 'b-ctrl',
          name: 'Lead Builtin',
          isBuiltin: true,
          willCreateClone: false,
          modeChange: 'auto → fixed',
          beforeCount: 2,
          afterCount: 1,
          added: [],
          removed: ['ast-grep'],
          preservedOverrides: [],
          charDelta: -50,
        },
      ],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: -50,
    });
    const onApplyAction = vi.fn().mockResolvedValue({ revision: 16 });

    render(
      <SkillRoleMatrixTab overview={overviewFixture} onPreviewAction={onPreviewAction} onApplyAction={onApplyAction} />
    );

    fireEvent.click(screen.getByTestId('btn-align-assistant-b-ctrl'));
    await waitFor(() =>
      expect(onPreviewAction).toHaveBeenCalledWith({
        type: 'update_assistants',
        operations: [{ assistantId: 'b-ctrl', mode: 'align_role' }],
      })
    );

    fireEvent.click(await screen.findByTestId('btn-confirm-governance-apply'));
    await waitFor(() =>
      expect(onApplyAction).toHaveBeenCalledWith(
        {
          type: 'update_assistants',
          operations: [{ assistantId: 'b-ctrl', mode: 'align_role' }],
        },
        15
      )
    );
  });
  it('prevents stale preview responses from unlocking confirm when switching syncMode or closing/reopening modal (B2)', async () => {
    const preview1 = createDeferred<SkillGovernancePreviewResponse>();
    const preview2 = createDeferred<SkillGovernancePreviewResponse>();
    const onPreviewAction = vi.fn().mockReturnValueOnce(preview1.promise).mockReturnValueOnce(preview2.promise);
    const onApplyAction = vi.fn().mockResolvedValue({
      revision: 16,
      operationId: 'op-1',
      backupId: 'bk-1',
      updatedAssistantIds: ['b-ctrl'],
      skippedSuggestions: [],
      warnings: [],
    });

    const { unmount } = render(
      <SkillRoleMatrixTab overview={overviewFixture} onPreviewAction={onPreviewAction} onApplyAction={onApplyAction} />
    );

    // Scenario 1: old preserve_overrides resolves FIRST while reset_to_template is still pending
    fireEvent.click(screen.getByTestId('btn-preview-sync-role-controller'));
    const resetRadio = await screen.findByTestId('radio-sync-reset');
    fireEvent.click(resetRadio.querySelector('input') ?? resetRadio);

    expect(screen.getByTestId('btn-confirm-governance-apply')).toBeDisabled();

    // Old request #1 resolves first -> MUST NOT unlock confirm!
    preview1.resolve({
      revision: 15,
      planDigest: 'd-old-preserve',
      affectedAssistants: [],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: -10,
    });
    await Promise.resolve();
    await Promise.resolve();
    expect(screen.getByTestId('btn-confirm-governance-apply')).toBeDisabled();

    // New request #2 resolves -> unlocks confirm and submits exact previewed reset_to_template
    preview2.resolve({
      revision: 15,
      planDigest: 'd-new-reset',
      affectedAssistants: [],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: -90,
    });
    await waitFor(() => expect(screen.getByTestId('btn-confirm-governance-apply')).not.toBeDisabled());
    expect(screen.getByTestId('governance-preview-total-char-delta')).toHaveTextContent('-90 chars');

    fireEvent.click(screen.getByTestId('btn-confirm-governance-apply'));
    await waitFor(() =>
      expect(onApplyAction).toHaveBeenCalledWith(
        expect.objectContaining({ type: 'sync_role', role: 'controller', syncMode: 'reset_to_template' }),
        15
      )
    );
    unmount();

    // Scenario 2: old request resolves AFTER new request -> MUST NOT overwrite new preview
    const lateOld = createDeferred<SkillGovernancePreviewResponse>();
    const fastNew = createDeferred<SkillGovernancePreviewResponse>();
    const onPreview2 = vi.fn().mockReturnValueOnce(lateOld.promise).mockReturnValueOnce(fastNew.promise);
    const onApply2 = vi.fn().mockResolvedValue({
      revision: 17,
      operationId: 'op-2',
      backupId: 'bk-2',
      updatedAssistantIds: [],
      skippedSuggestions: [],
      warnings: [],
    });

    const rendered2 = render(
      <SkillRoleMatrixTab overview={overviewFixture} onPreviewAction={onPreview2} onApplyAction={onApply2} />
    );
    fireEvent.click(screen.getByTestId('btn-preview-sync-role-controller'));
    const resetRadio2 = await screen.findByTestId('radio-sync-reset');
    fireEvent.click(resetRadio2.querySelector('input') ?? resetRadio2);

    fastNew.resolve({
      revision: 15,
      planDigest: 'd-fast-reset',
      affectedAssistants: [],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: -120,
    });
    await waitFor(() => expect(screen.getByTestId('btn-confirm-governance-apply')).not.toBeDisabled());

    // Stale preserve resolves late -> must NOT overwrite -120 or change action
    lateOld.resolve({
      revision: 14,
      planDigest: 'd-stale-preserve',
      affectedAssistants: [],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: -5,
    });
    await Promise.resolve();
    await Promise.resolve();
    expect(screen.getByTestId('governance-preview-total-char-delta')).toHaveTextContent('-120 chars');

    fireEvent.click(screen.getByTestId('btn-confirm-governance-apply'));
    await waitFor(() =>
      expect(onApply2).toHaveBeenCalledWith(
        expect.objectContaining({ type: 'sync_role', syncMode: 'reset_to_template' }),
        15
      )
    );
    rendered2.unmount();

    // Scenario 3: close modal and reopen -> cancelled request resolving must NOT enable confirm on reopened modal
    const cancelledReq = createDeferred<SkillGovernancePreviewResponse>();
    const reopenReq = createDeferred<SkillGovernancePreviewResponse>();
    const onPreview3 = vi.fn().mockReturnValueOnce(cancelledReq.promise).mockReturnValueOnce(reopenReq.promise);
    const onApply3 = vi.fn().mockResolvedValue({
      revision: 18,
      operationId: 'op-3',
      backupId: 'bk-3',
      updatedAssistantIds: ['b-ctrl'],
      skippedSuggestions: [],
      warnings: [],
    });

    render(<SkillRoleMatrixTab overview={overviewFixture} onPreviewAction={onPreview3} onApplyAction={onApply3} />);
    fireEvent.click(screen.getByTestId('btn-preview-sync-role-controller'));
    fireEvent.click(await screen.findByTestId('btn-cancel-governance-apply'));

    // Reopen for align_assistant
    fireEvent.click(screen.getByTestId('btn-align-assistant-b-ctrl'));
    expect(screen.getByTestId('btn-confirm-governance-apply')).toBeDisabled();

    // Cancelled sync_role preview resolves -> must be ignored
    cancelledReq.resolve({
      revision: 14,
      planDigest: 'd-cancelled',
      affectedAssistants: [],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: -999,
    });
    await Promise.resolve();
    await Promise.resolve();
    expect(screen.getByTestId('btn-confirm-governance-apply')).toBeDisabled();

    reopenReq.resolve({
      revision: 15,
      planDigest: 'd-align-reopen',
      affectedAssistants: [],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: -50,
    });
    await waitFor(() => expect(screen.getByTestId('btn-confirm-governance-apply')).not.toBeDisabled());
    fireEvent.click(screen.getByTestId('btn-confirm-governance-apply'));
    await waitFor(() =>
      expect(onApply3).toHaveBeenCalledWith(
        { type: 'update_assistants', operations: [{ assistantId: 'b-ctrl', mode: 'align_role' }] },
        15
      )
    );
  });

  it('preserves uncommitted drafts in other role columns when syncing one column and warns on same-column conflict (B6)', async () => {
    const onPreviewAction = vi.fn().mockResolvedValue({
      revision: 15,
      planDigest: 'sync-col',
      affectedAssistants: [],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: 0,
    });
    const onApplyAction = vi.fn().mockResolvedValue({
      revision: 16,
      operationId: 'op-exec',
      backupId: 'bk-exec',
      updatedAssistantIds: ['a-exec'],
      skippedSuggestions: [],
      warnings: [],
    });

    const { rerender } = render(
      <SkillRoleMatrixTab overview={overviewFixture} onPreviewAction={onPreviewAction} onApplyAction={onApplyAction} />
    );

    // Controller starts at 340 chars (cron auto-inject). Check ast-grep (+50) -> 390 chars.
    expect(screen.getByTestId('role-col-chars-controller')).toHaveTextContent('~340 chars');
    const ctrlAst = screen.getByTestId('matrix-cell-controller-ast-grep');
    fireEvent.click(ctrlAst.querySelector('input') ?? ctrlAst);
    expect(screen.getByTestId('role-col-chars-controller')).toHaveTextContent('~390 chars');

    // Executor starts at 350 chars (ast-grep, cron disabled). Enable cron (+40) -> 390 chars.
    const execCron = screen.getByTestId('matrix-cell-executor-cron');
    fireEvent.click(execCron.querySelector('input') ?? execCron);
    expect(screen.getByTestId('role-col-chars-executor')).toHaveTextContent('~390 chars');

    // Sync executor column first
    fireEvent.click(screen.getByTestId('btn-preview-sync-role-executor'));
    fireEvent.click(await screen.findByTestId('btn-confirm-governance-apply'));
    await waitFor(() =>
      expect(onApplyAction).toHaveBeenCalledWith(
        {
          type: 'sync_role',
          role: 'executor',
          skills: ['ast-grep'],
          disabledAutoInjectSkills: [],
          syncMode: 'preserve_overrides',
        },
        15
      )
    );

    // Backend updates revision 15 -> 16 with new executor template; controller server template unchanged
    const overviewRev16: SkillGovernanceOverview = {
      ...overviewFixture,
      revision: 16,
      roleTemplates: {
        ...overviewFixture.roleTemplates,
        executor: { skills: ['ast-grep'], disabledAutoInjectSkills: [] },
      },
    };
    rerender(
      <SkillRoleMatrixTab overview={overviewRev16} onPreviewAction={onPreviewAction} onApplyAction={onApplyAction} />
    );

    // Controller uncommitted draft MUST remain intact (~390 chars, Reset button still visible)!
    expect(screen.getByTestId('role-col-chars-controller')).toHaveTextContent('~390 chars');
    expect(screen.getByTestId('btn-reset-role-draft-controller')).toBeInTheDocument();

    // Now sync controller column sequentially
    onPreviewAction.mockResolvedValueOnce({
      revision: 16,
      planDigest: 'sync-ctrl',
      affectedAssistants: [],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: 50,
    });
    fireEvent.click(screen.getByTestId('btn-preview-sync-role-controller'));
    fireEvent.click(await screen.findByTestId('btn-confirm-governance-apply'));
    await waitFor(() =>
      expect(onApplyAction).toHaveBeenLastCalledWith(
        {
          type: 'sync_role',
          role: 'controller',
          skills: ['ast-grep'],
          disabledAutoInjectSkills: [],
          syncMode: 'preserve_overrides',
        },
        16
      )
    );

    // Same-column external conflict: edit scout AND controller, then server externally changes controller only
    const scoutAst = screen.getByTestId('matrix-cell-scout-ast-grep');
    fireEvent.click(scoutAst.querySelector('input') ?? scoutAst);
    expect(screen.getByTestId('role-col-chars-scout')).toHaveTextContent('~390 chars');

    const overviewRev17Conflict: SkillGovernanceOverview = {
      ...overviewRev16,
      revision: 17,
      roleTemplates: {
        ...overviewRev16.roleTemplates,
        controller: { skills: [], disabledAutoInjectSkills: ['cron'] },
      },
    };
    rerender(
      <SkillRoleMatrixTab
        overview={overviewRev17Conflict}
        onPreviewAction={onPreviewAction}
        onApplyAction={onApplyAction}
      />
    );

    // Conflicted controller column resets to server template (0 effective -> 0 chars) and warns; scout draft preserved!
    expect(screen.getByTestId('role-col-chars-controller')).toHaveTextContent('~0 chars');
    expect(screen.getByTestId('role-col-chars-scout')).toHaveTextContent('~390 chars');
    expect(messageMocks.warning).toHaveBeenCalled();
  });
});

describe('SkillSuggestionsDrawer', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('previews selected suggestions and applies them with preview revision when coverage is complete', async () => {
    const onPreviewAction = vi.fn().mockResolvedValue({
      revision: 15,
      planDigest: 'sug-1',
      affectedAssistants: [
        {
          assistantId: 'a-exec',
          name: 'Coder One',
          isBuiltin: false,
          willCreateClone: false,
          modeChange: null,
          beforeCount: 2,
          afterCount: 1,
          added: [],
          removed: ['old-skill'],
          preservedOverrides: [],
          charDelta: -160,
        },
      ],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: -160,
    });
    const onApplyAction = vi.fn().mockResolvedValue({
      revision: 16,
      operationId: 'op-sug-1',
      backupId: 'bk-sug-1',
      updatedAssistantIds: ['a-exec'],
      skippedSuggestions: [],
      warnings: [],
    });
    const onClose = vi.fn();

    render(
      <SkillSuggestionsDrawer
        visible
        auditSnapshot={overviewFixture.auditSnapshot}
        onClose={onClose}
        onPreviewAction={onPreviewAction}
        onApplyAction={onApplyAction}
      />
    );

    expect(screen.queryByTestId('suggestions-insufficient-coverage-banner')).not.toBeInTheDocument();
    expect(screen.getByTestId('suggestions-selected-savings')).toHaveTextContent('1 selected · est. -160 chars');

    fireEvent.click(screen.getByTestId('btn-preview-apply-suggestions'));
    await waitFor(() =>
      expect(onPreviewAction).toHaveBeenCalledWith({
        type: 'apply_suggestions',
        suggestionIds: ['sug-demote-old'],
      })
    );

    fireEvent.click(await screen.findByTestId('btn-confirm-apply-suggestions'));
    await waitFor(() =>
      expect(onApplyAction).toHaveBeenCalledWith(
        {
          type: 'apply_suggestions',
          suggestionIds: ['sug-demote-old'],
        },
        15
      )
    );
    expect(messageMocks.success).toHaveBeenCalledWith('Applied 1 suggestion(s)');
    expect(onClose).toHaveBeenCalled();
  });

  it('shows insufficient-data banner when runtimeLedger or memoryComplete is false with empty suggestions (A2)', () => {
    const { rerender } = render(
      <SkillSuggestionsDrawer
        visible
        auditSnapshot={{
          ...overviewFixture.auditSnapshot!,
          coverage: { runtimeLedger: false, memoryComplete: true, gaps: ['runtime_ledger_missing'] },
          suggestions: [],
        }}
        onClose={vi.fn()}
        onPreviewAction={vi.fn()}
        onApplyAction={vi.fn()}
      />
    );
    expect(screen.getByTestId('suggestions-insufficient-coverage-banner')).toHaveTextContent(
      'Insufficient data — automatic demotion was skipped in this run.'
    );
    expect(screen.getByTestId('suggestions-insufficient-coverage-banner')).toHaveTextContent('runtime_ledger_missing');

    rerender(
      <SkillSuggestionsDrawer
        visible
        auditSnapshot={{
          ...overviewFixture.auditSnapshot!,
          coverage: { runtimeLedger: true, memoryComplete: false, gaps: ['shared_memory_stale'] },
          suggestions: [],
        }}
        onClose={vi.fn()}
        onPreviewAction={vi.fn()}
        onApplyAction={vi.fn()}
      />
    );
    expect(screen.getByTestId('suggestions-insufficient-coverage-banner')).toHaveTextContent('shared_memory_stale');
  });

  it('prevents stale preview A from unlocking confirm after going back and re-selecting B (B2 drawer race)', async () => {
    const previewA = createDeferred<SkillGovernancePreviewResponse>();
    const previewB = createDeferred<SkillGovernancePreviewResponse>();
    const onPreviewAction = vi.fn().mockReturnValueOnce(previewA.promise).mockReturnValueOnce(previewB.promise);
    const onApplyAction = vi.fn().mockResolvedValue({
      revision: 16,
      operationId: 'op-b',
      backupId: 'bk-b',
      updatedAssistantIds: [],
      skippedSuggestions: [],
      warnings: [],
    });
    const onClose = vi.fn();

    render(
      <SkillSuggestionsDrawer
        visible
        auditSnapshot={{
          ...overviewFixture.auditSnapshot!,
          suggestions: [
            {
              id: 'sug-a',
              skillName: 'skill-a',
              action: 'demote_to_dormant',
              reason: 'unused_30d',
              estimatedSavedChars: 100,
              affectedAssistantIds: [],
              canSuggestArchive: true,
            },
            {
              id: 'sug-b',
              skillName: 'skill-b',
              action: 'demote_to_dormant',
              reason: 'unused_30d',
              estimatedSavedChars: 200,
              affectedAssistantIds: [],
              canSuggestArchive: true,
            },
          ],
        }}
        onClose={onClose}
        onPreviewAction={onPreviewAction}
        onApplyAction={onApplyAction}
      />
    );

    // Uncheck sug-b so only sug-a is selected, then start preview A
    const cbB = screen.getByTestId('checkbox-suggestion-sug-b');
    fireEvent.click(cbB.querySelector('input') ?? cbB);
    fireEvent.click(screen.getByTestId('btn-preview-apply-suggestions'));
    expect(onPreviewAction).toHaveBeenNthCalledWith(1, { type: 'apply_suggestions', suggestionIds: ['sug-a'] });

    // Go back, uncheck sug-a, check sug-b, then start preview B
    fireEvent.click(screen.getByTestId('btn-back-suggestions-select'));
    const cbA = screen.getByTestId('checkbox-suggestion-sug-a');
    fireEvent.click(cbA.querySelector('input') ?? cbA);
    const cbBAgain = screen.getByTestId('checkbox-suggestion-sug-b');
    fireEvent.click(cbBAgain.querySelector('input') ?? cbBAgain);
    fireEvent.click(screen.getByTestId('btn-preview-apply-suggestions'));
    expect(onPreviewAction).toHaveBeenNthCalledWith(2, { type: 'apply_suggestions', suggestionIds: ['sug-b'] });

    // Preview A resolves first -> confirm MUST remain disabled!
    previewA.resolve({
      revision: 14,
      planDigest: 'plan-a',
      affectedAssistants: [],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: -100,
    });
    await Promise.resolve();
    await Promise.resolve();
    expect(screen.getByTestId('btn-confirm-apply-suggestions')).toBeDisabled();

    // Preview B resolves -> confirm unlocks and submits ONLY B with B's revision
    previewB.resolve({
      revision: 15,
      planDigest: 'plan-b',
      affectedAssistants: [],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: -200,
    });
    await waitFor(() => expect(screen.getByTestId('btn-confirm-apply-suggestions')).not.toBeDisabled());
    fireEvent.click(screen.getByTestId('btn-confirm-apply-suggestions'));

    await waitFor(() =>
      expect(onApplyAction).toHaveBeenCalledWith({ type: 'apply_suggestions', suggestionIds: ['sug-b'] }, 15)
    );
    expect(messageMocks.success).toHaveBeenCalledWith('Applied 1 suggestion(s)');
    expect(onClose).toHaveBeenCalled();
  });

  it('reports all-skipped apply receipts as warning without closing or showing success (B5)', async () => {
    const onPreviewAction = vi.fn().mockResolvedValue({
      revision: 15,
      planDigest: 'sug-skip-all',
      affectedAssistants: [],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: -160,
    });
    const onApplyAction = vi.fn().mockResolvedValue({
      revision: 15,
      operationId: 'op-noop',
      backupId: null,
      updatedAssistantIds: [],
      skippedSuggestions: [{ id: 'sug-demote-old', skillName: 'old-skill', reason: 'recently_used' }],
      warnings: [],
    });
    const onClose = vi.fn();

    render(
      <SkillSuggestionsDrawer
        visible
        auditSnapshot={overviewFixture.auditSnapshot}
        onClose={onClose}
        onPreviewAction={onPreviewAction}
        onApplyAction={onApplyAction}
      />
    );

    fireEvent.click(screen.getByTestId('btn-preview-apply-suggestions'));
    fireEvent.click(await screen.findByTestId('btn-confirm-apply-suggestions'));

    await waitFor(() => expect(messageMocks.warning).toHaveBeenCalled());
    expect(messageMocks.success).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByTestId('suggestions-apply-result-notice')).toHaveTextContent('old-skill');
  });

  it('reports partial-skipped receipt accurately even for zero-assistant tier-only commits (B5)', async () => {
    const onPreviewAction = vi.fn().mockResolvedValue({
      revision: 15,
      planDigest: 'sug-partial',
      affectedAssistants: [],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: 0,
    });
    const onApplyAction = vi.fn().mockResolvedValue({
      revision: 16,
      operationId: 'op-partial',
      backupId: 'bk-partial',
      updatedAssistantIds: [],
      skippedSuggestions: [{ id: 'sug-b', skillName: 'skill-b', reason: 'recently_used' }],
      warnings: [],
    });
    const onClose = vi.fn();

    render(
      <SkillSuggestionsDrawer
        visible
        auditSnapshot={{
          ...overviewFixture.auditSnapshot!,
          suggestions: [
            {
              id: 'sug-a',
              skillName: 'skill-a',
              action: 'demote_to_dormant',
              reason: 'unused_30d',
              estimatedSavedChars: 0,
              affectedAssistantIds: [],
              canSuggestArchive: true,
            },
            {
              id: 'sug-b',
              skillName: 'skill-b',
              action: 'demote_to_dormant',
              reason: 'unused_30d',
              estimatedSavedChars: 0,
              affectedAssistantIds: [],
              canSuggestArchive: true,
            },
          ],
        }}
        onClose={onClose}
        onPreviewAction={onPreviewAction}
        onApplyAction={onApplyAction}
      />
    );

    fireEvent.click(screen.getByTestId('btn-preview-apply-suggestions'));
    fireEvent.click(await screen.findByTestId('btn-confirm-apply-suggestions'));

    await waitFor(() => expect(messageMocks.warning).toHaveBeenCalledWith(expect.stringContaining('Applied 1')));
    expect(messageMocks.warning).toHaveBeenCalledWith(expect.stringContaining('skipped 1'));
    expect(messageMocks.warning).toHaveBeenCalledWith(expect.stringContaining('skill-b'));
    expect(messageMocks.success).not.toHaveBeenCalled();
    expect(onClose).toHaveBeenCalled();
  });

  it('renders all 9 deterministic findings read-only (attention before info, zero checkboxes) with inventory & ratchet headroom', () => {
    const nineFindings = [
      { id: 'uncommitted_changes:repo', code: 'uncommitted_changes', severity: 'info' },
      {
        id: 'catalog_stale:handoff',
        code: 'catalog_stale',
        severity: 'attention',
        skillName: 'handoff',
        canRefreshInApp: true,
      },
      { id: 'variant_drift:docx', code: 'variant_drift', severity: 'info', skillName: 'docx' },
      { id: 'catalog_hidden:aihot', code: 'catalog_hidden', severity: 'info', skillName: 'aihot' },
      { id: 'headroom_low:primary', code: 'headroom_low', severity: 'attention' },
      { id: 'catalog_missing:extra-one', code: 'catalog_missing', severity: 'attention', skillName: 'extra-one' },
      { id: 'untracked_skill:officecli', code: 'untracked_skill', severity: 'attention', skillName: 'officecli' },
      { id: 'link_conflict:codex', code: 'link_conflict', severity: 'attention', target: 'codex' },
      { id: 'shadowed_by_builtin:docx', code: 'shadowed_by_builtin', severity: 'info', skillName: 'docx' },
    ];

    render(
      <SkillSuggestionsDrawer
        visible
        hiddenSkills={[{ name: 'aihot', source: 'user', reason: 'deleted', isBuiltin: false }]}
        catalogSync={{ refreshedCount: 1, staleCount: 2, hiddenCount: 1, lastRefreshedAt: 1798236580572 }}
        auditSnapshot={{
          runId: 'gov-daily-v2-findings',
          generatedAt: '2026-12-27T06:30:10+09:00',
          stale: false,
          coverage: {
            runtimeLedger: false,
            memoryComplete: false,
            gaps: ['index_lagging', 'source_blind'],
            scannedSessions: 812,
            observed: {
              listed: 3623,
              scanned: 812,
              cached: 751,
              skippedBlind: 2060,
              failed: 0,
              indexVerifiedAtMs: 1798236580572,
            },
          },
          eligibility: {
            eligible: false,
            blockers: ['ledger_immature', 'source_blind'],
            ledgerReadyAtMs: 1800497401035,
          },
          assets: {
            summary: {
              sharedPrimaryCount: 45,
              sharedExtraCount: 26,
              coreExportCount: 70,
              coreBuiltinCount: 27,
              unionCount: 76,
              attentionCount: 5,
              infoCount: 4,
              compareScope: 'skill_md_lf_only',
            },
            ratchet: {
              primaryBytes: 8000,
              primaryLimitBytes: 8014,
              primaryHeadroomBytes: 14,
              extraBytes: 12848,
              extraLimitBytes: 12986,
              extraHeadroomBytes: 138,
              implicitBytes: 14980,
              implicitLimitBytes: 15118,
              implicitHeadroomBytes: 138,
            },
            hubSync: { available: true, ok: false, conflictCount: 1, coldStandbySkippedCount: 2 },
            items: [
              { name: 'handoff', origins: ['shared_primary'], status: 'catalog_stale' },
              { name: 'aihot', origins: ['shared_primary'], status: 'catalog_hidden', hiddenReason: 'deleted' },
            ],
            findings: nineFindings,
          },
          suggestions: [],
        }}
        onClose={vi.fn()}
        onPreviewAction={vi.fn()}
        onApplyAction={vi.fn()}
      />
    );

    const panel = screen.getByTestId('drawer-findings-panel');
    expect(panel).toBeInTheDocument();

    // Inventory & ratchet bars rendered accurately
    expect(screen.getByTestId('audit-inventory-sharedPrimary')).toHaveTextContent('45');
    expect(screen.getByTestId('audit-inventory-union')).toHaveTextContent('76');
    expect(screen.getByTestId('audit-inventory-hidden')).toHaveTextContent('1');
    expect(screen.getByTestId('audit-hub-sync-status')).toHaveAttribute('data-hub-sync-state', 'conflicts');
    expect(screen.getByTestId('audit-hub-sync-status')).toHaveTextContent('Hub sync conflicts: 1');
    expect(screen.getByTestId('audit-hub-sync-skipped')).toHaveTextContent('Cold standby skipped: 2');
    expect(screen.getByTestId('ratchet-bar-primary')).toHaveTextContent('8000 / 8014 B (14 B headroom)');
    expect(screen.getByTestId('ratchet-bar-extra')).toHaveTextContent('12848 / 12986 B (138 B headroom)');
    expect(screen.getByTestId('ratchet-bar-implicit')).toHaveTextContent('14980 / 15118 B (138 B headroom)');

    // All 9 findings rendered, attention grouped strictly before info, never error
    const findingEls = Array.from(screen.getByTestId('audit-findings-list').querySelectorAll('[data-finding-code]'));
    expect(findingEls).toHaveLength(9);
    const severities = findingEls.map((el) => el.getAttribute('data-finding-severity'));
    expect(severities).toEqual([
      'attention',
      'attention',
      'attention',
      'attention',
      'attention',
      'info',
      'info',
      'info',
      'info',
    ]);
    expect(screen.getByTestId('audit-finding-catalog_stale-handoff')).toHaveTextContent(
      'Click Refresh in the top governance bar'
    );
    expect(screen.getByTestId('audit-finding-catalog_hidden-aihot')).toHaveTextContent('will not be auto-restored');
    expect(screen.getByTestId('audit-finding-variant_drift-docx')).toHaveTextContent(
      'Only SKILL.md (LF-normalized) was compared'
    );

    // Findings panel is strictly read-only: ZERO checkboxes and NO bulk preview/apply buttons
    expect(panel.querySelectorAll('input[type="checkbox"]')).toHaveLength(0);
    expect(screen.queryByTestId('btn-preview-apply-suggestions')).not.toBeInTheDocument();
    expect(screen.queryByTestId('btn-confirm-apply-suggestions')).not.toBeInTheDocument();
    expect(screen.getByTestId('audit-hidden-skills-section')).toHaveTextContent('aihot');
  });

  it('restricts suggestion selection strictly to demote_to_dormant actions', async () => {
    const onPreviewAction = vi.fn().mockResolvedValue({
      revision: 15,
      planDigest: 'demote-only',
      affectedAssistants: [],
      skippedSuggestions: [],
      warnings: [],
      totalCharDelta: -100,
    });

    render(
      <SkillSuggestionsDrawer
        visible
        auditSnapshot={{
          ...overviewFixture.auditSnapshot!,
          suggestions: [
            {
              id: 'sug-demote',
              skillName: 'old-skill',
              action: 'demote_to_dormant',
              reason: 'unused_30d',
              estimatedSavedChars: 100,
              affectedAssistantIds: [],
              canSuggestArchive: true,
            },
            {
              id: 'sug-non-demote',
              skillName: 'hot-skill',
              action: 'promote_to_role',
              reason: 'frequently_used_30d',
              estimatedSavedChars: 0,
              affectedAssistantIds: [],
              canSuggestArchive: false,
            },
          ],
        }}
        onClose={vi.fn()}
        onPreviewAction={onPreviewAction}
        onApplyAction={vi.fn()}
      />
    );

    expect(screen.getByTestId('suggestion-item-sug-demote')).toBeInTheDocument();
    expect(screen.queryByTestId('suggestion-item-sug-non-demote')).not.toBeInTheDocument();

    fireEvent.click(screen.getByTestId('btn-preview-apply-suggestions'));
    await waitFor(() =>
      expect(onPreviewAction).toHaveBeenCalledWith({
        type: 'apply_suggestions',
        suggestionIds: ['sug-demote'],
      })
    );
  });

  it('renders hubSync failed state when available=true and ok=false with 0 conflicts, and shows Unknown for null/missing coldStandbySkippedCount', () => {
    const baseSnapshot = {
      runId: 'gov-daily-hubsync',
      generatedAt: '2026-12-27T06:30:10+09:00',
      stale: false,
      coverage: { runtimeLedger: true, memoryComplete: true, gaps: [] },
      suggestions: [],
    };

    const { rerender } = render(
      <SkillSuggestionsDrawer
        visible
        auditSnapshot={{
          ...baseSnapshot,
          assets: {
            summary: { unionCount: 76 },
            hubSync: { available: true, ok: false, conflictCount: 0, coldStandbySkippedCount: null },
            findings: [],
          },
        }}
        onClose={vi.fn()}
        onPreviewAction={vi.fn()}
        onApplyAction={vi.fn()}
      />
    );

    expect(screen.getByTestId('audit-hub-sync-status')).toHaveAttribute('data-hub-sync-state', 'failed');
    expect(screen.getByTestId('audit-hub-sync-status')).toHaveTextContent('Hub sync failed');
    expect(screen.getByTestId('audit-hub-sync-status')).not.toHaveTextContent('Hub sync healthy');
    expect(screen.getByTestId('audit-hub-sync-skipped')).toHaveTextContent('Cold standby skipped: Unknown');
    expect(screen.getByTestId('audit-hub-sync-skipped').textContent).not.toContain('0');

    // Missing coldStandbySkippedCount also shows Unknown (never fabricates 0)
    rerender(
      <SkillSuggestionsDrawer
        visible
        auditSnapshot={{
          ...baseSnapshot,
          assets: {
            summary: { unionCount: 76 },
            hubSync: { available: true, ok: true, conflictCount: 0 },
            findings: [],
          },
        }}
        onClose={vi.fn()}
        onPreviewAction={vi.fn()}
        onApplyAction={vi.fn()}
      />
    );

    expect(screen.getByTestId('audit-hub-sync-status')).toHaveAttribute('data-hub-sync-state', 'healthy');
    expect(screen.getByTestId('audit-hub-sync-status')).toHaveTextContent('Hub sync healthy');
    expect(screen.getByTestId('audit-hub-sync-skipped')).toHaveTextContent('Cold standby skipped: Unknown');

    // Real numeric 0 hides skipped badge cleanly while healthy
    rerender(
      <SkillSuggestionsDrawer
        visible
        auditSnapshot={{
          ...baseSnapshot,
          assets: {
            summary: { unionCount: 76 },
            hubSync: { available: true, ok: true, conflictCount: 0, coldStandbySkippedCount: 0 },
            findings: [],
          },
        }}
        onClose={vi.fn()}
        onPreviewAction={vi.fn()}
        onApplyAction={vi.fn()}
      />
    );

    expect(screen.getByTestId('audit-hub-sync-status')).toHaveAttribute('data-hub-sync-state', 'healthy');
    expect(screen.queryByTestId('audit-hub-sync-skipped')).not.toBeInTheDocument();

    // Unavailable hubSync hides skipped badge and displays unavailable
    rerender(
      <SkillSuggestionsDrawer
        visible
        auditSnapshot={{
          ...baseSnapshot,
          assets: {
            summary: { unionCount: 76 },
            hubSync: { available: false, ok: false, conflictCount: 0, coldStandbySkippedCount: 3 },
            findings: [],
          },
        }}
        onClose={vi.fn()}
        onPreviewAction={vi.fn()}
        onApplyAction={vi.fn()}
      />
    );

    expect(screen.getByTestId('audit-hub-sync-status')).toHaveAttribute('data-hub-sync-state', 'unavailable');
    expect(screen.queryByTestId('audit-hub-sync-skipped')).not.toBeInTheDocument();
  });
});

describe('SkillColdStandbyModal', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('disables confirm button when preflight dry-run returns blockers', async () => {
    const blockedResponse: SkillGovernanceColdStandbyResponse = {
      dryRun: true,
      revision: 15,
      skillName: 'ast-grep',
      location: 'extra',
      blockers: ['STILL_ATTACHED', 'NOT_DORMANT', 'IN_TEMPLATE'],
      cliTargets: [{ name: 'codex', targetPath: 'C:\\ExampleWorkspace\\Codex\\skills\\ast-grep', action: 'unlink', status: 'blocked' }],
    };
    const onColdStandby = vi.fn().mockResolvedValue(blockedResponse);

    render(
      <SkillColdStandbyModal
        visible
        action='archive'
        skillName='ast-grep'
        onColdStandby={onColdStandby}
        onClose={vi.fn()}
      />
    );

    await waitFor(() => expect(screen.getByTestId('cold-standby-blockers')).toBeInTheDocument());
    expect(onColdStandby).toHaveBeenCalledWith({ action: 'archive', skillName: 'ast-grep', dryRun: true });
    expect(screen.getByTestId('cold-standby-blockers')).toHaveTextContent('Still enabled on one or more assistants');
    expect(screen.getByTestId('cold-standby-blockers')).toHaveTextContent(
      'Skill tier must be set to low-freq standby first'
    );
    expect(screen.getByTestId('cold-standby-blockers')).toHaveTextContent('Still included in a role template');
    expect(screen.getByTestId('btn-confirm-cold-standby')).toBeDisabled();
  });

  it('enables confirm button when preflight passes with empty blockers and executes real move', async () => {
    const onColdStandby = vi
      .fn()
      .mockResolvedValueOnce({
        dryRun: true,
        revision: 15,
        skillName: 'old-rare',
        location: 'extra',
        blockers: [],
        cliTargets: [
          { name: 'Codex', targetPath: 'C:\\ExampleWorkspace\\Codex\\skills\\old-rare', action: 'create_junction', status: 'ready' },
        ],
      })
      .mockResolvedValueOnce({
        dryRun: false,
        revision: 16,
        skillName: 'old-rare',
        location: 'primary',
        blockers: [],
        cliTargets: [],
      });
    const onClose = vi.fn();

    render(
      <SkillColdStandbyModal
        visible
        action='restore'
        skillName='old-rare'
        onColdStandby={onColdStandby}
        onClose={onClose}
      />
    );

    await waitFor(() => expect(screen.getByTestId('cold-standby-ready')).toBeInTheDocument());
    const confirmBtn = screen.getByTestId('btn-confirm-cold-standby');
    expect(confirmBtn).not.toBeDisabled();

    fireEvent.click(confirmBtn);
    await waitFor(() =>
      expect(onColdStandby).toHaveBeenLastCalledWith({
        action: 'restore',
        skillName: 'old-rare',
        dryRun: false,
        expectedRevision: 15,
      })
    );
    expect(onClose).toHaveBeenCalled();
  });
});
