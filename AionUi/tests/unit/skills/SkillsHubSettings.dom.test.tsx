import React from 'react';
/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 *
 * Unit tests for SkillsHubSettings component (SK3 in N4a).
 * Shallow verification: module import + basic structure.
 */

import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { SWRConfig } from 'swr';
import { describe, it, expect, beforeEach, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  listAvailableSkills: vi.fn(),
  getSkillPaths: vi.fn(),
  getSkillImportLimits: vi.fn(),
  listSkillImportHistory: vi.fn(),
  importSkills: vi.fn(),
  deleteSkill: vi.fn(),
  showOpen: vi.fn(),
  assistantsList: vi.fn(),
  governanceOverview: vi.fn(),
  governancePreview: vi.fn(),
  governanceApply: vi.fn(),
  governanceRollback: vi.fn(),
  governanceRefreshSuggestions: vi.fn(),
  governanceColdStandby: vi.fn(),
  messageError: vi.fn(),
  messageSuccess: vi.fn(),
  messageWarning: vi.fn(),
  messageInfo: vi.fn(),
  modalConfirm: vi.fn(),
}));

const searchParamsMock = vi.hoisted(() => ({
  current: new URLSearchParams(),
  setSearchParams: vi.fn(),
  pathname: '/settings/capabilities',
  state: undefined as unknown,
  navigate: vi.fn(),
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    fs: {
      listAvailableSkills: { invoke: mocks.listAvailableSkills },
      getSkillPaths: { invoke: mocks.getSkillPaths },
      getSkillImportLimits: { invoke: mocks.getSkillImportLimits },
      listSkillImportHistory: { invoke: mocks.listSkillImportHistory },
      importSkills: { invoke: mocks.importSkills },
      deleteSkill: { invoke: mocks.deleteSkill },
    },
    dialog: {
      showOpen: { invoke: mocks.showOpen },
    },
    assistants: {
      list: { invoke: mocks.assistantsList },
    },
    skillGovernance: {
      overview: { invoke: mocks.governanceOverview },
      preview: { invoke: mocks.governancePreview },
      apply: { invoke: mocks.governanceApply },
      rollback: { invoke: mocks.governanceRollback },
      refreshSuggestions: { invoke: mocks.governanceRefreshSuggestions },
      coldStandby: { invoke: mocks.governanceColdStandby },
    },
  },
}));

vi.mock('@arco-design/web-react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@arco-design/web-react')>();
  return {
    ...actual,
    Message: {
      ...actual.Message,
      error: mocks.messageError,
      success: mocks.messageSuccess,
      warning: mocks.messageWarning,
      info: mocks.messageInfo,
    },
    Modal: {
      ...actual.Modal,
      confirm: mocks.modalConfirm,
    },
  };
});

vi.mock('react-router-dom', () => ({
  useLocation: () => ({ pathname: searchParamsMock.pathname, state: searchParamsMock.state }),
  useNavigate: () => searchParamsMock.navigate,
  useSearchParams: () => [searchParamsMock.current, searchParamsMock.setSearchParams],
}));

const mockTranslate = vi.hoisted(() => {
  const translations: Record<string, string> = {
    'settings.skillsHub.importError': 'Error importing skill',
    'settings.skillsHub.importPartialSuccess':
      'Imported {{successCount}} skill(s), {{failureCount}} failed: {{failures}}',
    'settings.skillsHub.importErrors.SKILL_IMPORT_FILE_TOO_LARGE':
      'A file in this skill is over the size limit. Remove the large file and try again.',
  };
  return (k: string, options?: Record<string, unknown>) => {
    const template = translations[k] ?? (typeof options?.defaultValue === 'string' ? options.defaultValue : k);
    return template.replace(/\{\{(\w+)\}\}/g, (_, key: string) => String(options?.[key] ?? ''));
  };
});

const mockI18n = vi.hoisted(() => ({ language: 'en' }));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: mockTranslate,
    i18n: mockI18n,
  }),
}));

import SkillsHubSettings from '@/renderer/pages/settings/SkillsSettings/SkillsHubSettings';

describe('SkillsHubSettings', () => {
  // The import action is now a TalkToButlerButton: open the menu, then click
  // "Import Skills" (the manual item) to run the manual import.
  const triggerManualImport = async () => {
    fireEvent.click(screen.getByTestId('btn-add-skill'));
    const marker = await screen.findByTestId('btn-add-skill-manual');
    fireEvent.click((marker.closest('[role="menuitem"]') ?? marker) as HTMLElement);
  };

  beforeEach(() => {
    vi.clearAllMocks();
    searchParamsMock.current = new URLSearchParams();
    searchParamsMock.pathname = '/settings/capabilities';
    searchParamsMock.state = undefined;
    mocks.listAvailableSkills.mockResolvedValue([]);
    mocks.getSkillPaths.mockResolvedValue({
      user_skills_dir: '/tmp/user-skills',
      builtin_skills_dir: '/tmp/builtin-skills',
    });
    mocks.getSkillImportLimits.mockResolvedValue({
      max_file_bytes: 12 * 1024 * 1024,
      max_total_bytes: 64 * 1024 * 1024,
    });
    mocks.listSkillImportHistory.mockResolvedValue([]);
    mocks.assistantsList.mockResolvedValue([]);
    mocks.governanceOverview.mockResolvedValue(undefined);
  });

  it('exports a component (smoke)', () => {
    expect(SkillsHubSettings).toBeDefined();
    expect(typeof SkillsHubSettings).toBe('function');
  });

  it('has display name or name property (structure check)', () => {
    expect(SkillsHubSettings.displayName || SkillsHubSettings.name).toBeTruthy();
  });

  it('can be instantiated as JSX element (shallow)', () => {
    const element = <SkillsHubSettings />;
    expect(element.type).toBe(SkillsHubSettings);
  });

  it('shows backend import failure detail for manual imports', async () => {
    mocks.showOpen.mockResolvedValue(['/tmp/huge-skill']);
    mocks.importSkills.mockRejectedValue(
      Object.assign(new Error('wrapped import failure'), {
        name: 'BackendHttpError',
        status: 400,
        code: 'SKILL_IMPORT_FILE_TOO_LARGE',
      })
    );

    render(<SkillsHubSettings withWrapper={false} />);

    await waitFor(() => expect(mocks.listAvailableSkills).toHaveBeenCalled());
    await triggerManualImport();

    await waitFor(() =>
      expect(mocks.messageError).toHaveBeenCalledWith(
        'A file in this skill is over the size limit. Remove the large file and try again.'
      )
    );
  });

  it('shows partial import warning and refreshes after batch import partial success', async () => {
    mocks.showOpen.mockResolvedValue(['/tmp/parent-pack']);
    mocks.importSkills.mockResolvedValue({
      skill_name: 'sample-alpha',
      skill_names: ['sample-alpha'],
      failed: [{ source_name: 'beta-skill', code: 'SKILL_IMPORT_FILE_TOO_LARGE' }],
    });

    render(<SkillsHubSettings withWrapper={false} />);

    await waitFor(() => expect(mocks.listAvailableSkills).toHaveBeenCalled());
    const initialFetchCount = mocks.listAvailableSkills.mock.calls.length;
    await triggerManualImport();

    await waitFor(() =>
      expect(mocks.messageWarning).toHaveBeenCalledWith(
        'Imported 1 skill(s), 1 failed: beta-skill: A file in this skill is over the size limit. Remove the large file and try again.'
      )
    );
    await waitFor(() => expect(mocks.listAvailableSkills.mock.calls.length).toBeGreaterThan(initialFetchCount));
  });

  it('renders import history failure detail in the secondary view', async () => {
    searchParamsMock.pathname = '/settings/skills/import-history';
    mocks.listSkillImportHistory.mockResolvedValue([
      {
        id: 'record-1',
        operation_id: 'operation-1',
        source_label: 'parent-pack',
        source_name: 'beta-skill',
        status: 'failed',
        error_code: 'SKILL_IMPORT_FILE_TOO_LARGE',
        error_path: 'movie.bin',
        actual_bytes: 11 * 1024 * 1024,
        limit_bytes: 10 * 1024 * 1024,
        created_at: 1_700_000_000_000,
      },
    ]);

    render(<SkillsHubSettings withWrapper={false} />);

    await waitFor(() => expect(screen.getByTestId('skill-import-history-page')).toBeInTheDocument());
    expect(screen.getByText('parent-pack')).toBeInTheDocument();
    expect(screen.getByText(/beta-skill/)).toBeInTheDocument();
    expect(screen.getAllByText(/movie\.bin/).length).toBeGreaterThan(0);
  });

  it('renders import history entry point when history is empty', async () => {
    render(<SkillsHubSettings withWrapper={false} />);

    await waitFor(() => expect(screen.getByTestId('btn-open-import-history')).toBeInTheDocument());
    expect(screen.queryByText('No import records yet.')).not.toBeInTheDocument();
  });

  it('renders import history as a secondary view without search or category filters', async () => {
    searchParamsMock.pathname = '/settings/skills/import-history';
    mocks.listSkillImportHistory.mockResolvedValue([
      {
        id: 'record-1',
        operation_id: 'operation-1',
        source_label: 'parent-pack',
        source_name: 'beta-skill',
        status: 'failed',
        error_code: 'SKILL_IMPORT_FILE_TOO_LARGE',
        error_path: 'movie.bin',
        actual_bytes: 11 * 1024 * 1024,
        limit_bytes: 10 * 1024 * 1024,
        created_at: 1_700_000_000_000,
      },
    ]);

    render(<SkillsHubSettings withWrapper={false} />);

    await waitFor(() => expect(screen.getByTestId('skill-import-history-page')).toBeInTheDocument());
    expect(screen.queryByTestId('my-skills-section')).not.toBeInTheDocument();
    expect(screen.queryByTestId('input-search-my-skills')).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'All' })).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'Failed' })).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'Success' })).not.toBeInTheDocument();
  });

  it('shows concise repair instructions for failed import history records', async () => {
    searchParamsMock.pathname = '/settings/skills/import-history';
    mocks.listSkillImportHistory.mockResolvedValue([
      {
        id: 'record-1',
        operation_id: 'operation-1',
        source_label: 'parent-pack',
        source_name: 'beta-skill',
        status: 'failed',
        error_code: 'SKILL_IMPORT_FILE_TOO_LARGE',
        error_path: 'movie.bin',
        actual_bytes: 11 * 1024 * 1024,
        limit_bytes: 10 * 1024 * 1024,
        created_at: 1_700_000_000_000,
      },
    ]);

    render(<SkillsHubSettings withWrapper={false} />);

    await waitFor(() => expect(screen.getByTestId('skill-import-history-page')).toBeInTheDocument());
    expect(screen.getByText('Repair: remove the oversized file and import again')).toBeInTheDocument();
    expect(screen.getAllByText(/movie\.bin/).length).toBeGreaterThan(0);
    expect(screen.getAllByText(/11 MB/).length).toBeGreaterThan(0);
    expect(screen.getAllByText(/10 MB/).length).toBeGreaterThan(0);
    expect(screen.queryByText('Latest 5')).not.toBeInTheDocument();
  });

  it('does not expose technical error details in import history', async () => {
    searchParamsMock.pathname = '/settings/skills/import-history';
    mocks.listSkillImportHistory.mockResolvedValue([
      {
        id: 'record-1',
        operation_id: 'operation-1',
        source_label: 'parent-pack',
        source_name: 'beta-skill',
        status: 'failed',
        error_code: 'SKILL_IMPORT_FILE_TOO_LARGE',
        error_path: 'movie.bin',
        actual_bytes: 11 * 1024 * 1024,
        limit_bytes: 10 * 1024 * 1024,
        created_at: 1_700_000_000_000,
      },
    ]);

    render(<SkillsHubSettings withWrapper={false} />);

    await waitFor(() => expect(screen.getByTestId('skill-import-history-page')).toBeInTheDocument());
    expect(screen.queryByText('Technical info')).not.toBeInTheDocument();
    expect(screen.queryByText('SKILL_IMPORT_FILE_TOO_LARGE')).not.toBeInTheDocument();
  });

  it('shows specific repair instructions for known non-size import errors', async () => {
    searchParamsMock.pathname = '/settings/skills/import-history';
    mocks.listSkillImportHistory.mockResolvedValue([
      {
        id: 'record-zip',
        operation_id: 'operation-zip',
        source_label: 'broken.zip',
        source_name: 'broken.zip',
        status: 'failed',
        error_code: 'SKILL_IMPORT_INVALID_ZIP',
        created_at: 1_700_000_000_000,
      },
    ]);

    render(<SkillsHubSettings withWrapper={false} />);

    await waitFor(() => expect(screen.getByTestId('skill-import-history-page')).toBeInTheDocument());
    expect(screen.getByText('Repair: create the zip again and import it')).toBeInTheDocument();
    expect(screen.queryByText('Repair: update the skill files and import again')).not.toBeInTheDocument();
  });

  it('does not render an available status tag for imported skills', async () => {
    mocks.listAvailableSkills.mockResolvedValue([
      {
        name: 'sample-single',
        description: 'Single folder import fixture.',
        location: '/tmp/user-skills/sample-single',
        is_custom: true,
        source: 'custom',
      },
    ]);

    render(<SkillsHubSettings withWrapper={false} />);

    const card = await screen.findByTestId('my-skill-card-sample-single');
    // Per-card source badges were removed (the tab/section already conveys origin);
    // the card shows only the name + description, no "Custom" / "Available" tag.
    expect(card.textContent).not.toContain('Custom');
    expect(screen.queryByText('Available')).not.toBeInTheDocument();
  });

  it('splits custom and official skills into two tabs, with auto-injected under Official', async () => {
    mocks.listAvailableSkills.mockResolvedValue([
      {
        name: 'cron',
        description: 'Auto injected cron skill.',
        location: '/tmp/builtin-skills/auto-inject/cron/SKILL.md',
        is_auto_inject: true,
        is_custom: false,
        source: 'builtin',
      },
      {
        name: 'officecli',
        description: 'Official builtin skill.',
        location: '/tmp/builtin-skills/officecli/SKILL.md',
        is_auto_inject: false,
        is_custom: false,
        source: 'builtin',
      },
      {
        name: 'sample-single',
        description: 'Single folder import fixture.',
        location: '/tmp/user-skills/sample-single',
        is_custom: true,
        source: 'custom',
      },
      {
        name: 'job-generated',
        description: 'Generated for a scheduled task.',
        location: '/tmp/cron/skills/job-generated',
        is_custom: false,
        source: 'cron',
      },
    ]);

    render(<SkillsHubSettings withWrapper={false} />);

    // Custom tab is active by default: shows the imported skill, not the builtin/auto ones.
    await waitFor(() => expect(screen.getByTestId('my-skill-card-sample-single')).toBeInTheDocument());
    expect(screen.queryByTestId('auto-skills-section')).not.toBeInTheDocument();
    expect(screen.queryByTestId('official-skill-card-officecli')).not.toBeInTheDocument();

    // Switch to the Official tab: official builtin list + auto-injected section appear.
    fireEvent.click(screen.getByTestId('settings-tab-official'));
    expect(screen.getByTestId('official-skill-card-officecli')).toBeInTheDocument();
    expect(screen.getByTestId('auto-skills-section')).toBeInTheDocument();
    expect(screen.getByText('cron')).toBeInTheDocument();
    // cron-source skills are never listed.
    expect(screen.queryByText('job-generated')).not.toBeInTheDocument();
    // The custom skill is not in the Official tab.
    expect(screen.queryByTestId('my-skill-card-sample-single')).not.toBeInTheDocument();
  });

  it('restores the originating tab and preserves it when opening another skill', async () => {
    searchParamsMock.state = { skillsTab: 'official' };
    mocks.listAvailableSkills.mockResolvedValue([
      {
        name: 'officecli',
        description: 'Official builtin skill.',
        location: '/tmp/builtin-skills/officecli/SKILL.md',
        is_auto_inject: false,
        is_custom: false,
        source: 'builtin',
      },
    ]);

    render(<SkillsHubSettings withWrapper={false} />);

    const card = await screen.findByTestId('official-skill-card-officecli');
    fireEvent.click(card);
    expect(searchParamsMock.navigate).toHaveBeenCalledWith('/settings/skills/detail/officecli', {
      state: { skillsTab: 'official' },
    });
  });

  it('renders the auto-injected skills hint without an Arco popup trigger', async () => {
    mocks.listAvailableSkills.mockResolvedValue([
      {
        name: 'officecli',
        description: 'Create, analyze, proofread, and modify Office documents.',
        location: '/tmp/builtin-skills/auto-inject/officecli/SKILL.md',
        is_auto_inject: true,
        is_custom: false,
        source: 'builtin',
      },
    ]);

    render(<SkillsHubSettings withWrapper={false} />);

    fireEvent.click(await screen.findByTestId('settings-tab-official'));

    const autoSection = screen.getByTestId('auto-skills-section');
    const nativeHint = Array.from(autoSection.querySelectorAll('[title]')).some(
      (el) =>
        el.getAttribute('title') ===
        'Loaded automatically into every conversation — no need to enable them; the agent decides when to use them.'
    );

    expect(nativeHint).toBe(true);
    expect(autoSection.querySelector('.arco-trigger')).not.toBeInTheDocument();
  });

  it('does not expose the local skills directory path on the skills page', async () => {
    render(<SkillsHubSettings withWrapper={false} />);

    await waitFor(() => expect(mocks.listAvailableSkills).toHaveBeenCalled());
    expect(screen.queryByText('/tmp/user-skills')).not.toBeInTheDocument();
  });

  it('surfaces server-provided size limits in the page description', async () => {
    render(<SkillsHubSettings withWrapper={false} />);

    await waitFor(() => expect(mocks.getSkillImportLimits).toHaveBeenCalled());
    expect(screen.getByText(/12 MB per file and 64 MB per skill/)).toBeInTheDocument();
  });

  describe('batch delete (Custom tab)', () => {
    const customSkills = [
      {
        name: 'skill-alpha',
        description: 'First custom skill.',
        location: '/tmp/user-skills/skill-alpha',
        is_auto_inject: false,
        is_custom: true,
        source: 'custom',
      },
      {
        name: 'skill-beta',
        description: 'Second custom skill.',
        location: '/tmp/user-skills/skill-beta',
        is_auto_inject: false,
        is_custom: true,
        source: 'custom',
      },
      {
        name: 'skill-gamma',
        description: 'Third custom skill.',
        location: '/tmp/user-skills/skill-gamma',
        is_auto_inject: false,
        is_custom: true,
        source: 'custom',
      },
    ];

    const confirmBatchDelete = async () => {
      // Modal.confirm is mocked; invoke the onOk callback the component passed in.
      await waitFor(() => expect(mocks.modalConfirm).toHaveBeenCalled());
      const config = mocks.modalConfirm.mock.calls.at(-1)?.[0] as { onOk?: () => Promise<void> };
      await config.onOk?.();
    };

    beforeEach(() => {
      mocks.listAvailableSkills.mockResolvedValue(customSkills);
      mocks.deleteSkill.mockResolvedValue(undefined);
    });

    it('hides batch manage entry when there are no custom skills', async () => {
      mocks.listAvailableSkills.mockResolvedValue([]);
      render(<SkillsHubSettings withWrapper={false} />);

      await waitFor(() => expect(mocks.listAvailableSkills).toHaveBeenCalled());
      expect(screen.queryByTestId('btn-batch-manage')).not.toBeInTheDocument();
    });

    it('enters batch mode: shows checkboxes, hides per-card delete buttons', async () => {
      render(<SkillsHubSettings withWrapper={false} />);

      await screen.findByTestId('my-skill-card-skill-alpha');
      expect(screen.getByTestId('btn-delete-skill-alpha')).toBeInTheDocument();

      fireEvent.click(screen.getByTestId('btn-batch-manage'));

      expect(screen.getByTestId('checkbox-skill-skill-alpha')).toBeInTheDocument();
      expect(screen.getByTestId('checkbox-skill-skill-beta')).toBeInTheDocument();
      expect(screen.queryByTestId('btn-delete-skill-alpha')).not.toBeInTheDocument();
      expect(screen.getByTestId('btn-batch-delete')).toBeDisabled();
    });

    it('selects skills and deletes them after confirmation', async () => {
      render(<SkillsHubSettings withWrapper={false} />);

      await screen.findByTestId('my-skill-card-skill-alpha');
      fireEvent.click(screen.getByTestId('btn-batch-manage'));

      fireEvent.click(screen.getByTestId('my-skill-card-skill-alpha'));
      fireEvent.click(screen.getByTestId('my-skill-card-skill-beta'));
      expect(screen.getByText('2 selected')).toBeInTheDocument();

      fireEvent.click(screen.getByTestId('btn-batch-delete'));
      await confirmBatchDelete();

      await waitFor(() => expect(mocks.deleteSkill).toHaveBeenCalledTimes(2));
      expect(mocks.deleteSkill).toHaveBeenCalledWith({ skill_name: 'skill-alpha' });
      expect(mocks.deleteSkill).toHaveBeenCalledWith({ skill_name: 'skill-beta' });
      await waitFor(() => expect(mocks.messageSuccess).toHaveBeenCalledWith('Deleted 2 skill(s)'));
      // Batch mode exits after deletion.
      await waitFor(() => expect(screen.queryByTestId('btn-batch-delete')).not.toBeInTheDocument());
    });

    it('select all toggles every visible skill', async () => {
      render(<SkillsHubSettings withWrapper={false} />);

      await screen.findByTestId('my-skill-card-skill-alpha');
      fireEvent.click(screen.getByTestId('btn-batch-manage'));

      const selectAll = screen.getByTestId('checkbox-select-all-skills');
      fireEvent.click(selectAll.querySelector('input') ?? selectAll);
      expect(screen.getByText('3 selected')).toBeInTheDocument();

      fireEvent.click(selectAll.querySelector('input') ?? selectAll);
      expect(screen.getByText('0 selected')).toBeInTheDocument();
    });

    it('shows partial warning when some deletions fail', async () => {
      mocks.deleteSkill.mockImplementation(({ skill_name }: { skill_name: string }) =>
        skill_name === 'skill-beta' ? Promise.reject(new Error('boom')) : Promise.resolve(undefined)
      );

      render(<SkillsHubSettings withWrapper={false} />);

      await screen.findByTestId('my-skill-card-skill-alpha');
      fireEvent.click(screen.getByTestId('btn-batch-manage'));
      fireEvent.click(screen.getByTestId('my-skill-card-skill-alpha'));
      fireEvent.click(screen.getByTestId('my-skill-card-skill-beta'));
      fireEvent.click(screen.getByTestId('btn-batch-delete'));
      await confirmBatchDelete();

      await waitFor(() => expect(mocks.messageWarning).toHaveBeenCalledWith('Deleted 1 skill(s), 1 failed'));
    });

    it('cancel exits batch mode and clears selection', async () => {
      render(<SkillsHubSettings withWrapper={false} />);

      await screen.findByTestId('my-skill-card-skill-alpha');
      fireEvent.click(screen.getByTestId('btn-batch-manage'));
      fireEvent.click(screen.getByTestId('my-skill-card-skill-alpha'));
      fireEvent.click(screen.getByTestId('btn-batch-cancel'));

      expect(screen.queryByTestId('checkbox-skill-skill-alpha')).not.toBeInTheDocument();
      expect(screen.getByTestId('btn-delete-skill-alpha')).toBeInTheDocument();
      expect(mocks.deleteSkill).not.toHaveBeenCalled();

      // Re-entering batch mode starts with a clean selection.
      fireEvent.click(screen.getByTestId('btn-batch-manage'));
      expect(screen.getByText('0 selected')).toBeInTheDocument();
    });
  });

  describe('skill governance status bar, filters, rollback conflict, and standby actions', () => {
    const governanceOverviewFixture = {
      revision: 20,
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
            rawDescriptionChars: 240,
            injectedDescriptionChars: 200,
            indexLineChars: 215,
            truncated: true,
          },
          usage30d: {
            status: 'ok',
            runtimeSessions: 5,
            runtimeShowCount: 6,
            runtimeCatCount: 1,
            memorySessions: 2,
            observedActiveDays: 4,
            lastUsedAt: 1797870000000,
            ageDays: 40,
            observationDays: 21,
            silentReadsUnobserved: true,
          },
          usedByAssistantIds: ['a-auto'],
          usedByDisabledAssistantCount: 1,
          canArchiveToExtra: false,
          archiveBlockers: ['STILL_ATTACHED'],
        },
        {
          name: 'cold-candidate',
          description: 'Rarely used skill.',
          source: 'custom',
          isBuiltin: false,
          isAutoInject: false,
          tier: 'dormant',
          tierSource: 'user',
          promptCost: {
            rawDescriptionChars: 18,
            injectedDescriptionChars: 18,
            indexLineChars: 38,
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
            ageDays: 10,
            observationDays: 21,
            silentReadsUnobserved: true,
          },
          usedByAssistantIds: [],
          usedByDisabledAssistantCount: 0,
          canArchiveToExtra: true,
          archiveBlockers: [],
        },
      ],
      roleTemplates: {
        controller: { skills: [], disabledAutoInjectSkills: [] },
        executor: { skills: ['ast-grep'], disabledAutoInjectSkills: [] },
        scout: { skills: [], disabledAutoInjectSkills: [] },
        specialist: { skills: [], disabledAutoInjectSkills: [] },
      },
      assistants: [
        {
          assistantId: 'a-auto',
          name: 'Auto Assistant',
          source: 'builtin',
          enabled: true,
          role: 'executor',
          skillsMode: 'auto',
          effectiveSkills: ['ast-grep'],
          templateDiff: { added: [], removed: [] },
        },
      ],
      auditSnapshot: {
        runId: 'gov-daily-1',
        generatedAt: '2026-12-22T06:30:10+09:00',
        stale: false,
        coverage: { runtimeLedger: true, memoryComplete: true, gaps: [] },
        suggestions: [
          {
            id: 'sug-1',
            skillName: 'cold-candidate',
            action: 'demote_to_dormant',
            reason: 'unused_30d',
            estimatedSavedChars: 38,
            affectedAssistantIds: [],
            canSuggestArchive: true,
          },
        ],
      },
      lastBackup: {
        backupId: 'bk-prev',
        createdAt: 1797871000000,
        summary: 'Synced executor template',
        canRollback: true,
      },
      dormantExtras: [
        {
          skillName: 'archived-old',
          description: 'Moved to extra-skills.',
          archivedAt: 1797872000000,
          extraPath: 'C:\\ExampleWorkspace\\.agents\\extra-skills\\archived-old',
        },
      ],
    };

    beforeEach(() => {
      mocks.listAvailableSkills.mockResolvedValue([
        {
          name: 'ast-grep',
          description: 'Structural code search.',
          location: '/tmp/user-skills/ast-grep',
          is_auto_inject: false,
          is_custom: true,
          source: 'custom',
        },
        {
          name: 'cold-candidate',
          description: 'Rarely used skill.',
          location: '/tmp/user-skills/cold-candidate',
          is_auto_inject: false,
          is_custom: true,
          source: 'custom',
        },
      ]);
      mocks.assistantsList.mockResolvedValue([
        {
          id: 'a-auto',
          source: 'builtin',
          name: 'Auto Assistant',
          name_i18n: {},
          description_i18n: {},
          enabled: true,
          sort_order: 0,
          agent_id: 'a1',
          enabled_skills: [],
          custom_skill_names: [],
          disabled_builtin_skills: [],
          context_i18n: {},
          prompts: [],
          prompts_i18n: {},
          models: [],
          agent_status: 'ready',
          team_selectable: true,
          deletable: false,
        },
      ]);
      mocks.governanceOverview.mockResolvedValue(governanceOverviewFixture);
      mocks.governanceApply.mockResolvedValue({
        revision: 21,
        operationId: 'op-1',
        backupId: 'bk-2',
        updatedAssistantIds: [],
        skippedSuggestions: [],
        warnings: [],
      });
      mocks.governanceRefreshSuggestions.mockResolvedValue({
        status: 'ingested',
        auditSnapshot: governanceOverviewFixture.auditSnapshot,
      });
    });

    const renderIsolated = () =>
      render(
        <SWRConfig value={{ provider: () => new Map(), dedupingInterval: 0 }}>
          <SkillsHubSettings withWrapper={false} />
        </SWRConfig>
      );

    it('renders status bar with suggestion banner, card badges, Arco tier filter buttons, and archived standby list', async () => {
      renderIsolated();

      expect(await screen.findByTestId('skill-governance-status-bar')).toBeInTheDocument();
      expect(screen.queryByTestId('governance-insufficient-data-banner')).not.toBeInTheDocument();
      expect(screen.getByTestId('btn-open-suggestions-drawer')).toHaveTextContent('Review & preview (1)');

      // S1: tier filter controls use Arco Button and tier select uses Arco Select (no raw <select>)
      const filterAllBtn = screen.getByTestId('tier-filter-all');
      expect(filterAllBtn.classList.contains('arco-btn')).toBe(true);
      const tierSelectEl = screen.getByTestId('select-skill-tier-ast-grep');
      expect(tierSelectEl.tagName).not.toBe('SELECT');
      expect(tierSelectEl.classList.contains('arco-select')).toBe(true);

      // Card metrics: prompt cost + truncated badge + deduplicated active days (NEVER summed 5+2=7) + observing badge
      expect(screen.getByTestId('skill-prompt-cost-ast-grep')).toHaveTextContent('215 chars');
      expect(screen.getByTestId('skill-truncated-badge-ast-grep')).toHaveTextContent('Truncated (>200)');
      const astUsageBadge = screen.getByTestId('skill-usage-badge-ast-grep');
      expect(astUsageBadge).toHaveTextContent('Active · 4d');
      expect(astUsageBadge.textContent).not.toContain('7');
      expect(screen.getByTestId('skill-usage-badge-cold-candidate')).toHaveTextContent('Observing 10/21d');
      expect(screen.getByTestId('skill-disabled-used-by-ast-grep')).toHaveTextContent('+1 disabled');
      expect(screen.getByTestId('btn-archive-skill-cold-candidate')).toBeInTheDocument();

      // Quick tier filter capsules
      fireEvent.click(screen.getByTestId('tier-filter-dormant'));
      expect(screen.queryByTestId('my-skill-card-ast-grep')).not.toBeInTheDocument();
      expect(screen.getByTestId('my-skill-card-cold-candidate')).toBeInTheDocument();

      // Archived standby pill renders dormantExtras with restore button
      fireEvent.click(screen.getByTestId('tier-filter-archived'));
      expect(screen.getByTestId('dormant-extra-card-archived-old')).toBeInTheDocument();
      expect(screen.getByTestId('btn-restore-skill-archived-old')).toBeInTheDocument();

      // Refresh suggestions button triggers POST /suggestions/refresh
      fireEvent.click(screen.getByTestId('btn-refresh-suggestions'));
      await waitFor(() => expect(mocks.governanceRefreshSuggestions).toHaveBeenCalledTimes(1));
      expect(mocks.messageSuccess).toHaveBeenCalledWith('Latest daily governance snapshot ingested');
    });

    it('shows insufficient-data banner when either memoryComplete or runtimeLedger is false (A2)', async () => {
      mocks.governanceOverview.mockResolvedValueOnce({
        ...governanceOverviewFixture,
        auditSnapshot: {
          runId: 'gov-daily-incomplete-ledger',
          generatedAt: '2026-12-22T06:30:10+09:00',
          stale: false,
          coverage: { runtimeLedger: false, memoryComplete: true, gaps: ['runtime_ledger_incomplete'] },
          suggestions: [],
        },
      });

      const { unmount } = renderIsolated();
      expect(await screen.findByTestId('governance-insufficient-data-banner')).toHaveTextContent(
        'Insufficient data — automatic demotion was skipped in this run.'
      );
      unmount();

      mocks.governanceOverview.mockResolvedValueOnce({
        ...governanceOverviewFixture,
        auditSnapshot: {
          runId: 'gov-daily-incomplete-memory',
          generatedAt: '2026-12-22T06:30:10+09:00',
          stale: false,
          coverage: { runtimeLedger: true, memoryComplete: false, gaps: ['stale_index'] },
          suggestions: [],
        },
      });

      renderIsolated();
      expect(await screen.findByTestId('governance-insufficient-data-banner')).toHaveTextContent(
        'Insufficient data — automatic demotion was skipped in this run.'
      );
    });

    it('updates skill tier via Arco Select click and keyboard without opening detail page (S1)', async () => {
      renderIsolated();

      const tierSelect = await screen.findByTestId('select-skill-tier-ast-grep');
      expect(tierSelect.tagName).not.toBe('SELECT');

      // Click interaction: open dropdown and select "Core pinned"
      fireEvent.click(tierSelect);
      const coreOption = await screen.findByRole('option', { name: 'Core pinned' });
      fireEvent.click(coreOption);

      await waitFor(() =>
        expect(mocks.governanceApply).toHaveBeenCalledWith({
          expectedRevision: 20,
          action: { type: 'set_config', skillTiers: { 'ast-grep': 'core' } },
        })
      );
      expect(searchParamsMock.navigate).not.toHaveBeenCalled();

      // Keyboard interaction: Enter opens Arco Select popup, ArrowUp selects previous tier, Enter commits without card navigation
      mocks.governanceApply.mockClear();
      const coldTierSelect = screen.getByTestId('select-skill-tier-cold-candidate');
      fireEvent.focus(coldTierSelect);
      fireEvent.keyDown(coldTierSelect, { key: 'Enter', code: 'Enter', keyCode: 13 });
      fireEvent.keyDown(coldTierSelect, { key: 'ArrowUp', code: 'ArrowUp', keyCode: 38 });
      fireEvent.keyDown(coldTierSelect, { key: 'Enter', code: 'Enter', keyCode: 13 });

      await waitFor(() =>
        expect(mocks.governanceApply).toHaveBeenCalledWith({
          expectedRevision: 20,
          action: { type: 'set_config', skillTiers: { 'cold-candidate': 'role' } },
        })
      );
      expect(searchParamsMock.navigate).not.toHaveBeenCalled();
    });

    it('locks rollback target backup and revision and invalidates modal when refreshed backup changes (B1)', async () => {
      const rev21Overview = {
        ...governanceOverviewFixture,
        revision: 21,
        lastBackup: {
          backupId: 'bk-21',
          createdAt: 1797875000000,
          summary: 'Newer apply backup',
          canRollback: true,
        },
      };
      mocks.governanceOverview
        .mockResolvedValueOnce(governanceOverviewFixture)
        .mockResolvedValueOnce(rev21Overview)
        .mockResolvedValue(rev21Overview);
      mocks.governanceRollback.mockRejectedValueOnce(
        Object.assign(new Error('undo conflict'), {
          name: 'BackendHttpError',
          status: 409,
          code: 'SKILL_GOVERNANCE_UNDO_CONFLICT',
          details: { conflicts: ['a-auto'] },
        })
      );

      renderIsolated();

      const rollbackBtn = await screen.findByTestId('btn-rollback-governance');
      fireEvent.click(rollbackBtn);

      await waitFor(() => expect(mocks.modalConfirm).toHaveBeenCalled());
      const confirmCfg = mocks.modalConfirm.mock.calls.at(-1)?.[0] as { onOk?: () => Promise<void> };
      await confirmCfg.onOk?.();

      // First rollback MUST carry locked revision 20 and NEVER include backupId
      expect(mocks.governanceRollback).toHaveBeenCalledTimes(1);
      expect(mocks.governanceRollback).toHaveBeenCalledWith({ expectedRevision: 20 });
      expect(mocks.governanceRollback.mock.calls[0]?.[0]).not.toHaveProperty('backupId');

      // Because refresh saw backup change from bk-prev -> bk-21, force-rollback modal MUST be invalidated
      await waitFor(() => expect(mocks.messageWarning).toHaveBeenCalled());
      expect(screen.queryByTestId('rollback-conflict-modal')).not.toBeInTheDocument();
      // Must NEVER send expectedRevision=21, force=true against the newer backup
      expect(mocks.governanceRollback).not.toHaveBeenCalledWith(
        expect.objectContaining({ expectedRevision: 21, force: true })
      );
    });

    it('handles rollback 409 SKILL_GOVERNANCE_UNDO_CONFLICT when backup is unchanged by sending original locked revision without backupId', async () => {
      mocks.governanceRollback
        .mockRejectedValueOnce(
          Object.assign(new Error('undo conflict'), {
            name: 'BackendHttpError',
            status: 409,
            code: 'SKILL_GOVERNANCE_UNDO_CONFLICT',
            details: { conflicts: ['a-auto'] },
          })
        )
        .mockResolvedValueOnce({
          revision: 21,
          restoredAssistantIds: ['a-auto'],
          skippedDeletedAssistants: [],
          conflicts: ['a-auto'],
        });

      renderIsolated();

      const rollbackBtn = await screen.findByTestId('btn-rollback-governance');
      fireEvent.click(rollbackBtn);

      await waitFor(() => expect(mocks.modalConfirm).toHaveBeenCalled());
      const confirmCfg = mocks.modalConfirm.mock.calls.at(-1)?.[0] as { onOk?: () => Promise<void> };
      await confirmCfg.onOk?.();

      expect(await screen.findByTestId('rollback-conflict-modal')).toHaveTextContent('Auto Assistant');
      fireEvent.click(screen.getByTestId('btn-force-rollback'));

      await waitFor(() =>
        expect(mocks.governanceRollback).toHaveBeenLastCalledWith({
          expectedRevision: 20,
          force: true,
        })
      );
      expect(mocks.governanceRollback.mock.calls.at(-1)?.[0]).not.toHaveProperty('backupId');
    });

    it('refreshes main skill cards immediately after cold standby archive and keeps card untouched on preflight cancel (B4)', async () => {
      let currentSkills = [
        {
          name: 'ast-grep',
          description: 'Structural code search.',
          location: '/tmp/user-skills/ast-grep',
          is_auto_inject: false,
          is_custom: true,
          source: 'custom',
        },
        {
          name: 'cold-candidate',
          description: 'Rarely used skill.',
          location: '/tmp/user-skills/cold-candidate',
          is_auto_inject: false,
          is_custom: true,
          source: 'custom',
        },
      ];
      mocks.listAvailableSkills.mockImplementation(() => Promise.resolve(currentSkills));
      mocks.governanceColdStandby.mockImplementation(
        async (params: { action: 'archive' | 'restore'; skillName: string; dryRun?: boolean }) => {
          if (params.dryRun) {
            return {
              dryRun: true,
              revision: 20,
              skillName: params.skillName,
              location: 'primary',
              blockers: [],
              cliTargets: [],
            };
          }
          currentSkills = currentSkills.filter((s) => s.name !== params.skillName);
          return {
            dryRun: false,
            revision: 21,
            skillName: params.skillName,
            location: 'extra',
            blockers: [],
            cliTargets: [],
          };
        }
      );

      renderIsolated();

      expect(await screen.findByTestId('my-skill-card-cold-candidate')).toBeInTheDocument();
      expect(mocks.listAvailableSkills).toHaveBeenCalledTimes(1);

      // Open archive modal -> preflight dryRun only, then cancel -> no real archive, no list reload
      fireEvent.click(screen.getByTestId('btn-archive-skill-cold-candidate'));
      await waitFor(() => expect(screen.getByTestId('cold-standby-ready')).toBeInTheDocument());
      fireEvent.click(screen.getByTestId('btn-cancel-cold-standby'));
      expect(mocks.governanceColdStandby).toHaveBeenCalledTimes(1);
      expect(mocks.governanceColdStandby).toHaveBeenCalledWith(expect.objectContaining({ dryRun: true }));
      expect(mocks.listAvailableSkills).toHaveBeenCalledTimes(1);
      expect(screen.getByTestId('my-skill-card-cold-candidate')).toBeInTheDocument();

      // Reopen and confirm archive -> main skill list refreshes and archived card disappears immediately
      fireEvent.click(screen.getByTestId('btn-archive-skill-cold-candidate'));
      await waitFor(() => expect(screen.getByTestId('cold-standby-ready')).toBeInTheDocument());
      fireEvent.click(screen.getByTestId('btn-confirm-cold-standby'));

      await waitFor(() => expect(mocks.listAvailableSkills).toHaveBeenCalledTimes(2));
      await waitFor(() => expect(screen.queryByTestId('my-skill-card-cold-candidate')).not.toBeInTheDocument());
      expect(screen.getByTestId('my-skill-card-ast-grep')).toBeInTheDocument();
    });

    it('refreshes main skill cards immediately after restoring a skill from archived standby (B4)', async () => {
      let currentSkills = [
        {
          name: 'ast-grep',
          description: 'Structural code search.',
          location: '/tmp/user-skills/ast-grep',
          is_auto_inject: false,
          is_custom: true,
          source: 'custom',
        },
      ];
      mocks.listAvailableSkills.mockImplementation(() => Promise.resolve(currentSkills));
      mocks.governanceColdStandby.mockImplementation(
        async (params: { action: 'archive' | 'restore'; skillName: string; dryRun?: boolean }) => {
          if (params.dryRun) {
            return {
              dryRun: true,
              revision: 20,
              skillName: params.skillName,
              location: 'extra',
              blockers: [],
              cliTargets: [],
            };
          }
          currentSkills = [
            ...currentSkills,
            {
              name: params.skillName,
              description: 'Moved to extra-skills.',
              location: `/tmp/user-skills/${params.skillName}`,
              is_auto_inject: false,
              is_custom: true,
              source: 'custom',
            },
          ];
          return {
            dryRun: false,
            revision: 21,
            skillName: params.skillName,
            location: 'primary',
            blockers: [],
            cliTargets: [],
          };
        }
      );

      renderIsolated();

      expect(await screen.findByTestId('my-skill-card-ast-grep')).toBeInTheDocument();
      expect(screen.queryByTestId('my-skill-card-archived-old')).not.toBeInTheDocument();
      expect(mocks.listAvailableSkills).toHaveBeenCalledTimes(1);

      fireEvent.click(screen.getByTestId('tier-filter-archived'));
      fireEvent.click(await screen.findByTestId('btn-restore-skill-archived-old'));
      await waitFor(() => expect(screen.getByTestId('cold-standby-ready')).toBeInTheDocument());
      fireEvent.click(screen.getByTestId('btn-confirm-cold-standby'));

      await waitFor(() => expect(mocks.listAvailableSkills).toHaveBeenCalledTimes(2));

      fireEvent.click(screen.getByTestId('tier-filter-all'));
      expect(await screen.findByTestId('my-skill-card-archived-old')).toBeInTheDocument();
    });

    it('saves updated observation window days within 14-30 range via set_config', async () => {
      renderIsolated();

      const inputContainer = await screen.findByTestId('input-observation-days');
      const input = inputContainer.querySelector('input') ?? inputContainer;
      fireEvent.change(input, { target: { value: '14' } });
      fireEvent.blur(input);

      const saveBtn = await screen.findByTestId('btn-save-observation-days');
      fireEvent.click(saveBtn);

      await waitFor(() =>
        expect(mocks.governanceApply).toHaveBeenCalledWith({
          expectedRevision: 20,
          action: { type: 'set_config', observationDays: 14 },
        })
      );
    });

    it('keeps audit drawer entry persistent with 0 suggestions, renders two-line status bar, origin badges, and synced refresh toast', async () => {
      mocks.governanceOverview.mockResolvedValue({
        ...governanceOverviewFixture,
        skills: [
          {
            ...governanceOverviewFixture.skills[0]!,
            usage30d: {
              ...governanceOverviewFixture.skills[0]!.usage30d,
              status: 'insufficient_data',
              runtimeSessions: 5,
              runtimeProtocolLoads: 3,
              memorySessions: 2,
              observedActiveDays: 4,
              observedActiveDays7d: 2,
              memoryActiveDays30d: 2,
            },
          },
          governanceOverviewFixture.skills[1]!,
        ],
        hiddenSkills: [{ name: 'aihot', source: 'user', reason: 'deleted', isBuiltin: false }],
        catalogSync: { refreshedCount: 0, staleCount: 1, hiddenCount: 1, lastRefreshedAt: 1798236580572 },
        auditSnapshot: {
          runId: 'gov-daily-v2-zero-sug',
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
              sourceLimits: { codex: 'shell_only', claude: 'skill_tool_hidden' },
            },
          },
          eligibility: {
            eligible: false,
            blockers: ['ledger_immature', 'index_lagging', 'source_blind'],
            ledgerReadyAtMs: 1800497401035,
          },
          assets: {
            summary: {
              sharedPrimaryCount: 45,
              sharedExtraCount: 26,
              coreExportCount: 70,
              coreBuiltinCount: 27,
              unionCount: 76,
              attentionCount: 2,
              infoCount: 1,
              compareScope: 'skill_md_lf_only',
            },
            items: [
              {
                name: 'ast-grep',
                origins: ['shared_primary'],
                status: 'catalog_stale',
                lastCommitAtMs: 1735689600000,
              },
            ],
            findings: [
              {
                id: 'catalog_stale:ast-grep',
                code: 'catalog_stale',
                severity: 'attention',
                skillName: 'ast-grep',
                canRefreshInApp: true,
              },
              {
                id: 'headroom_low:primary',
                code: 'headroom_low',
                severity: 'attention',
              },
            ],
          },
          suggestions: [],
        },
      });
      mocks.governanceRefreshSuggestions.mockResolvedValueOnce({
        status: 'ingested',
        catalogRefreshedCount: 2,
        auditSnapshot: null,
      });

      renderIsolated();

      // Row 1: Observable coverage
      const coverageRow = await screen.findByTestId('governance-coverage-row');
      expect(coverageRow).toHaveTextContent('Scanned 812 / 3623 sessions (cached 751, skipped blind 2060)');
      expect(coverageRow).toHaveTextContent('Codex CLI / silent reads excluded');

      // Row 2: Demotion eligibility blockers clearly separated from coverage
      const eligibilityRow = screen.getByTestId('governance-eligibility-row');
      expect(eligibilityRow).toHaveTextContent('Auto-demotion suggestions: Disabled');
      expect(eligibilityRow).toHaveTextContent('Runtime ledger < 30 days');
      expect(eligibilityRow).toHaveTextContent('Shared memory index lagging');
      expect(eligibilityRow).toHaveTextContent('Source blind spot (Codex CLI / unobservable reads)');

      // Active skill is NOT masked as "Insufficient data" even when eligibility is false
      const astUsage = screen.getByTestId('skill-usage-badge-ast-grep');
      expect(astUsage).toHaveTextContent('Active · 4d');
      expect(astUsage.getAttribute('title')).toContain('7d: 2');
      expect(astUsage.getAttribute('title')).toContain('protocol 3');
      expect(screen.getByTestId('skill-last-used-ast-grep')).toBeInTheDocument();

      // Origin badge + stale status + neutral muted updated date (not warning/danger)
      expect(screen.getByTestId('skill-origin-badge-ast-grep-shared_primary')).toHaveTextContent('Shared primary');
      expect(screen.getByTestId('skill-asset-status-ast-grep')).toHaveTextContent('Description stale');
      const updatedEl = screen.getByTestId('skill-updated-at-ast-grep');
      expect(updatedEl).toHaveTextContent('Updated');
      expect(updatedEl.className).not.toContain('danger');
      expect(updatedEl.className).not.toContain('warning');

      // Persistent audit drawer button works with 0 suggestions and opens Findings tab
      const openDrawerBtn = screen.getByTestId('btn-open-suggestions-drawer');
      expect(openDrawerBtn).toHaveTextContent('Audit & asset health (2)');
      fireEvent.click(openDrawerBtn);
      expect(await screen.findByTestId('drawer-findings-panel')).toBeInTheDocument();

      // Refresh with catalogRefreshedCount > 0 and status=ingested reloads skills and shows merged toast
      fireEvent.click(screen.getByTestId('btn-refresh-suggestions'));
      await waitFor(() =>
        expect(mocks.messageSuccess).toHaveBeenCalledWith(
          'Synced 2 skill description(s) from disk and refreshed the audit snapshot'
        )
      );
      expect(mocks.messageInfo).not.toHaveBeenCalled();
      expect(mocks.messageWarning).not.toHaveBeenCalled();
      await waitFor(() => expect(mocks.listAvailableSkills).toHaveBeenCalledTimes(2));
    });

    it.each([
      {
        status: 'already_latest' as const,
        auditSnapshot: governanceOverviewFixture.auditSnapshot,
        expectedChannel: 'info' as const,
        expectedStatusMsg: 'Governance suggestions are already up to date',
      },
      {
        status: 'no_staging_file' as const,
        auditSnapshot: null,
        expectedChannel: 'info' as const,
        expectedStatusMsg: 'No new daily audit snapshot found in exchange folder',
      },
      {
        status: 'isolated_disabled' as const,
        auditSnapshot: null,
        expectedChannel: 'warning' as const,
        expectedStatusMsg: 'Suggestion ingestion is disabled in isolated mode without configured exchange path',
      },
    ])(
      'reloads skills and separates catalog sync toast from actual ingestion status when catalogRefreshedCount > 0 and status=$status',
      async ({ status, auditSnapshot, expectedChannel, expectedStatusMsg }) => {
        mocks.governanceRefreshSuggestions.mockResolvedValueOnce({
          status,
          catalogRefreshedCount: 2,
          auditSnapshot,
        });

        renderIsolated();
        await screen.findByTestId('my-skill-card-ast-grep');
        expect(mocks.listAvailableSkills).toHaveBeenCalledTimes(1);

        fireEvent.click(screen.getByTestId('btn-refresh-suggestions'));

        await waitFor(() => expect(mocks.listAvailableSkills).toHaveBeenCalledTimes(2));
        await waitFor(() =>
          expect(mocks.messageSuccess).toHaveBeenCalledWith('Synced 2 skill description(s) from disk')
        );
        expect(mocks.messageSuccess).not.toHaveBeenCalledWith(
          'Synced 2 skill description(s) from disk and refreshed the audit snapshot'
        );
        if (expectedChannel === 'info') {
          expect(mocks.messageInfo).toHaveBeenCalledWith(expectedStatusMsg);
          expect(mocks.messageWarning).not.toHaveBeenCalled();
        } else {
          expect(mocks.messageWarning).toHaveBeenCalledWith(expectedStatusMsg);
          expect(mocks.messageInfo).not.toHaveBeenCalled();
        }
      }
    );

    it('treats a cross-day rolled-out memory skill (memoryActiveDays30d=0, memorySessions=1) as non-active and includes it in unobserved-30d filter', async () => {
      mocks.governanceOverview.mockResolvedValue({
        ...governanceOverviewFixture,
        skills: [
          {
            ...governanceOverviewFixture.skills[0]!,
            usage30d: {
              ...governanceOverviewFixture.skills[0]!.usage30d,
              status: 'ok',
              runtimeSessions: 0,
              runtimeShowCount: 0,
              runtimeCatCount: 0,
              runtimeProtocolLoads: 0,
              runtimeNativeCalls: 0,
              observedActiveDays: 0,
              observedActiveDays7d: 0,
              memoryActiveDays30d: 0,
              memorySessions: 1,
              ageDays: 40,
              observationDays: 21,
            },
          },
          governanceOverviewFixture.skills[1]!,
        ],
      });

      renderIsolated();

      const astUsage = await screen.findByTestId('skill-usage-badge-ast-grep');
      expect(astUsage.getAttribute('data-usage-kind')).toBe('low');
      expect(astUsage).not.toHaveTextContent('Recently active');
      expect(screen.queryByTestId('skill-last-used-ast-grep')).not.toBeInTheDocument();

      const unobservedBtn = screen.getByTestId('tier-filter-unobserved_30d');
      expect(unobservedBtn).toHaveTextContent('Unobserved 30d (2)');

      fireEvent.click(unobservedBtn);
      expect(screen.getByTestId('my-skill-card-ast-grep')).toBeInTheDocument();
      expect(screen.getByTestId('my-skill-card-cold-candidate')).toBeInTheDocument();
    });

    it('provides pure unobserved-30d Arco filter with blind-spot reminder and zero batch actions', async () => {
      renderIsolated();

      await screen.findByTestId('my-skill-card-ast-grep');
      // Enter batch mode first, then switch to unobserved_30d -> must exit batch mode & hide batch manage
      fireEvent.click(screen.getByTestId('btn-batch-manage'));
      expect(screen.getByTestId('btn-batch-delete')).toBeInTheDocument();

      const unobservedBtn = screen.getByTestId('tier-filter-unobserved_30d');
      expect(unobservedBtn.classList.contains('arco-btn')).toBe(true);
      expect(unobservedBtn).toHaveTextContent('Unobserved 30d (1)');

      fireEvent.click(unobservedBtn);

      // Shows only unobserved skill (cold-candidate), hides active skill (ast-grep)
      expect(screen.queryByTestId('my-skill-card-ast-grep')).not.toBeInTheDocument();
      expect(screen.getByTestId('my-skill-card-cold-candidate')).toBeInTheDocument();

      // Fixed blind-spot reminder visible, batch controls completely absent
      expect(screen.getByTestId('unobserved-30d-notice')).toHaveTextContent(
        'Unobserved does not mean unused (Codex CLI and direct file reads are not visible).'
      );
      expect(screen.queryByTestId('btn-batch-manage')).not.toBeInTheDocument();
      expect(screen.queryByTestId('btn-batch-delete')).not.toBeInTheDocument();
      expect(screen.queryByTestId('checkbox-skill-cold-candidate')).not.toBeInTheDocument();
    });

    it('degrades gracefully on legacy snapshots without observed/eligibility/assets fields', async () => {
      mocks.governanceOverview.mockResolvedValue({
        ...governanceOverviewFixture,
        auditSnapshot: {
          runId: 'legacy-1',
          generatedAt: '2026-12-22T06:30:10+09:00',
          stale: false,
          coverage: { runtimeLedger: true, memoryComplete: true, gaps: [] },
          suggestions: [],
        },
      });

      renderIsolated();

      const coverageRow = await screen.findByTestId('governance-coverage-row');
      expect(coverageRow).toHaveTextContent('Coverage breakdown unavailable in legacy snapshot');
      expect(coverageRow.textContent).not.toContain('0 / 0');

      const openDrawerBtn = screen.getByTestId('btn-open-suggestions-drawer');
      expect(openDrawerBtn).toHaveTextContent('Audit & asset health');
      fireEvent.click(openDrawerBtn);
      expect(await screen.findByTestId('audit-assets-legacy-fallback')).toHaveTextContent(
        'Cross-source asset inventory is not included in this snapshot'
      );
    });
  });
});
