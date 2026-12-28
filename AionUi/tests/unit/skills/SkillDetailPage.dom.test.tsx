import React from 'react';
/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 *
 * Unit tests for SkillDetailPage: info card (with governance tier, prompt cost,
 * 30d usage), authoritative used-by list (including auto-mode assistants), and
 * attach/detach via unified skillGovernance.apply for both custom & built-in assistants.
 */

import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { SWRConfig } from 'swr';
import { describe, it, expect, beforeEach, vi } from 'vitest';
import type { SkillGovernanceOverview } from '@/common/types/skillGovernance';

const mocks = vi.hoisted(() => ({
  listAvailableSkills: vi.fn(),
  listSkillFiles: vi.fn(),
  readSkillFile: vi.fn(),
  assistantsList: vi.fn(),
  assistantsUpdate: vi.fn(),
  governanceOverview: vi.fn(),
  governanceApply: vi.fn(),
  governanceColdStandby: vi.fn(),
  talkToButler: vi.fn(),
  messageError: vi.fn(),
  messageSuccess: vi.fn(),
  messageWarning: vi.fn(),
  navigate: vi.fn(),
  params: { skillName: 'demo-skill' } as { skillName: string },
  locationState: { skillsTab: 'custom' } as { skillsTab: 'custom' | 'official' },
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    fs: {
      listAvailableSkills: { invoke: mocks.listAvailableSkills },
      listSkillFiles: { invoke: mocks.listSkillFiles },
      readSkillFile: { invoke: mocks.readSkillFile },
    },
    assistants: {
      list: { invoke: mocks.assistantsList },
      update: { invoke: mocks.assistantsUpdate },
    },
    skillGovernance: {
      overview: { invoke: mocks.governanceOverview },
      apply: { invoke: mocks.governanceApply },
      coldStandby: { invoke: mocks.governanceColdStandby },
    },
  },
}));

vi.mock('@/renderer/hooks/assistant/useTalkToButler', () => ({
  useTalkToButler: () => mocks.talkToButler,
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
    },
    Tree: ({ treeData }: { treeData?: Array<{ name: string; relativePath: string }> }) => (
      <div data-testid='skill-file-tree'>
        {(treeData ?? []).map((node) => (
          <span key={node.relativePath}>{node.name}</span>
        ))}
      </div>
    ),
  };
});

vi.mock('react-router-dom', () => ({
  useNavigate: () => mocks.navigate,
  useParams: () => mocks.params,
  useLocation: () => ({
    pathname: `/settings/skills/detail/${mocks.params.skillName}`,
    state: mocks.locationState,
  }),
}));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (k: string, options?: Record<string, unknown>) => {
      const template = typeof options?.defaultValue === 'string' ? options.defaultValue : k;
      return template.replace(/\{\{(\w+)\}\}/g, (_, key: string) => String(options?.[key] ?? ''));
    },
    i18n: { language: 'en' },
  }),
}));

vi.mock('@/renderer/pages/settings/components/SettingsPageWrapper', () => ({
  default: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
}));

vi.mock('@/renderer/pages/conversation/Preview/components/viewers/MarkdownViewer', () => ({
  default: ({ content }: { content: string }) => <div data-testid='markdown-viewer'>{content}</div>,
}));

vi.mock('@/renderer/pages/conversation/Preview/components/editors/CodeEditor', () => ({
  default: ({ value, readOnly }: { value: string; readOnly?: boolean }) => (
    <div data-testid='code-editor' data-read-only={String(Boolean(readOnly))}>
      {value}
    </div>
  ),
}));

import SkillDetailPage from '@/renderer/pages/settings/SkillsSettings/SkillDetailPage';
import { getAssistantsUsingSkill } from '@/renderer/pages/settings/SkillsSettings/SkillUsedByStack';

const makeAssistant = (overrides: Record<string, unknown>) => ({
  id: 'a1',
  source: 'user',
  name: 'Assistant One',
  name_i18n: {},
  description_i18n: {},
  enabled: true,
  sort_order: 0,
  agent_id: 'agent-1',
  enabled_skills: [],
  custom_skill_names: [],
  disabled_builtin_skills: [],
  context_i18n: {},
  prompts: [],
  prompts_i18n: {},
  models: [],
  agent_status: 'ready',
  team_selectable: true,
  deletable: true,
  ...overrides,
});

const baseOverview: SkillGovernanceOverview = {
  revision: 9,
  settings: { observationDays: 21 },
  indexFixedChars: 312,
  skills: [
    {
      name: 'demo-skill',
      description: 'A demo skill.',
      source: 'custom',
      isBuiltin: false,
      isAutoInject: false,
      tier: 'role',
      tierSource: 'default',
      promptCost: {
        rawDescriptionChars: 245,
        injectedDescriptionChars: 200,
        indexLineChars: 218,
        truncated: true,
      },
      usage30d: {
        status: 'ok',
        runtimeSessions: 4,
        runtimeShowCount: 5,
        runtimeCatCount: 1,
        runtimeProtocolLoads: 2,
        memorySessions: 2,
        memoryActiveDays30d: 2,
        observedActiveDays: 3,
        observedActiveDays7d: 1,
        lastUsedAt: 1797870000000,
        ageDays: 40,
        observationDays: 21,
        silentReadsUnobserved: true,
      },
      // Includes a1 (fixed), b1 (builtin, auto mode with empty enabled_skills!)
      usedByAssistantIds: ['a1', 'b1'],
      usedByDisabledAssistantCount: 0,
      canArchiveToExtra: false,
      archiveBlockers: ['STILL_ATTACHED'],
    },
  ],
  roleTemplates: {
    controller: { skills: [], disabledAutoInjectSkills: [] },
    executor: { skills: ['demo-skill'], disabledAutoInjectSkills: [] },
    scout: { skills: [], disabledAutoInjectSkills: [] },
    specialist: { skills: [], disabledAutoInjectSkills: [] },
  },
  assistants: [
    {
      assistantId: 'a1',
      name: 'Writer',
      source: 'user',
      enabled: true,
      role: 'executor',
      skillsMode: 'fixed',
      effectiveSkills: ['demo-skill'],
      templateDiff: { added: [], removed: [] },
    },
    {
      assistantId: 'a2',
      name: 'Coder',
      source: 'user',
      enabled: true,
      role: 'executor',
      skillsMode: 'fixed',
      effectiveSkills: [],
      templateDiff: { added: [], removed: ['demo-skill'] },
    },
    {
      assistantId: 'b1',
      name: 'Butler',
      source: 'builtin',
      enabled: true,
      role: 'controller',
      skillsMode: 'auto',
      effectiveSkills: ['demo-skill'],
      templateDiff: { added: ['demo-skill'], removed: [] },
    },
    {
      assistantId: 'b2',
      name: 'Reviewer Builtin',
      source: 'builtin',
      enabled: true,
      role: 'scout',
      skillsMode: 'fixed',
      effectiveSkills: [],
      templateDiff: { added: [], removed: [] },
    },
  ],
  auditSnapshot: {
    runId: 'gov-daily-detail',
    generatedAt: '2026-12-27T06:30:00+09:00',
    stale: false,
    coverage: { runtimeLedger: true, memoryComplete: true, gaps: [] },
    assets: {
      items: [
        {
          name: 'demo-skill',
          origins: ['shared_primary'],
          status: 'variant_drift',
          lastCommitAtMs: 1795600000000,
        },
      ],
    },
    suggestions: [],
  },
  lastBackup: null,
  dormantExtras: [],
};

const renderPage = () =>
  render(
    <SWRConfig value={{ provider: () => new Map(), dedupingInterval: 0 }}>
      <SkillDetailPage />
    </SWRConfig>
  );

describe('getAssistantsUsingSkill', () => {
  it('matches enabled_skills and custom_skill_names, and prefers authoritative IDs when provided', () => {
    const assistants = [
      makeAssistant({ id: 'a1', enabled_skills: ['demo-skill'] }),
      makeAssistant({ id: 'a2', custom_skill_names: ['demo-skill'] }),
      makeAssistant({ id: 'a3', enabled_skills: ['other'] }),
      makeAssistant({ id: 'a-auto', enabled_skills: [] }),
    ] as never[];
    expect(getAssistantsUsingSkill('demo-skill', assistants).map((a) => a.id)).toEqual(['a1', 'a2']);
    expect(getAssistantsUsingSkill('demo-skill', assistants, ['a1', 'a-auto']).map((a) => a.id)).toEqual([
      'a1',
      'a-auto',
    ]);
  });
});

describe('SkillDetailPage', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.params.skillName = 'demo-skill';
    mocks.locationState.skillsTab = 'custom';
    mocks.listAvailableSkills.mockResolvedValue([
      {
        name: 'demo-skill',
        description: 'A demo skill.',
        location: '/tmp/skills/demo-skill',
        is_auto_inject: false,
        is_custom: true,
        source: 'custom',
      },
    ]);
    mocks.assistantsList.mockResolvedValue([
      makeAssistant({ id: 'a1', name: 'Writer', enabled_skills: ['demo-skill'] }),
      makeAssistant({ id: 'a2', name: 'Coder', enabled_skills: [] }),
      // Built-in assistant in auto mode has empty enabled_skills on the legacy list
      makeAssistant({ id: 'b1', name: 'Butler', source: 'builtin', enabled_skills: [] }),
      makeAssistant({ id: 'b2', name: 'Reviewer Builtin', source: 'builtin', enabled_skills: [] }),
    ]);
    mocks.governanceOverview.mockResolvedValue(baseOverview);
    mocks.governanceApply.mockResolvedValue({
      revision: 10,
      operationId: 'op-1',
      backupId: 'bk-1',
      updatedAssistantIds: ['a2'],
      skippedSuggestions: [],
      warnings: [],
    });
    mocks.listSkillFiles.mockResolvedValue([
      { name: 'SKILL.md', relativePath: 'SKILL.md', type: 'file' },
      { name: 'config.json', relativePath: 'config.json', type: 'file' },
    ]);
    mocks.readSkillFile.mockResolvedValue('# Demo skill');
  });

  it('renders skill info, governance tier, prompt cost truncation badge, 30d usage badge, and authoritative auto-mode used-by rows', async () => {
    renderPage();

    await waitFor(() => expect(screen.getByTestId('skill-detail-info')).toBeInTheDocument());
    expect(screen.getByText('A demo skill.')).toBeInTheDocument();

    // Prompt cost + truncated (>200) + deduplicated 30d active days badge (never 4+2=6) + separated source breakdown
    expect(await screen.findByTestId('skill-prompt-cost-demo-skill')).toHaveTextContent('218 chars');
    expect(screen.getByTestId('skill-truncated-badge-demo-skill')).toHaveTextContent('Truncated (>200)');
    const usageBadge = screen.getByTestId('skill-usage-badge-demo-skill');
    expect(usageBadge).toHaveTextContent('Active · 3d');
    expect(usageBadge.textContent).not.toContain('Active (6)');
    expect(usageBadge.getAttribute('title')).toContain('silent file reads');

    const breakdown = screen.getByTestId('skill-usage-source-breakdown');
    expect(breakdown).toHaveTextContent('30d active days: 3 (7d: 1)');
    expect(breakdown).toHaveTextContent('Runtime ledger: 4 session(s) (show 5, cat 1), protocol 2');
    expect(breakdown).toHaveTextContent('Shared memory: 2 session(s) (2 active day(s))');

    expect(screen.getByTestId('skill-origin-badge-demo-skill-shared_primary')).toHaveTextContent('Shared primary');
    expect(screen.getByTestId('skill-asset-status-demo-skill')).toHaveTextContent('SKILL.md differs');
    expect(screen.getByTestId('skill-updated-at-demo-skill')).toHaveTextContent('Updated');

    // Authoritative used-by includes Butler (b1, builtin, auto mode with empty legacy enabled_skills)
    expect(screen.getByTestId('skill-used-by-row-a1')).toBeInTheDocument();
    expect(screen.getByTestId('skill-used-by-row-b1')).toBeInTheDocument();
    expect(screen.queryByTestId('skill-used-by-row-a2')).not.toBeInTheDocument();
    expect(screen.getByText('Built-in')).toBeInTheDocument();
    // Built-in assistant now has an inline detach button alongside its light Built-in tag
    expect(screen.getByTestId('btn-detach-b1')).toBeInTheDocument();
  });

  it('removes the duplicate skill name from the breadcrumb and auto-selects SKILL.md', async () => {
    renderPage();

    await waitFor(() => expect(screen.getByTestId('markdown-viewer')).toHaveTextContent('# Demo skill'));
    expect(screen.getAllByText('demo-skill')).toHaveLength(1);
    expect(mocks.readSkillFile).toHaveBeenCalledWith({
      skill_location: '/tmp/skills/demo-skill',
      relative_path: 'SKILL.md',
    });
  });

  it('shows not-found state for a missing skill', async () => {
    mocks.params.skillName = 'ghost-skill';
    renderPage();

    await waitFor(() => expect(screen.getByTestId('skill-detail-not-found')).toBeInTheDocument());
  });

  it('offers both unattached user and unattached built-in assistants in the add menu', async () => {
    renderPage();

    await waitFor(() => expect(screen.getByTestId('skill-used-by-row-b1')).toBeInTheDocument());
    fireEvent.click(screen.getByTestId('btn-add-assistant'));

    await waitFor(() => expect(screen.getByTestId('menu-add-assistant-a2')).toBeInTheDocument());
    expect(screen.getByTestId('menu-add-assistant-b2')).toBeInTheDocument();
    expect(screen.queryByTestId('menu-add-assistant-a1')).not.toBeInTheDocument();
    expect(screen.queryByTestId('menu-add-assistant-b1')).not.toBeInTheDocument();
  });

  it('attaches the skill to a built-in assistant via unified governance update_assistants instead of legacy assistants.update', async () => {
    renderPage();

    await waitFor(() => expect(screen.getByTestId('skill-used-by-row-b1')).toBeInTheDocument());
    fireEvent.click(screen.getByTestId('btn-add-assistant'));
    const item = await screen.findByTestId('menu-add-assistant-b2');
    fireEvent.click(item);

    await waitFor(() =>
      expect(mocks.governanceApply).toHaveBeenCalledWith({
        expectedRevision: 9,
        action: {
          type: 'update_assistants',
          operations: [{ assistantId: 'b2', mode: 'delta', addSkills: ['demo-skill'] }],
        },
      })
    );
    expect(mocks.assistantsUpdate).not.toHaveBeenCalled();
  });

  it('detaches a built-in assistant via unified governance update_assistants without navigating', async () => {
    renderPage();

    await waitFor(() => expect(screen.getByTestId('btn-detach-b1')).toBeInTheDocument());
    fireEvent.click(screen.getByTestId('btn-detach-b1'));

    await waitFor(() =>
      expect(mocks.governanceApply).toHaveBeenCalledWith({
        expectedRevision: 9,
        action: {
          type: 'update_assistants',
          operations: [{ assistantId: 'b1', mode: 'delta', removeSkills: ['demo-skill'] }],
        },
      })
    );
    expect(mocks.assistantsUpdate).not.toHaveBeenCalled();
    expect(mocks.navigate).not.toHaveBeenCalled();
  });

  it('updates skill tier from the detail info header via Arco Select and set_config', async () => {
    renderPage();

    const tierSelect = await screen.findByTestId('detail-select-skill-tier');
    expect(tierSelect.tagName).not.toBe('SELECT');
    fireEvent.click(tierSelect);
    const coreOption = await screen.findByRole('option', { name: 'Core pinned' });
    fireEvent.click(coreOption);

    await waitFor(() =>
      expect(mocks.governanceApply).toHaveBeenCalledWith({
        expectedRevision: 9,
        action: {
          type: 'set_config',
          skillTiers: { 'demo-skill': 'core' },
        },
      })
    );
  });

  it('navigates to the assistant editor when a used-by row is clicked', async () => {
    renderPage();

    await waitFor(() => expect(screen.getByTestId('skill-used-by-row-a1')).toBeInTheDocument());
    fireEvent.click(screen.getByTestId('skill-used-by-row-a1'));
    expect(mocks.navigate).toHaveBeenCalledWith('/assistants', {
      state: { openAssistantEditor: true, openAssistantId: 'a1' },
    });
  });

  it('back button restores the originating skills tab', async () => {
    mocks.locationState.skillsTab = 'official';
    renderPage();

    await waitFor(() => expect(screen.getByTestId('btn-back-skill-detail')).toBeInTheDocument());
    fireEvent.click(screen.getByTestId('btn-back-skill-detail'));
    expect(mocks.navigate).toHaveBeenCalledWith('/settings/skills', { state: { skillsTab: 'official' } });
  });

  it('opens the skill editing flow in chat with the skill name prefilled', async () => {
    renderPage();

    const button = await screen.findByTestId('btn-edit-skill-via-chat');
    fireEvent.click(button);

    expect(mocks.talkToButler).toHaveBeenCalledWith({
      prompt:
        "I'd like to improve this Skill: demo-skill\n\nPlease review its content and help me make improvements. My suggestions are:",
    });
  });
});
