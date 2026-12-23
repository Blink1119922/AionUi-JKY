/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React from 'react';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { createInstance } from 'i18next';
import { I18nextProvider } from 'react-i18next';
import { MemoryRouter, Route, Routes, useLocation, useNavigate } from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { BackendHttpError } from '@/common/adapter/httpBridge';
import type {
  BackgroundTaskDetailResponse,
  BackgroundTasksStatusResponse,
  BackgroundTaskSummaryResponse,
} from '@/common/types/backgroundTasks';
import type { QuotaSnapshot } from '@/common/types/quota';
import bgTasksEn from '@renderer/services/i18n/locales/en-US/backgroundTasks.json';
import bgTasksZh from '@renderer/services/i18n/locales/zh-CN/backgroundTasks.json';
import commonEn from '@renderer/services/i18n/locales/en-US/common.json';
import commonZh from '@renderer/services/i18n/locales/zh-CN/common.json';
import cronEn from '@renderer/services/i18n/locales/en-US/cron.json';
import cronZh from '@renderer/services/i18n/locales/zh-CN/cron.json';

const quotaMock = vi.hoisted(() => ({
  get: { invoke: vi.fn() },
  refresh: { invoke: vi.fn() },
  switchAccount: { invoke: vi.fn() },
  removeAccount: { invoke: vi.fn() },
}));

const backgroundTasksMock = vi.hoisted(() => ({
  summary: { invoke: vi.fn() },
  status: { invoke: vi.fn() },
  refresh: { invoke: vi.fn() },
  getTask: { invoke: vi.fn() },
  createTask: { invoke: vi.fn() },
  updateTask: { invoke: vi.fn() },
  deleteTask: { invoke: vi.fn() },
  resetSeed: { invoke: vi.fn() },
  runAction: { invoke: vi.fn() },
}));

const sendMessageSpy = vi.hoisted(() => vi.fn());

vi.mock('@/common/adapter/ipcBridge', () => ({
  quota: quotaMock,
  backgroundTasks: backgroundTasksMock,
  conversation: {
    sendMessage: { invoke: sendMessageSpy },
  },
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    application: {
      openDevTools: { invoke: () => Promise.resolve() },
      logStream: { on: () => () => {} },
    },
    task: { stopAll: { invoke: () => Promise.resolve({ success: false }) } },
  },
}));

vi.mock('@icon-park/react', async () => {
  const ReactModule = await vi.importActual<typeof import('react')>('react');
  const icon = (name: string) =>
    function MockIcon(props: Record<string, unknown>) {
      return ReactModule.createElement('span', { ...props, 'data-mock-icon': name });
    };
  return {
    AlarmClock: icon('AlarmClock'),
    ArrowCircleLeft: icon('ArrowCircleLeft'),
    Attention: icon('Attention'),
    ChartPie: icon('ChartPie'),
    CloseOne: icon('CloseOne'),
    CloseSmall: icon('CloseSmall'),
    Copy: icon('Copy'),
    Delete: icon('Delete'),
    Edit: icon('Edit'),
    Moon: icon('Moon'),
    Plus: icon('Plus'),
    Refresh: icon('Refresh'),
    SendOne: icon('SendOne'),
    SettingTwo: icon('SettingTwo'),
    SunOne: icon('SunOne'),
  };
});

vi.mock('@/common/config/constants', () => ({
  TEAM_MODE_ENABLED: true,
}));
vi.mock('@/common/config/configService', () => ({
  configService: {
    whenReady: () => Promise.resolve(),
    get: () => undefined,
    set: () => Promise.resolve(),
    setLocal: () => {},
  },
}));
vi.mock('@renderer/hooks/context/AuthContext', () => ({ useAuth: () => ({ user: { id: 'system_default_user' } }) }));
vi.mock('@/renderer/components/layout/PwaPullToRefresh', () => ({ default: () => null }));
vi.mock('@/renderer/components/layout/Titlebar', () => ({ default: () => null }));
vi.mock('@/renderer/components/settings/UpdateModal', () => ({ default: () => null }));
vi.mock('@/renderer/components/settings/UpdateMigrationDialog', () => ({ default: () => null }));
vi.mock('@renderer/hooks/system/useDeepLink', () => ({ useDeepLink: () => {} }));
vi.mock('@renderer/hooks/system/notification/useNotificationClick', () => ({ useNotificationClick: () => {} }));
vi.mock('@renderer/hooks/system/notification/useBrowserNotification', () => ({ useBrowserNotification: () => {} }));
vi.mock('@renderer/hooks/system/notification/useDesktopTurnNotification', () => ({
  useDesktopTurnNotification: () => {},
}));
vi.mock('@renderer/hooks/ui/useConversationShortcuts', () => ({ useConversationShortcuts: () => {} }));
vi.mock('@renderer/utils/platform', () => ({
  isElectronDesktop: () => false,
  openExternalUrl: vi.fn(() => Promise.resolve()),
}));
vi.mock('@renderer/pages/conversation/Preview', () => ({
  usePreviewContext: () => ({ closePreview: () => {}, isOpen: false, isMaximized: false }),
  PreviewPanel: () => null,
}));
vi.mock('@renderer/components/layout/ProjectPanelHost', () => ({ ProjectPanelHost: () => null }));
vi.mock('@renderer/components/layout/ProjectPanelMobileOverlay', () => ({ ProjectPanelMobileOverlay: () => null }));
vi.mock('@renderer/pages/conversation/explorer/currentProjectStore', () => ({
  setCurrentProject: () => {},
  useCurrentProject: () => null,
}));
vi.mock('@renderer/pages/conversation/explorer/currentConversationStore', () => ({
  setCurrentConversation: () => {},
}));

import Layout from '@renderer/components/layout/Layout';
import SiderFooter from '@renderer/components/layout/Sider/SiderFooter';
import { SiderBackgroundTasksEntry, SiderScheduledEntry } from '@renderer/components/layout/Sider/SiderNav';
import { BackgroundTasksStateProvider } from '@renderer/context/BackgroundTasksStateContext';
import { useLayoutContext } from '@renderer/hooks/context/LayoutContext';
import BackgroundTasksPage from '@renderer/pages/backgroundTasks';
import { formDraftToSpec, specToFormDraft } from '@renderer/pages/backgroundTasks/BackgroundTaskEditorModal';
import { sanitizeDiagnosticValue } from '@renderer/pages/backgroundTasks/backgroundTaskUtils';
import { getSiderTooltipProps } from '@renderer/utils/ui/siderTooltip';

const baseQuotaSnapshot: QuotaSnapshot = {
  accounts: [],
  history: {},
  updatedAt: Date.parse('2026-12-02T09:00:00Z'),
};

const redSummary: BackgroundTaskSummaryResponse = {
  overallLevel: 'RED',
  counts: { total: 3, green: 0, yellow: 1, red: 1, inactive: 1 },
  generatedAt: '2026-12-02T09:30:00Z',
  stale: false,
};

const yellowSummary: BackgroundTaskSummaryResponse = {
  overallLevel: 'YELLOW',
  counts: { total: 3, green: 1, yellow: 2, red: 0, inactive: 0 },
  generatedAt: '2026-12-02T09:30:00Z',
  stale: false,
};

const greenSummary: BackgroundTaskSummaryResponse = {
  overallLevel: 'GREEN',
  counts: { total: 3, green: 2, yellow: 0, red: 0, inactive: 1 },
  generatedAt: '2026-12-02T09:30:00Z',
  stale: false,
};

const inactiveSummary: BackgroundTaskSummaryResponse = {
  overallLevel: 'INACTIVE',
  counts: { total: 2, green: 0, yellow: 0, red: 0, inactive: 2 },
  generatedAt: '2026-12-02T09:30:00Z',
  stale: false,
};

const richStatus: BackgroundTasksStatusResponse = {
  schemaVersion: 1,
  revision: 7,
  generatedAt: '2026-12-02T09:30:00Z',
  overallLevel: 'RED',
  counts: { total: 3, green: 0, yellow: 1, red: 1, inactive: 1 },
  tasks: [
    {
      id: 'dream_consolidation',
      name: '夜间梦境整编',
      description: '自动归档跨端记忆',
      mode: 'scheduled',
      level: 'RED',
      status: 'failed',
      summary: '昨晚整编脚本退出码非零',
      lastRunAt: '2026-12-02T03:00:00Z',
      nextRunAt: '2026-12-03T03:00:00Z',
      alerts: ['Exit code 2: index lock timeout'],
      details: { api_key: 'sk-super-secret-value-1234567890', retries: 2 },
      actions: {
        runNow: { available: true, requiresConfirm: true, confirmWarning: '立即触发整编' },
        pause: { available: true },
        resume: { available: false },
      },
    },
    {
      id: 'hot_state_mirror',
      name: '热状态实时镜像',
      description: '常驻同步守护',
      mode: 'resident',
      level: 'YELLOW',
      status: 'running',
      summary: '最近一次心跳略有延迟',
      lastRunAt: '2026-12-02T09:20:00Z',
      nextRunAt: null,
      alerts: ['Mirror lag 45s'],
      actions: {
        runNow: { available: true },
        pause: {
          available: true,
          requiresConfirm: true,
          confirmWarning: '暂停计划任务仅停用开机自启与保活，不会强行终止当前正在运行的常驻镜像守护进程',
        },
        resume: { available: true },
      },
    },
    {
      id: 'touliu_hub',
      name: '抖音投流调度中枢',
      description: 'TouliuHub-* 按需只读监控',
      mode: 'on_demand',
      level: 'INACTIVE',
      status: 'not_registered',
      summary: '当前未注册计划任务，按需启用',
      lastRunAt: null,
      nextRunAt: null,
      alerts: [],
      actions: {},
    },
  ],
};

const dreamDetail: BackgroundTaskDetailResponse = {
  ...richStatus.tasks[0],
  spec: {
    id: 'dream_consolidation',
    name: '夜间梦境整编',
    description: '自动归档跨端记忆',
    enabled: true,
    mode: 'scheduled',
    probes: [{ kind: 'scheduled_task', tasks: ['\\AISharedMemory\\DreamConsolidation'] }],
    actions: {
      runNow: { kind: 'scheduled_task', tasks: ['\\AISharedMemory\\DreamConsolidation'] },
    },
  },
  probeResults: [
    {
      probe: { kind: 'scheduled_task', tasks: ['\\AISharedMemory\\DreamConsolidation'] },
      result: {
        level: 'RED',
        status: 'failed',
        summary: 'LastTaskResult = 2',
        details: { authorization: 'Bearer verysecrettoken123456', lastExitCode: 2 },
      },
    },
  ],
  scheduledTasks: [
    {
      taskPath: '\\AISharedMemory\\DreamConsolidation',
      state: 'Ready',
      lastRunTime: '2026-12-02T03:00:00Z',
      nextRunTime: '2026-12-03T03:00:00Z',
      lastTaskResult: 2,
    },
  ],
  recentRuns: [
    {
      taskId: 'dream_consolidation',
      action: 'run_now',
      at: '2026-12-02T03:00:00Z',
      success: false,
      output: 'Started consolidation run',
      error: 'Error using Bearer abcdefgh12345678',
    },
  ],
};

const i18n = createInstance();

beforeEach(async () => {
  vi.resetAllMocks();
  localStorage.clear();
  Object.defineProperty(window, 'innerWidth', {
    writable: true,
    configurable: true,
    value: 1280,
  });
  Object.defineProperty(window, 'matchMedia', {
    writable: true,
    value: (query: string) => ({
      matches: false,
      media: query,
      onchange: null,
      addListener: () => {},
      removeListener: () => {},
      addEventListener: () => {},
      removeEventListener: () => {},
      dispatchEvent: () => false,
    }),
  });
  quotaMock.get.invoke.mockResolvedValue(baseQuotaSnapshot);
  quotaMock.refresh.invoke.mockResolvedValue(baseQuotaSnapshot);
  backgroundTasksMock.summary.invoke.mockResolvedValue(redSummary);
  backgroundTasksMock.status.invoke.mockResolvedValue(richStatus);
  backgroundTasksMock.refresh.invoke.mockResolvedValue(richStatus);
  backgroundTasksMock.getTask.invoke.mockResolvedValue(dreamDetail);

  await i18n.init({
    lng: 'zh-CN',
    resources: {
      'zh-CN': { translation: { common: commonZh, cron: cronZh, backgroundTasks: bgTasksZh } },
      'en-US': { translation: { common: commonEn, cron: cronEn, backgroundTasks: bgTasksEn } },
    },
    interpolation: { escapeValue: false },
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

const TestSider: React.FC<{ collapsed?: boolean }> = ({ collapsed = false }) => {
  const navigate = useNavigate();
  const location = useLocation();
  const layout = useLayoutContext();
  const isSettings = location.pathname.startsWith('/settings');
  const tooltipProps = getSiderTooltipProps(collapsed);

  return (
    <div>
      <button type='button' onClick={() => layout?.setSiderCollapsed(!collapsed)}>
        toggle-sider
      </button>
      <button type='button' onClick={() => navigate('/settings/agent')}>
        go-settings
      </button>
      <button type='button' onClick={() => navigate('/background-tasks')}>
        go-bg-tasks
      </button>
      <SiderScheduledEntry
        isMobile={false}
        isActive={location.pathname === '/scheduled'}
        collapsed={collapsed}
        siderTooltipProps={tooltipProps}
        onClick={() => navigate('/scheduled')}
      />
      <SiderBackgroundTasksEntry
        isMobile={false}
        isActive={location.pathname === '/background-tasks'}
        collapsed={collapsed}
        siderTooltipProps={tooltipProps}
        onClick={() => navigate('/background-tasks')}
      />
      <SiderFooter
        isMobile={false}
        isSettings={isSettings}
        collapsed={collapsed}
        theme='light'
        siderTooltipProps={tooltipProps}
        onSettingsClick={() => navigate('/settings/agent')}
        onThemeToggle={() => {}}
        onQuotaClick={() => navigate('/quota')}
        isQuotaActive={location.pathname === '/quota'}
      />
    </div>
  );
};

const GuidPrefillProbe: React.FC = () => {
  const location = useLocation();
  const state = location.state as { prefillPrompt?: string; focusPrefill?: boolean } | null;
  return (
    <div data-testid='guid-prefill-probe'>
      <textarea readOnly data-testid='guid-prefill-input' value={state?.prefillPrompt ?? ''} />
      <span data-testid='guid-focus-flag'>{String(Boolean(state?.focusPrefill))}</span>
    </div>
  );
};

describe('Background Tasks global state, expanded/collapsed Layout entries, and /background-tasks page', () => {
  it('places expanded entry right below Scheduled, stacks floating entry above Quota outside 0px collapsed Sider, and navigates on click', async () => {
    const { container } = render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/conversation/conv-1']}>
          <Routes>
            <Route element={<Layout sider={<TestSider />} />}>
              <Route path='/conversation/:id' element={<div data-testid='chat-page'>Chat</div>} />
              <Route path='/scheduled' element={<div data-testid='scheduled-page'>Scheduled</div>} />
              <Route path='/background-tasks' element={<BackgroundTasksPage />} />
              <Route path='/settings/agent' element={<div data-testid='settings-page'>Settings</div>} />
            </Route>
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    // Wait for initial summary fetch
    const expandedEntry = await screen.findByTestId('sider-background-tasks-entry');
    await waitFor(() => {
      expect(within(expandedEntry).getByTestId('sider-background-tasks-badge')).toHaveAttribute('data-level', 'RED');
    });

    // Scheduled entry stays untouched right above Background Tasks entry
    const scheduledLabel = screen.getByText('定时任务');
    expect(scheduledLabel.compareDocumentPosition(expandedEntry) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

    // Collapse desktop Layout.Sider (collapsedWidth=0)
    fireEvent.click(screen.getByText('toggle-sider'));

    const siderEl = container.querySelector('.layout-sider') as HTMLElement;
    expect(siderEl).toHaveClass('collapsed');
    expect(siderEl.style.width).toBe('0px');

    // Bottom-left dock is outside 0px sider and vertically stacks Background Tasks ABOVE Quota
    const dock = screen.getByTestId('layout-collapsed-quota-dock');
    expect(siderEl.contains(dock)).toBe(false);

    const floatingBgTrigger = screen.getByTestId('sider-background-tasks-floating-entry');
    const floatingQuotaTrigger = screen.getByTestId('sider-quota-summary');
    expect(dock.contains(floatingBgTrigger)).toBe(true);
    expect(dock.contains(floatingQuotaTrigger)).toBe(true);
    expect(siderEl.contains(floatingBgTrigger)).toBe(false);
    // No duplicate hidden expanded entry inside 0px collapsed Sider
    expect(screen.queryByTestId('sider-background-tasks-entry')).toBeNull();
    // Background Tasks button sits strictly above Quota button in vertical flex dock
    expect(
      floatingBgTrigger.compareDocumentPosition(floatingQuotaTrigger) & Node.DOCUMENT_POSITION_FOLLOWING
    ).toBeTruthy();

    // Compact Arco Button with RED badge
    expect(floatingBgTrigger.tagName).toBe('BUTTON');
    expect(floatingBgTrigger.className).toContain('arco-btn');
    expect(within(floatingBgTrigger).getByTestId('sider-background-tasks-badge')).toHaveAttribute('data-level', 'RED');

    // Hover opens summary popover outside the 0px sider
    fireEvent.mouseEnter(floatingBgTrigger);
    const popover = await screen.findByTestId('sider-background-tasks-popover-content');
    expect(siderEl.contains(popover)).toBe(false);
    expect(popover).toHaveTextContent('1 项异常');

    // Clicking floating button navigates to /background-tasks
    fireEvent.click(floatingBgTrigger);
    expect(await screen.findByTestId('background-tasks-header')).toBeVisible();
    expect(floatingBgTrigger).toHaveAttribute('aria-current', 'page');

    // Navigating to settings hides the collapsed floating dock
    fireEvent.click(screen.getByText('go-settings'));
    expect(screen.getByTestId('settings-page')).toBeVisible();
    expect(screen.queryByTestId('layout-collapsed-quota-dock')).toBeNull();
  }, 20_000);

  it('shows YELLOW badge for warnings and hides badge completely when all tasks are GREEN or INACTIVE', async () => {
    backgroundTasksMock.summary.invoke.mockResolvedValueOnce(yellowSummary);
    const { unmount } = render(
      <I18nextProvider i18n={i18n}>
        <BackgroundTasksStateProvider>
          <SiderBackgroundTasksEntry isMobile={false} isActive={false} collapsed={false} onClick={() => {}} />
        </BackgroundTasksStateProvider>
      </I18nextProvider>
    );

    const yellowBadge = await screen.findByTestId('sider-background-tasks-badge');
    expect(yellowBadge).toHaveAttribute('data-level', 'YELLOW');
    expect(yellowBadge).toHaveTextContent('2');
    unmount();

    // GREEN => no badge
    backgroundTasksMock.summary.invoke.mockResolvedValueOnce(greenSummary);
    const greenRender = render(
      <I18nextProvider i18n={i18n}>
        <BackgroundTasksStateProvider>
          <SiderBackgroundTasksEntry isMobile={false} isActive={false} collapsed={false} onClick={() => {}} />
        </BackgroundTasksStateProvider>
      </I18nextProvider>
    );
    await waitFor(() => {
      expect(screen.getByTestId('sider-background-tasks-entry')).toHaveAttribute('data-overall-level', 'GREEN');
    });
    expect(screen.queryByTestId('sider-background-tasks-badge')).toBeNull();
    greenRender.unmount();

    // INACTIVE => no badge
    backgroundTasksMock.summary.invoke.mockResolvedValueOnce(inactiveSummary);
    render(
      <I18nextProvider i18n={i18n}>
        <BackgroundTasksStateProvider>
          <SiderBackgroundTasksEntry isMobile={false} isActive={false} collapsed={false} onClick={() => {}} />
        </BackgroundTasksStateProvider>
      </I18nextProvider>
    );
    await waitFor(() => {
      expect(screen.getByTestId('sider-background-tasks-entry')).toHaveAttribute('data-overall-level', 'INACTIVE');
    });
    expect(screen.queryByTestId('sider-background-tasks-badge')).toBeNull();
  });

  it('guards against out-of-order responses and runs auto-refresh polling on configured intervals', async () => {
    vi.useFakeTimers();
    vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible');

    let resolveSlowSummary!: (value: BackgroundTaskSummaryResponse) => void;
    backgroundTasksMock.summary.invoke.mockImplementationOnce(
      () =>
        new Promise<BackgroundTaskSummaryResponse>((resolve) => {
          resolveSlowSummary = resolve;
        })
    );
    const freshStatus: BackgroundTasksStatusResponse = {
      ...richStatus,
      overallLevel: 'GREEN',
      counts: { total: 1, green: 1, yellow: 0, red: 0, inactive: 0 },
      tasks: [{ ...richStatus.tasks[2], level: 'GREEN', status: 'healthy', summary: 'All green now' }],
    };
    backgroundTasksMock.status.invoke.mockResolvedValueOnce(freshStatus);
    backgroundTasksMock.refresh.invoke.mockResolvedValue(freshStatus);

    render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/conversation/conv-1']}>
          <Routes>
            <Route element={<Layout sider={<TestSider />} />}>
              <Route path='/conversation/:id' element={<div data-testid='chat-page'>Chat</div>} />
              <Route path='/background-tasks' element={<BackgroundTasksPage />} />
            </Route>
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    // Initial open triggers the slow summary request while on chat route
    await act(async () => {});
    expect(backgroundTasksMock.summary.invoke).toHaveBeenCalledTimes(1);

    // Navigate to /background-tasks before the slow summary settles -> fast status resolves GREEN
    fireEvent.click(screen.getByText('go-bg-tasks'));
    await act(async () => {});
    expect(screen.getByTestId('bg-tasks-overall-tag')).toHaveTextContent('正常');

    // Now the older slow summary resolves with RED — must NOT overwrite the newer GREEN result
    await act(async () => {
      resolveSlowSummary(redSummary);
    });
    expect(screen.getByTestId('bg-tasks-overall-tag')).toHaveTextContent('正常');
    expect(screen.queryByTestId('sider-background-tasks-badge')).toBeNull();

    // Enable 1-minute auto-refresh and verify polling triggers refresh
    const select = screen.getByRole('combobox', { name: '自动刷新' });
    fireEvent.click(select);
    fireEvent.click(screen.getByRole('option', { name: '每 1 分钟' }));

    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });
    expect(backgroundTasksMock.refresh.invoke).toHaveBeenCalledTimes(1);
  });

  it('completes 428 confirmation flow for pause, renders TouliuHub read-only notice, and prefills /guid without auto-sending', async () => {
    const writeTextMock = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText: writeTextMock },
    });

    const confirmationError = new BackendHttpError({
      method: 'POST',
      path: '/api/background-tasks/tasks/hot_state_mirror/actions/pause',
      status: 428,
      body: {
        code: 'BACKGROUND_TASK_CONFIRMATION_REQUIRED',
        error: 'Confirmation required',
        details: {
          warning: '暂停计划任务仅停用开机自启与保活，不会强行终止当前正在运行的常驻镜像守护进程',
          currentState: { daemonAlive: true },
        },
      },
    });
    const afterPauseStatus: BackgroundTasksStatusResponse = {
      ...richStatus,
      tasks: richStatus.tasks.map((task) =>
        task.id === 'hot_state_mirror' ? { ...task, status: 'paused', summary: '已暂停计划任务保活' } : task
      ),
    };

    backgroundTasksMock.runAction.invoke
      .mockRejectedValueOnce(confirmationError)
      .mockResolvedValueOnce({ ok: true, status: afterPauseStatus });

    render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/background-tasks']}>
          <Routes>
            <Route path='/background-tasks' element={<BackgroundTasksPage />} />
            <Route path='/guid' element={<GuidPrefillProbe />} />
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    // TouliuHub card shows read-only monitor badge with no start/stop buttons
    const touliuCard = await screen.findByTestId('bg-task-card-touliu_hub');
    expect(within(touliuCard).getByTestId('bg-task-readonly-touliu_hub')).toHaveTextContent('按需只读监控');
    expect(within(touliuCard).queryByTestId('bg-task-action-touliu_hub-run_now')).toBeNull();

    // Click Pause on hot_state_mirror -> 428 -> confirmation modal with warning
    fireEvent.click(screen.getByTestId('bg-task-action-hot_state_mirror-pause'));

    const warningEl = await screen.findByTestId('bg-task-confirm-warning');
    expect(warningEl).toHaveTextContent('不会强行终止当前正在运行的常驻镜像守护进程');
    expect(screen.getByTestId('bg-task-confirm-current-state')).toHaveTextContent('daemonAlive');
    expect(backgroundTasksMock.runAction.invoke).toHaveBeenNthCalledWith(1, {
      id: 'hot_state_mirror',
      action: 'pause',
    });

    // Confirm -> resends with confirm: true
    fireEvent.click(screen.getByRole('button', { name: '确认暂停' }));
    await waitFor(() => {
      expect(backgroundTasksMock.runAction.invoke).toHaveBeenNthCalledWith(2, {
        id: 'hot_state_mirror',
        action: 'pause',
        confirm: true,
      });
    });
    await waitFor(() => {
      expect(screen.getByTestId('bg-task-card-hot_state_mirror')).toHaveTextContent('已暂停计划任务保活');
    });

    // Open detail drawer for dream_consolidation
    fireEvent.click(screen.getByTestId('bg-task-detail-btn-dream_consolidation'));
    const drawer = await screen.findByTestId('bg-task-detail-drawer');
    expect(within(drawer).getByTestId('bg-task-probe-result-0')).toHaveTextContent('scheduled_task');
    expect(within(drawer).getByTestId('bg-task-probe-result-0')).toHaveTextContent('LastTaskResult = 2');
    expect(within(drawer).getByTestId('bg-task-scheduled-snapshot-0')).toHaveTextContent(
      '\\AISharedMemory\\DreamConsolidation'
    );
    expect(within(drawer).getByTestId('bg-task-recent-run-0')).toHaveTextContent('失败');
    expect(within(drawer).getByTestId('bg-task-recent-run-0')).toHaveTextContent('[REDACTED]');

    // Copy sanitized diagnostic summary
    fireEvent.click(screen.getByTestId('bg-task-copy-diagnostic-btn'));
    await waitFor(() => {
      expect(writeTextMock).toHaveBeenCalledTimes(1);
    });
    const copiedMarkdown = writeTextMock.mock.calls[0][0] as string;
    expect(copiedMarkdown).toContain('dream_consolidation');
    expect(copiedMarkdown).toContain('[REDACTED]');
    expect(copiedMarkdown).not.toContain('sk-super-secret-value');
    expect(copiedMarkdown).not.toContain('verysecrettoken123456');

    // Click Troubleshoot -> navigates to /guid with sanitized prefillPrompt and NEVER auto-sends
    fireEvent.click(screen.getByTestId('bg-task-troubleshoot-btn'));
    const prefillInput = (await screen.findByTestId('guid-prefill-input')) as HTMLTextAreaElement;
    expect(prefillInput.value).toContain('夜间梦境整编');
    expect(prefillInput.value).toContain('[REDACTED]');
    expect(prefillInput.value).not.toContain('sk-super-secret-value');
    expect(screen.getByTestId('guid-focus-flag')).toHaveTextContent('true');
    expect(sendMessageSpy).not.toHaveBeenCalled();
  });

  it('supports dynamically creating, deleting, and resetting preset background tasks with expectedRevision', async () => {
    const afterCreateStatus: BackgroundTasksStatusResponse = {
      ...richStatus,
      revision: 8,
      counts: { total: 4, green: 1, yellow: 1, red: 1, inactive: 1 },
      tasks: [
        ...richStatus.tasks,
        {
          id: 'disk_guard',
          name: '磁盘巡检',
          mode: 'scheduled',
          level: 'GREEN',
          status: 'ok',
          summary: 'Free space 42%',
          lastRunAt: '2026-12-02T09:35:00Z',
          nextRunAt: null,
          alerts: [],
          actions: {},
        },
      ],
    };
    const afterDeleteStatus: BackgroundTasksStatusResponse = {
      ...richStatus,
      revision: 9,
    };

    backgroundTasksMock.createTask.invoke.mockResolvedValueOnce({ revision: 8, status: afterCreateStatus });
    backgroundTasksMock.deleteTask.invoke.mockResolvedValueOnce({ deleted: true, status: afterDeleteStatus });
    backgroundTasksMock.resetSeed.invoke.mockResolvedValueOnce({ added: [], status: afterDeleteStatus });

    render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/background-tasks']}>
          <Routes>
            <Route path='/background-tasks' element={<BackgroundTasksPage />} />
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    await screen.findByTestId('bg-task-card-dream_consolidation');

    // Create a new scheduled_task via the form modal (and verify local CLI hint for command tasks)
    fireEvent.click(screen.getByTestId('bg-tasks-create-btn'));
    await screen.findByTestId('bg-task-editor-modal');
    expect(screen.getByTestId('bg-task-editor-cli-hint')).toHaveTextContent(
      'aioncore config background-tasks add --spec task.json'
    );

    fireEvent.change(screen.getByTestId('bg-task-editor-id'), { target: { value: 'disk_guard' } });
    fireEvent.change(screen.getByTestId('bg-task-editor-name'), { target: { value: '磁盘巡检' } });
    fireEvent.change(screen.getByTestId('bg-task-editor-scheduled-tasks'), {
      target: { value: '\\AIMaintenance\\DiskGuard' },
    });

    fireEvent.click(screen.getByRole('button', { name: '保存' }));

    await waitFor(() => {
      expect(backgroundTasksMock.createTask.invoke).toHaveBeenCalledWith(
        expect.objectContaining({
          expectedRevision: 7,
          spec: expect.objectContaining({
            id: 'disk_guard',
            name: '磁盘巡检',
            probes: [expect.objectContaining({ kind: 'scheduled_task', tasks: ['\\AIMaintenance\\DiskGuard'] })],
          }),
        })
      );
    });
    expect(await screen.findByTestId('bg-task-card-disk_guard')).toBeVisible();

    // Delete the newly created task
    fireEvent.click(screen.getByTestId('bg-task-delete-btn-disk_guard'));
    const deleteDialog = await screen.findByRole('dialog');
    fireEvent.click(within(deleteDialog).getByRole('button', { name: '删除' }));

    await waitFor(() => {
      expect(backgroundTasksMock.deleteTask.invoke).toHaveBeenCalledWith({
        id: 'disk_guard',
        expectedRevision: 8,
      });
    });
    await waitFor(() => {
      expect(screen.queryByTestId('bg-task-card-disk_guard')).toBeNull();
    });

    // Reset default presets
    fireEvent.click(screen.getByTestId('bg-tasks-reset-seed-btn'));
    const resetDialog = await screen.findByRole('dialog');
    fireEvent.click(within(resetDialog).getByRole('button', { name: '恢复默认预置' }));

    await waitFor(() => {
      expect(backgroundTasksMock.resetSeed.invoke).toHaveBeenCalledWith({
        expectedRevision: 9,
      });
    });
  });

  it('shows local CLI guidance when creating a command probe over HTTP is rejected', async () => {
    render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/background-tasks']}>
          <Routes>
            <Route path='/background-tasks' element={<BackgroundTasksPage />} />
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    await screen.findByTestId('bg-task-card-dream_consolidation');

    // If backend rejects a command spec with BACKGROUND_TASK_COMMAND_REQUIRES_LOCAL_CLI, show friendly CLI guidance
    backgroundTasksMock.createTask.invoke.mockRejectedValueOnce(
      new BackendHttpError({
        method: 'POST',
        path: '/api/background-tasks/tasks',
        status: 422,
        body: {
          code: 'BACKGROUND_TASK_COMMAND_REQUIRES_LOCAL_CLI',
          error: 'command probe must be added via local CLI',
        },
      })
    );
    fireEvent.click(screen.getByTestId('bg-tasks-create-btn'));
    await screen.findByTestId('bg-task-editor-modal');
    fireEvent.click(screen.getByText('高级 JSON'));
    const jsonInput = await screen.findByTestId('bg-task-editor-json-input');
    fireEvent.change(jsonInput, {
      target: {
        value: JSON.stringify({
          id: 'cli_only',
          name: 'CLI Only',
          probes: [{ kind: 'command', program: 'python', args: ['-V'] }],
          actions: {},
        }),
      },
    });
    fireEvent.click(screen.getByRole('button', { name: '保存' }));
    expect(await screen.findByText(/aioncore config background-tasks add/)).toBeVisible();
  });

  it('edits an existing task via Advanced JSON mode and filters tasks by health level chips', async () => {
    const afterEditStatus: BackgroundTasksStatusResponse = {
      ...richStatus,
      revision: 8,
      tasks: [{ ...richStatus.tasks[0], name: '夜间梦境整编 v2' }, ...richStatus.tasks.slice(1)],
    };
    backgroundTasksMock.updateTask.invoke.mockResolvedValueOnce({ revision: 8, status: afterEditStatus });

    render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/background-tasks']}>
          <Routes>
            <Route path='/background-tasks' element={<BackgroundTasksPage />} />
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    await screen.findByTestId('bg-task-card-dream_consolidation');

    // Filter to INACTIVE only -> only touliu_hub stays visible
    fireEvent.click(screen.getByTestId('bg-tasks-filter-inactive'));
    expect(screen.queryByTestId('bg-task-card-dream_consolidation')).toBeNull();
    expect(screen.getByTestId('bg-task-card-touliu_hub')).toBeVisible();

    // Reset filter to ALL
    fireEvent.click(screen.getByTestId('bg-tasks-filter-all'));
    expect(screen.getByTestId('bg-task-card-dream_consolidation')).toBeVisible();

    // Edit dream_consolidation in Advanced JSON mode
    fireEvent.click(screen.getByTestId('bg-task-edit-btn-dream_consolidation'));
    await screen.findByTestId('bg-task-editor-modal');

    fireEvent.click(screen.getByText('高级 JSON'));
    const jsonTextarea = (await screen.findByTestId('bg-task-editor-json-input')) as HTMLTextAreaElement;
    const parsed = JSON.parse(jsonTextarea.value) as Record<string, unknown>;
    parsed.name = '夜间梦境整编 v2';
    fireEvent.change(jsonTextarea, { target: { value: JSON.stringify(parsed, null, 2) } });

    fireEvent.click(screen.getByRole('button', { name: '保存' }));

    await waitFor(() => {
      expect(backgroundTasksMock.updateTask.invoke).toHaveBeenCalledWith(
        expect.objectContaining({
          id: 'dream_consolidation',
          expectedRevision: 7,
          spec: expect.objectContaining({
            id: 'dream_consolidation',
            name: '夜间梦境整编 v2',
          }),
        })
      );
    });
    expect(await screen.findByText('夜间梦境整编 v2')).toBeVisible();
  });

  it('[R1-1] redacts standalone token keys and truncates over-depth nested objects in both copy and /guid prefill', async () => {
    const writeTextMock = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText: writeTextMock },
    });

    const deepNestedSecrets = {
      l1: {
        l2: {
          l3: {
            l4: {
              l5: {
                l6: {
                  l7: {
                    l8: {
                      l9: {
                        token: 'SYNTH_DEEP_TOKEN_019',
                        rawCredential: 'SYNTH_DEEP_SECRET_019',
                      },
                    },
                  },
                },
              },
            },
          },
        },
      },
    };

    const sanitizedDirect = sanitizeDiagnosticValue({
      token: 'SYNTH_STANDALONE_TOKEN_019',
      id_token: 'SYNTH_ID_TOKEN_019',
      csrf_token: 'SYNTH_CSRF_TOKEN_019',
      bearer: 'SYNTH_BEARER_VALUE_019',
      deep: deepNestedSecrets,
    }) as Record<string, unknown>;
    expect(sanitizedDirect.token).toBe('[REDACTED]');
    expect(sanitizedDirect.id_token).toBe('[REDACTED]');
    expect(sanitizedDirect.csrf_token).toBe('[REDACTED]');
    expect(sanitizedDirect.bearer).toBe('[REDACTED]');
    const directJson = JSON.stringify(sanitizedDirect);
    expect(directJson).toContain('[truncated]');
    expect(directJson).not.toContain('SYNTH_DEEP_TOKEN_019');
    expect(directJson).not.toContain('SYNTH_DEEP_SECRET_019');

    const secretDetail: BackgroundTaskDetailResponse = {
      ...dreamDetail,
      details: {
        token: 'SYNTH_STANDALONE_TOKEN_019',
        id_token: 'SYNTH_ID_TOKEN_019',
        csrf_token: 'SYNTH_CSRF_TOKEN_019',
        deep: deepNestedSecrets,
      },
      probeResults: [
        {
          probe: { kind: 'command', program: 'python', args: ['check.py'] },
          result: {
            level: 'RED',
            status: 'failed',
            summary: 'Auth error',
            details: {
              token: 'SYNTH_PROBE_TOKEN_019',
              deep: deepNestedSecrets,
            },
          },
        },
      ],
    };
    backgroundTasksMock.getTask.invoke.mockResolvedValueOnce(secretDetail);

    render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/background-tasks']}>
          <Routes>
            <Route path='/background-tasks' element={<BackgroundTasksPage />} />
            <Route path='/guid' element={<GuidPrefillProbe />} />
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    fireEvent.click(await screen.findByTestId('bg-task-detail-btn-dream_consolidation'));
    await screen.findByTestId('bg-task-detail-drawer');
    await waitFor(() => expect(backgroundTasksMock.getTask.invoke).toHaveBeenCalledWith({ id: 'dream_consolidation' }));

    fireEvent.click(screen.getByTestId('bg-task-copy-diagnostic-btn'));
    await waitFor(() => expect(writeTextMock).toHaveBeenCalledTimes(1));
    const copied = writeTextMock.mock.calls[0][0] as string;

    fireEvent.click(screen.getByTestId('bg-task-troubleshoot-btn'));
    const prefill = ((await screen.findByTestId('guid-prefill-input')) as HTMLTextAreaElement).value;

    for (const output of [copied, prefill]) {
      expect(output).toContain('[REDACTED]');
      expect(output).toContain('[truncated]');
      expect(output).not.toContain('SYNTH_STANDALONE_TOKEN_019');
      expect(output).not.toContain('SYNTH_ID_TOKEN_019');
      expect(output).not.toContain('SYNTH_CSRF_TOKEN_019');
      expect(output).not.toContain('SYNTH_PROBE_TOKEN_019');
      expect(output).not.toContain('SYNTH_DEEP_TOKEN_019');
      expect(output).not.toContain('SYNTH_DEEP_SECRET_019');
    }
    expect(sendMessageSpy).not.toHaveBeenCalled();
  });

  it('[R1-2] freezes editingRevision on modal open so auto-refresh cannot bypass 409, preserves draft on conflict, and reloads latest spec', async () => {
    vi.useFakeTimers();
    vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible');

    const rev8Status: BackgroundTasksStatusResponse = {
      ...richStatus,
      revision: 8,
      tasks: [{ ...richStatus.tasks[0], name: '乙的并发更新' }, ...richStatus.tasks.slice(1)],
    };
    const rev8Detail: BackgroundTaskDetailResponse = {
      ...dreamDetail,
      name: '乙的并发更新',
      spec: {
        ...dreamDetail.spec,
        name: '乙的并发更新',
      },
    };
    const rev9Status: BackgroundTasksStatusResponse = {
      ...rev8Status,
      revision: 9,
      tasks: [{ ...rev8Status.tasks[0], name: '乙的并发更新 + 甲合并' }, ...rev8Status.tasks.slice(1)],
    };

    backgroundTasksMock.status.invoke.mockResolvedValueOnce(richStatus).mockResolvedValueOnce(rev8Status);
    backgroundTasksMock.refresh.invoke.mockResolvedValueOnce(rev8Status);
    backgroundTasksMock.getTask.invoke.mockResolvedValueOnce(dreamDetail).mockResolvedValueOnce(rev8Detail);
    backgroundTasksMock.updateTask.invoke
      .mockRejectedValueOnce(
        new BackendHttpError({
          method: 'PUT',
          path: '/api/background-tasks/tasks/dream_consolidation',
          status: 409,
          body: {
            code: 'BACKGROUND_TASK_REVISION_CONFLICT',
            error: 'Registry revision changed',
          },
        })
      )
      .mockResolvedValueOnce({ revision: 9, status: rev9Status });

    render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/background-tasks']}>
          <Routes>
            <Route path='/background-tasks' element={<BackgroundTasksPage />} />
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    await act(async () => {});
    expect(screen.getByTestId('bg-task-card-dream_consolidation')).toHaveTextContent('夜间梦境整编');

    // Enable 1-minute auto-refresh before User A opens the editor at revision 7
    fireEvent.click(screen.getByRole('combobox', { name: '自动刷新' }));
    fireEvent.click(screen.getByRole('option', { name: '每 1 分钟' }));

    // User A opens Edit modal at revision 7 and types a draft name
    fireEvent.click(screen.getByTestId('bg-task-edit-btn-dream_consolidation'));
    await act(async () => {});
    const nameInput = screen.getByTestId('bg-task-editor-name') as HTMLInputElement;
    fireEvent.change(nameInput, { target: { value: '甲的旧草稿名称' } });

    // Background auto-refresh arrives with revision 8 containing User B's concurrent update
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });
    expect(screen.getByTestId('bg-task-card-dream_consolidation')).toHaveTextContent('乙的并发更新');

    // User A clicks Save -> MUST still send frozen expectedRevision: 7 (NOT 8!)
    fireEvent.click(screen.getByRole('button', { name: '保存' }));
    await act(async () => {});

    expect(backgroundTasksMock.updateTask.invoke).toHaveBeenNthCalledWith(
      1,
      expect.objectContaining({
        id: 'dream_consolidation',
        expectedRevision: 7,
      })
    );

    // On 409 conflict: modal stays open, User A's draft is preserved, controlled conflict Alert is shown, and User B's edit stays intact
    expect(screen.getByTestId('bg-task-editor-modal')).toBeVisible();
    expect((screen.getByTestId('bg-task-editor-name') as HTMLInputElement).value).toBe('甲的旧草稿名称');
    expect(screen.getByTestId('bg-task-editor-conflict-alert')).toHaveTextContent('已被其他入口更新');
    expect(screen.getByTestId('bg-task-card-dream_consolidation')).toHaveTextContent('乙的并发更新');

    // User A clicks Reload latest -> reloads rev 8 spec ('乙的并发更新') and clears conflict Alert
    fireEvent.click(screen.getByTestId('bg-task-editor-reload-btn'));
    await act(async () => {});
    expect(screen.queryByTestId('bg-task-editor-conflict-alert')).toBeNull();
    expect((screen.getByTestId('bg-task-editor-name') as HTMLInputElement).value).toBe('乙的并发更新');

    // User A merges and saves -> sends updated expectedRevision: 8
    fireEvent.change(screen.getByTestId('bg-task-editor-name'), { target: { value: '乙的并发更新 + 甲合并' } });
    fireEvent.click(screen.getByRole('button', { name: '保存' }));
    await act(async () => {});

    expect(backgroundTasksMock.updateTask.invoke).toHaveBeenNthCalledWith(
      2,
      expect.objectContaining({
        id: 'dream_consolidation',
        expectedRevision: 8,
        spec: expect.objectContaining({ name: '乙的并发更新 + 甲合并' }),
      })
    );
  });

  it('[R1-7] wakes cold-start stale placeholder summary via a single read-only status fetch with polling off so expanded and 0px collapsed entries show real RED/YELLOW badges', async () => {
    // Exact Core service.rs:247 cold-start placeholder payload
    const coldStartSummary: BackgroundTaskSummaryResponse = {
      overallLevel: 'INACTIVE',
      counts: { total: 3, inactive: 3, green: 0, red: 0, yellow: 0 },
      generatedAt: null,
      stale: true,
    };

    backgroundTasksMock.summary.invoke.mockResolvedValueOnce(coldStartSummary);
    backgroundTasksMock.status.invoke.mockResolvedValueOnce(richStatus);

    const { unmount } = render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/conversation/conv-1']}>
          <Routes>
            <Route element={<Layout sider={<TestSider />} />}>
              <Route path='/conversation/:id' element={<div data-testid='chat-page'>Chat</div>} />
              <Route path='/background-tasks' element={<BackgroundTasksPage />} />
            </Route>
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    // Staying on chat route with default polling OFF (0 min): expanded entry converges to real RED badge
    const expandedEntry = await screen.findByTestId('sider-background-tasks-entry');
    await waitFor(() => {
      expect(within(expandedEntry).getByTestId('sider-background-tasks-badge')).toHaveAttribute('data-level', 'RED');
    });
    expect(backgroundTasksMock.summary.invoke).toHaveBeenCalledTimes(1);
    expect(backgroundTasksMock.status.invoke).toHaveBeenCalledTimes(1);
    expect(backgroundTasksMock.refresh.invoke).not.toHaveBeenCalled();

    // Collapse desktop sider to 0px -> floating dock entry ALSO shows real RED badge
    fireEvent.click(screen.getByText('toggle-sider'));
    const floatingBgTrigger = screen.getByTestId('sider-background-tasks-floating-entry');
    expect(within(floatingBgTrigger).getByTestId('sider-background-tasks-badge')).toHaveAttribute('data-level', 'RED');
    unmount();

    // Verify YELLOW convergence and no infinite retry loop if cold-start status wakeup rejects
    vi.clearAllMocks();
    quotaMock.get.invoke.mockResolvedValue(baseQuotaSnapshot);
    const yellowStatus: BackgroundTasksStatusResponse = {
      ...richStatus,
      overallLevel: 'YELLOW',
      counts: { total: 2, green: 1, yellow: 1, red: 0, inactive: 0 },
      tasks: [richStatus.tasks[1]],
    };
    backgroundTasksMock.summary.invoke.mockResolvedValueOnce(coldStartSummary);
    backgroundTasksMock.status.invoke.mockResolvedValueOnce(yellowStatus);

    const yellowRender = render(
      <I18nextProvider i18n={i18n}>
        <BackgroundTasksStateProvider>
          <SiderBackgroundTasksEntry isMobile={false} isActive={false} collapsed={false} onClick={() => {}} />
        </BackgroundTasksStateProvider>
      </I18nextProvider>
    );
    const yellowBadge = await screen.findByTestId('sider-background-tasks-badge');
    expect(yellowBadge).toHaveAttribute('data-level', 'YELLOW');
    expect(backgroundTasksMock.status.invoke).toHaveBeenCalledTimes(1);
    yellowRender.unmount();

    // Failure case: cold-start wakeup fails -> must NOT loop
    vi.clearAllMocks();
    backgroundTasksMock.summary.invoke.mockResolvedValue(coldStartSummary);
    backgroundTasksMock.status.invoke.mockRejectedValue(new Error('backend busy'));
    render(
      <I18nextProvider i18n={i18n}>
        <BackgroundTasksStateProvider>
          <SiderBackgroundTasksEntry isMobile={false} isActive={false} collapsed={false} onClick={() => {}} />
        </BackgroundTasksStateProvider>
      </I18nextProvider>
    );
    await waitFor(() => expect(backgroundTasksMock.status.invoke).toHaveBeenCalledTimes(1));
    await act(async () => {});
    expect(backgroundTasksMock.status.invoke).toHaveBeenCalledTimes(1);
  });

  it('[R1-8] preserves CLI-registered command probes/actions byte-for-byte on metadata-only edits and Form<->JSON switches without triggering 403', async () => {
    const cliCommandSpec = {
      id: 'jky_cli_command_task',
      name: 'CLI 监控任务',
      description: '由离线 CLI 登记',
      enabled: true,
      mode: 'scheduled' as const,
      probes: [
        {
          kind: 'command' as const,
          program: 'python',
          args: ['-I', '-B', 'scripts/bg_status.py', '--task', 'dream'],
          cwd: 'L:\\ExampleProject',
          // Intentionally NO timeoutMs — editor must NOT inject 15000!
        },
      ],
      actions: {
        runNow: {
          kind: 'command' as const,
          program: 'python',
          args: ['-I', 'scripts/run_dream.py'],
          cwd: 'L:\\ExampleProject',
          timeoutMs: 60000,
          confirmWarning: '立即触发 CLI 整编？',
        },
      },
    };

    // Pure round-trip invariant check
    const roundTripped = formDraftToSpec(specToFormDraft(cliCommandSpec));
    expect(roundTripped).toEqual(cliCommandSpec);
    expect('timeoutMs' in roundTripped.probes[0]).toBe(false);

    const cliStatus: BackgroundTasksStatusResponse = {
      ...richStatus,
      revision: 12,
      tasks: [
        {
          ...richStatus.tasks[0],
          id: cliCommandSpec.id,
          name: cliCommandSpec.name,
          description: cliCommandSpec.description,
        },
      ],
    };
    const cliDetail: BackgroundTaskDetailResponse = {
      ...cliStatus.tasks[0],
      spec: cliCommandSpec,
      probeResults: [],
      scheduledTasks: [],
      recentRuns: [],
    };
    backgroundTasksMock.status.invoke.mockResolvedValueOnce(cliStatus);
    backgroundTasksMock.getTask.invoke.mockResolvedValueOnce(cliDetail);

    // Simulate Core registry.rs:253 HTTP command protection guard verbatim
    backgroundTasksMock.updateTask.invoke.mockImplementationOnce(async ({ spec }) => {
      const bindingsUnchanged =
        JSON.stringify(spec.probes) === JSON.stringify(cliCommandSpec.probes) &&
        JSON.stringify(spec.actions) === JSON.stringify(cliCommandSpec.actions) &&
        spec.mode === cliCommandSpec.mode &&
        spec.enabled === cliCommandSpec.enabled;
      if (!bindingsUnchanged) {
        throw new BackendHttpError({
          method: 'PUT',
          path: `/api/background-tasks/tasks/${cliCommandSpec.id}`,
          status: 403,
          body: {
            code: 'BACKGROUND_TASK_COMMAND_REQUIRES_LOCAL_CLI',
            error: 'Register new command bindings with the local aioncore config background-tasks CLI',
          },
        });
      }
      return {
        revision: 13,
        status: {
          ...cliStatus,
          revision: 13,
          tasks: [{ ...cliStatus.tasks[0], name: spec.name }],
        },
      };
    });

    render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/background-tasks']}>
          <Routes>
            <Route path='/background-tasks' element={<BackgroundTasksPage />} />
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    fireEvent.click(await screen.findByTestId('bg-task-edit-btn-jky_cli_command_task'));
    await screen.findByTestId('bg-task-editor-modal');

    // Rename only in Form mode
    fireEvent.change(screen.getByTestId('bg-task-editor-name'), { target: { value: 'CLI 监控任务（已改名）' } });

    // Switch Form -> Advanced JSON -> verify lossless preservation of cwd, timeoutMs, and omitted probe timeoutMs
    fireEvent.click(screen.getByText('高级 JSON'));
    const jsonTextarea = (await screen.findByTestId('bg-task-editor-json-input')) as HTMLTextAreaElement;
    const jsonSpec = JSON.parse(jsonTextarea.value);
    expect(jsonSpec.name).toBe('CLI 监控任务（已改名）');
    expect(jsonSpec.probes).toEqual(cliCommandSpec.probes);
    expect('timeoutMs' in jsonSpec.probes[0]).toBe(false);
    expect(jsonSpec.actions).toEqual(cliCommandSpec.actions);

    // Switch back to Form and save -> passes Core 403 guard with byte-identical probes & actions
    fireEvent.click(screen.getByText('表单向导'));
    fireEvent.click(screen.getByRole('button', { name: '保存' }));

    await waitFor(() => {
      expect(backgroundTasksMock.updateTask.invoke).toHaveBeenCalledWith({
        id: cliCommandSpec.id,
        expectedRevision: 12,
        spec: {
          ...cliCommandSpec,
          name: 'CLI 监控任务（已改名）',
        },
      });
    });
    expect(await screen.findByText('CLI 监控任务（已改名）')).toBeVisible();
  });

  it('[R1-9] renders real Core scheduled.ps1 uri/lastRunAt/nextRunAt snapshots and service.rs started/finished structured audit receipts without [object Object]', async () => {
    // Exact Core scheduled.ps1:28-29 snapshot and service.rs:329,351-352 audit receipt shapes
    const coreContractDetail: BackgroundTaskDetailResponse = {
      ...dreamDetail,
      scheduledTasks: [
        {
          uri: '\\AIMaintenance\\DreamConsolidation',
          state: 'Ready',
          lastRunAt: '2026-12-02T03:00:00.0000000Z',
          nextRunAt: '2026-12-03T03:00:00.0000000Z',
          lastTaskResult: 0,
        },
      ],
      recentRuns: [
        {
          taskId: 'dream_consolidation',
          runId: '019a0000-0000-7000-8000-000000000001',
          action: 'runNow',
          at: '2026-12-02T09:15:00.123Z',
          state: 'started',
        },
        {
          taskId: 'dream_consolidation',
          runId: '019a0000-0000-7000-8000-000000000002',
          action: 'runNow',
          startedAt: '2026-12-02T09:00:00.000Z',
          at: '2026-12-02T09:00:02.456Z',
          state: 'finished',
          success: true,
          output: {
            applied: ['\\AIMaintenance\\DreamConsolidation'],
            running: false,
            token: 'CORE_RECEIPT_TOKEN_019',
          },
          error: null,
        },
        {
          taskId: 'dream_consolidation',
          runId: '019a0000-0000-7000-8000-000000000003',
          action: 'runNow',
          startedAt: '2026-12-02T08:00:00.000Z',
          at: '2026-12-02T08:00:01.000Z',
          state: 'finished',
          success: false,
          output: null,
          error: {
            code: 'BACKGROUND_TASK_COMMAND_FAILED',
            message: 'Command failed with Bearer coreerrsecret12345',
          },
        },
      ],
    };
    backgroundTasksMock.getTask.invoke.mockResolvedValueOnce(coreContractDetail);

    render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/background-tasks']}>
          <Routes>
            <Route path='/background-tasks' element={<BackgroundTasksPage />} />
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    fireEvent.click(await screen.findByTestId('bg-task-detail-btn-dream_consolidation'));
    const drawer = await screen.findByTestId('bg-task-detail-drawer');

    // Scheduled task snapshot section shows real uri and both lastRunAt / nextRunAt timestamps
    const snapshotCard = await within(drawer).findByTestId('bg-task-scheduled-snapshot-0');
    expect(snapshotCard).toHaveTextContent('\\AIMaintenance\\DreamConsolidation');
    expect(snapshotCard).not.toHaveTextContent('#1');
    expect(snapshotCard).toHaveTextContent('Ready');
    expect(snapshotCard).toHaveTextContent('上次运行:');
    expect(snapshotCard).toHaveTextContent('下次计划:');
    expect(snapshotCard).toHaveTextContent('上次结果码: 0');

    // Run 0: state='started' displays '进行中' instead of '—'
    const startedRun = within(drawer).getByTestId('bg-task-recent-run-0');
    expect(startedRun).toHaveTextContent('进行中');
    expect(startedRun).not.toHaveTextContent('—');

    // Run 1: finished success with object output -> structured JSON + redacted token, NO [object Object]
    const successRun = within(drawer).getByTestId('bg-task-recent-run-1');
    expect(successRun).toHaveTextContent('成功');
    expect(successRun).toHaveTextContent('DreamConsolidation');
    expect(successRun).toHaveTextContent('[REDACTED]');
    expect(successRun).not.toHaveTextContent('[object Object]');
    expect(successRun).not.toHaveTextContent('CORE_RECEIPT_TOKEN_019');

    // Run 2: finished failure with { code, message } object error -> structured text + redacted Bearer, NO [object Object]
    const failedRun = within(drawer).getByTestId('bg-task-recent-run-2');
    expect(failedRun).toHaveTextContent('失败');
    expect(failedRun).toHaveTextContent('[BACKGROUND_TASK_COMMAND_FAILED]');
    expect(failedRun).toHaveTextContent('Bearer [REDACTED]');
    expect(failedRun).not.toHaveTextContent('[object Object]');
    expect(failedRun).not.toHaveTextContent('coreerrsecret12345');
  });

  it('[R2-A] keeps old base revision and disables Save while reloading latest detail, and never promotes revision when detail reload fails', async () => {
    const rev8Status: BackgroundTasksStatusResponse = {
      ...richStatus,
      revision: 8,
      tasks: [{ ...richStatus.tasks[0], name: '乙的并发配置' }, ...richStatus.tasks.slice(1)],
    };
    const rev8Detail: BackgroundTaskDetailResponse = {
      ...dreamDetail,
      name: '乙的并发配置',
      spec: {
        ...dreamDetail.spec,
        name: '乙的并发配置',
      },
    };
    const rev9Status: BackgroundTasksStatusResponse = {
      ...rev8Status,
      revision: 9,
      tasks: [{ ...rev8Status.tasks[0], name: '乙的并发配置 + 甲合并' }, ...rev8Status.tasks.slice(1)],
    };

    let rejectReloadDetail!: (error: Error) => void;
    backgroundTasksMock.status.invoke
      .mockResolvedValueOnce(richStatus) // initial page load (rev 7)
      .mockResolvedValueOnce(rev8Status) // reload attempt #1 status succeeds (rev 8)
      .mockResolvedValueOnce(rev8Status); // reload attempt #2 status succeeds (rev 8)
    backgroundTasksMock.getTask.invoke
      .mockResolvedValueOnce(dreamDetail) // open edit at rev 7
      .mockImplementationOnce(
        () =>
          new Promise<BackgroundTaskDetailResponse>((_resolve, reject) => {
            rejectReloadDetail = reject;
          })
      )
      .mockResolvedValueOnce(rev8Detail); // reload attempt #2 detail succeeds (rev 8)

    const conflict409 = new BackendHttpError({
      method: 'PUT',
      path: '/api/background-tasks/tasks/dream_consolidation',
      status: 409,
      body: {
        code: 'BACKGROUND_TASK_REVISION_CONFLICT',
        error: 'Registry revision changed',
      },
    });
    backgroundTasksMock.updateTask.invoke
      .mockRejectedValueOnce(conflict409) // save #1 at rev 7 -> 409
      .mockRejectedValueOnce(conflict409) // save #2 after failed detail reload -> MUST STILL send rev 7!
      .mockResolvedValueOnce({ revision: 9, status: rev9Status }); // save #3 after successful reload -> sends rev 8

    render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/background-tasks']}>
          <Routes>
            <Route path='/background-tasks' element={<BackgroundTasksPage />} />
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    fireEvent.click(await screen.findByTestId('bg-task-edit-btn-dream_consolidation'));
    await screen.findByTestId('bg-task-editor-modal');

    // User A modifies draft on version 7 and hits Save -> 409
    fireEvent.change(screen.getByTestId('bg-task-editor-name'), { target: { value: '甲的旧草稿' } });
    fireEvent.click(screen.getByRole('button', { name: '保存' }));

    await screen.findByTestId('bg-task-editor-conflict-alert');
    expect(backgroundTasksMock.updateTask.invoke).toHaveBeenNthCalledWith(
      1,
      expect.objectContaining({ id: 'dream_consolidation', expectedRevision: 7 })
    );

    // Click Reload latest: status returns rev 8, getTask stays pending -> Save button MUST be disabled during reload
    fireEvent.click(screen.getByTestId('bg-task-editor-reload-btn'));
    const saveButton = screen.getByRole('button', { name: '保存' });
    await waitFor(() => {
      expect(saveButton).toBeDisabled();
    });
    fireEvent.click(saveButton);
    expect(backgroundTasksMock.updateTask.invoke).toHaveBeenCalledTimes(1);

    // Detail reload fails -> old draft and old revision (7) MUST stay intact
    await act(async () => {
      rejectReloadDetail(new Error('detail fetch timeout'));
    });

    await waitFor(() => {
      expect(screen.getByRole('button', { name: '保存' })).not.toBeDisabled();
    });
    expect((screen.getByTestId('bg-task-editor-name') as HTMLInputElement).value).toBe('甲的旧草稿');
    expect(screen.getByTestId('bg-task-editor-conflict-alert')).toHaveTextContent('detail fetch timeout');

    // Clicking Save after failed detail reload MUST still send expectedRevision: 7 (NEVER 8!)
    fireEvent.click(screen.getByRole('button', { name: '保存' }));
    await waitFor(() => {
      expect(backgroundTasksMock.updateTask.invoke).toHaveBeenCalledTimes(2);
    });
    expect(backgroundTasksMock.updateTask.invoke).toHaveBeenNthCalledWith(
      2,
      expect.objectContaining({
        id: 'dream_consolidation',
        expectedRevision: 7,
        spec: expect.objectContaining({ name: '甲的旧草稿' }),
      })
    );

    // Retry reload latest -> both status (rev 8) and detail (rev 8) succeed together
    fireEvent.click(screen.getByTestId('bg-task-editor-reload-btn'));
    await waitFor(() => {
      expect((screen.getByTestId('bg-task-editor-name') as HTMLInputElement).value).toBe('乙的并发配置');
    });
    expect(screen.queryByTestId('bg-task-editor-conflict-alert')).toBeNull();

    // Merge and save -> now submits expectedRevision: 8
    fireEvent.change(screen.getByTestId('bg-task-editor-name'), { target: { value: '乙的并发配置 + 甲合并' } });
    fireEvent.click(screen.getByRole('button', { name: '保存' }));
    await waitFor(() => {
      expect(backgroundTasksMock.updateTask.invoke).toHaveBeenNthCalledWith(
        3,
        expect.objectContaining({
          id: 'dream_consolidation',
          expectedRevision: 8,
          spec: expect.objectContaining({ name: '乙的并发配置 + 甲合并' }),
        })
      );
    });
  });

  it('[R2-C] advances expectedRevision sequentially (7 -> 8) across two consecutive edits from the same detail drawer using Core {revision, spec} responses', async () => {
    const specV8 = { ...dreamDetail.spec, name: '同抽屉第一次保存' };
    const specV9 = { ...dreamDetail.spec, name: '同抽屉第二次保存' };
    const statusV8: BackgroundTasksStatusResponse = {
      ...richStatus,
      revision: 8,
      tasks: [{ ...richStatus.tasks[0], name: '同抽屉第一次保存' }, ...richStatus.tasks.slice(1)],
    };
    const statusV9: BackgroundTasksStatusResponse = {
      ...richStatus,
      revision: 9,
      tasks: [{ ...richStatus.tasks[0], name: '同抽屉第二次保存' }, ...richStatus.tasks.slice(1)],
    };
    const detailV8: BackgroundTaskDetailResponse = {
      ...dreamDetail,
      name: '同抽屉第一次保存',
      spec: specV8,
    };
    const detailV9: BackgroundTaskDetailResponse = {
      ...dreamDetail,
      name: '同抽屉第二次保存',
      spec: specV9,
    };

    backgroundTasksMock.status.invoke.mockResolvedValueOnce(richStatus);
    backgroundTasksMock.getTask.invoke
      .mockResolvedValueOnce(dreamDetail)
      .mockResolvedValueOnce(detailV8)
      .mockResolvedValueOnce(detailV9);
    // Exact Core routes.rs:122 mutation response shape: { revision, spec } with NO status field
    backgroundTasksMock.updateTask.invoke
      .mockResolvedValueOnce({ revision: 8, spec: specV8 })
      .mockResolvedValueOnce({ revision: 9, spec: specV9 });
    backgroundTasksMock.refresh.invoke.mockResolvedValueOnce(statusV8).mockResolvedValueOnce(statusV9);

    render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/background-tasks']}>
          <Routes>
            <Route path='/background-tasks' element={<BackgroundTasksPage />} />
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    // Open detail drawer at revision 7
    fireEvent.click(await screen.findByTestId('bg-task-detail-btn-dream_consolidation'));
    const drawer = await screen.findByTestId('bg-task-detail-drawer');
    await waitFor(() => {
      expect(backgroundTasksMock.getTask.invoke).toHaveBeenCalledTimes(1);
    });

    // Edit #1 from inside the open detail drawer
    fireEvent.click(within(drawer).getByTestId('bg-task-detail-edit-btn'));
    await screen.findByTestId('bg-task-editor-modal');
    fireEvent.change(screen.getByTestId('bg-task-editor-name'), { target: { value: '同抽屉第一次保存' } });
    fireEvent.click(screen.getByRole('button', { name: '保存' }));

    await waitFor(() => {
      expect(backgroundTasksMock.updateTask.invoke).toHaveBeenNthCalledWith(
        1,
        expect.objectContaining({
          id: 'dream_consolidation',
          expectedRevision: 7,
          spec: expect.objectContaining({ name: '同抽屉第一次保存' }),
        })
      );
    });
    await waitFor(() => {
      expect(screen.queryByTestId('bg-task-editor-modal')).toBeNull();
      expect(backgroundTasksMock.getTask.invoke).toHaveBeenCalledTimes(2);
    });

    // Edit #2 from the SAME open detail drawer -> MUST open with saved name and submit expectedRevision: 8!
    fireEvent.click(within(screen.getByTestId('bg-task-detail-drawer')).getByTestId('bg-task-detail-edit-btn'));
    await screen.findByTestId('bg-task-editor-modal');
    expect((screen.getByTestId('bg-task-editor-name') as HTMLInputElement).value).toBe('同抽屉第一次保存');
    fireEvent.change(screen.getByTestId('bg-task-editor-name'), { target: { value: '同抽屉第二次保存' } });
    fireEvent.click(screen.getByRole('button', { name: '保存' }));

    await waitFor(() => {
      expect(backgroundTasksMock.updateTask.invoke).toHaveBeenNthCalledWith(
        2,
        expect.objectContaining({
          id: 'dream_consolidation',
          expectedRevision: 8,
          spec: expect.objectContaining({ name: '同抽屉第二次保存' }),
        })
      );
    });
    expect(screen.queryByTestId('bg-task-editor-conflict-alert')).toBeNull();
    await waitFor(() => {
      expect(screen.getByTestId('bg-task-card-dream_consolidation')).toHaveTextContent('同抽屉第二次保存');
    });
  });

  it('[R2-E] keeps sidebar cold-start status wakeup summary-only so first navigation into /background-tasks still fetches latest status with polling off', async () => {
    const coldStartSummary: BackgroundTaskSummaryResponse = {
      overallLevel: 'INACTIVE',
      counts: { total: 3, inactive: 3, green: 0, red: 0, yellow: 0 },
      generatedAt: null,
      stale: true,
    };
    const rev8Status: BackgroundTasksStatusResponse = {
      ...richStatus,
      revision: 8,
      overallLevel: 'YELLOW',
      counts: { total: 3, green: 1, yellow: 1, red: 0, inactive: 1 },
      tasks: [
        { ...richStatus.tasks[0], name: '外部新修改的任务名', level: 'GREEN', status: 'ok', alerts: [] },
        richStatus.tasks[1],
        richStatus.tasks[2],
      ],
    };

    backgroundTasksMock.summary.invoke.mockResolvedValueOnce(coldStartSummary);
    backgroundTasksMock.status.invoke.mockResolvedValueOnce(richStatus).mockResolvedValueOnce(rev8Status);

    render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/conversation/conv-1']}>
          <Routes>
            <Route element={<Layout sider={<TestSider />} />}>
              <Route path='/conversation/:id' element={<div data-testid='chat-page'>Chat</div>} />
              <Route path='/background-tasks' element={<BackgroundTasksPage />} />
            </Route>
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    // On chat page with polling OFF: cold-start wakeup updates expanded sider badge to RED via 1 status GET
    const siderEntry = await screen.findByTestId('sider-background-tasks-entry');
    await waitFor(() => {
      expect(within(siderEntry).getByTestId('sider-background-tasks-badge')).toHaveAttribute('data-level', 'RED');
    });
    expect(backgroundTasksMock.summary.invoke).toHaveBeenCalledTimes(1);
    expect(backgroundTasksMock.status.invoke).toHaveBeenCalledTimes(1);
    expect(backgroundTasksMock.refresh.invoke).not.toHaveBeenCalled();

    // User clicks real sidebar entry to enter /background-tasks for the FIRST time -> MUST fetch latest rev 8 status!
    fireEvent.click(siderEntry);
    await screen.findByTestId('background-tasks-header');

    await waitFor(() => {
      expect(backgroundTasksMock.status.invoke).toHaveBeenCalledTimes(2);
    });
    expect(await screen.findByText('外部新修改的任务名')).toBeVisible();
    expect(screen.queryByText('夜间梦境整编')).toBeNull();
    expect(screen.getByTestId('bg-tasks-overall-tag')).toHaveTextContent('关注');
    expect(backgroundTasksMock.refresh.invoke).not.toHaveBeenCalled();
  });

  it('[023-A2] renders periodic_governance_retro detail with malformed {} timestamps, snake_case + camelCase duplicate-URI snapshots, and abnormal object probe fields without crashing or duplicate-key warnings', async () => {
    const writeTextMock = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText: writeTextMock },
    });
    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});

    const periodicListItem = {
      id: 'periodic_governance_retro',
      name: '周期治理与回顾',
      description: {} as unknown as string | null,
      mode: 'scheduled' as const,
      enabled: true,
      level: 'YELLOW' as const,
      status: {} as unknown as string,
      summary: {} as unknown as string,
      lastRunAt: {} as unknown as string | null,
      nextRunAt: {} as unknown as string | null,
      alerts: ['WeeklyGovernanceRetro 尚未运行'],
      actions: {
        runNow: { available: true, requiresConfirm: true, confirmWarning: '立即运行每日治理体检？' },
        pause: { available: true },
        resume: { available: true },
      },
    };

    const periodicStatus: BackgroundTasksStatusResponse = {
      schemaVersion: 1,
      revision: 11,
      generatedAt: '2026-12-09T07:00:00Z',
      overallLevel: 'YELLOW',
      counts: { total: 1, green: 0, yellow: 1, red: 0, inactive: 0 },
      tasks: [periodicListItem],
    };

    // Mirrors real production GET /api/background-tasks/tasks/periodic_governance_retro payload:
    // probe 1 (report_select / bg_status.py) emits snake_case snapshots;
    // probe 2 (scheduled_task / scheduled.ps1) emits camelCase snapshots with the same URIs and {} for AutomationNull timestamps.
    const periodicCrashDetail = {
      ...periodicListItem,
      spec: {
        id: 'periodic_governance_retro',
        name: '周期治理与回顾',
        enabled: true,
        mode: 'scheduled' as const,
        probes: [
          { kind: 'report_select' as const, source: 'jky_bg_status', selectId: 'periodic_governance_retro' },
          {
            kind: 'scheduled_task' as const,
            tasks: ['\\AIMaintenance\\DailyGovernanceCheck', '\\AIMaintenance\\WeeklyGovernanceRetro'],
          },
        ],
        actions: {},
      },
      probeResults: [
        {
          probe: { kind: {} as unknown as string },
          result: {
            level: 'YELLOW' as const,
            status: {} as unknown as string,
            summary: { reason: 'degraded_probe', token: 'PROBE_SECRET_023' } as unknown as string,
          },
        },
      ],
      scheduledTasks: [
        {
          uri: '\\AIMaintenance\\DailyGovernanceCheck',
          task_path: '\\AIMaintenance\\',
          task_name: 'DailyGovernanceCheck',
          state: 'Ready',
          last_run_time: '2026-12-09T01:00:00+08:00',
          next_run_time: '2026-12-10T01:00:00+08:00',
          last_task_result: 0,
        },
        {
          uri: '\\AIMaintenance\\WeeklyGovernanceRetro',
          task_path: '\\AIMaintenance\\',
          task_name: 'WeeklyGovernanceRetro',
          state: 'Ready',
          last_run_time: null,
          next_run_time: '2026-12-13T10:00:00+08:00',
          last_task_result: 267011,
        },
        {
          uri: '\\AIMaintenance\\DailyGovernanceCheck',
          state: {} as unknown as string,
          lastRunAt: '2026-12-08T17:00:00.0000000Z',
          nextRunAt: '2026-12-09T17:00:00.0000000Z',
          lastTaskResult: 0,
        },
        {
          uri: '\\AIMaintenance\\WeeklyGovernanceRetro',
          state: 'Ready',
          lastRunAt: {} as unknown as string | null,
          nextRunAt: {} as unknown as string | null,
          lastTaskResult: 267011,
        },
      ],
      recentRuns: [
        {
          taskId: 'periodic_governance_retro',
          action: {} as unknown as string,
          at: {} as unknown as string | null,
          state: {} as unknown as string,
        },
      ],
    } as unknown as BackgroundTaskDetailResponse;

    backgroundTasksMock.status.invoke.mockResolvedValueOnce(periodicStatus);
    backgroundTasksMock.getTask.invoke.mockResolvedValueOnce(periodicCrashDetail);

    render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/background-tasks']}>
          <Routes>
            <Route path='/background-tasks' element={<BackgroundTasksPage />} />
            <Route path='/guid' element={<GuidPrefillProbe />} />
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    // List card renders malformed {} timestamps/status/summary cleanly as '—' with zero crashes
    const card = await screen.findByTestId('bg-task-card-periodic_governance_retro');
    expect(card).toHaveTextContent('周期治理与回顾');
    expect(card).toHaveTextContent('上次运行: —');
    expect(card).toHaveTextContent('下次计划: —');
    expect(card).not.toHaveTextContent('[object Object]');

    // Click "详情排查" -> opens drawer without throwing Objects are not valid as a React child
    fireEvent.click(within(card).getByTestId('bg-task-detail-btn-periodic_governance_retro'));
    const drawer = await screen.findByTestId('bg-task-detail-drawer');
    await waitFor(() => {
      expect(backgroundTasksMock.getTask.invoke).toHaveBeenCalledWith({ id: 'periodic_governance_retro' });
    });

    // Overview shows fallback '—' for malformed {} timestamps & summary
    expect(drawer).toHaveTextContent('上次运行: —');
    expect(drawer).toHaveTextContent('下次计划: —');
    expect(drawer).not.toHaveTextContent('[object Object]');

    // Probe card guards abnormal object probeKind / probeStatus / probeSummary & redacts object tokens
    const probeCard = within(drawer).getByTestId('bg-task-probe-result-0');
    expect(probeCard).toHaveTextContent('Probe #1');
    expect(probeCard).toHaveTextContent('degraded_probe');
    expect(probeCard).toHaveTextContent('[REDACTED]');
    expect(probeCard).not.toHaveTextContent('PROBE_SECRET_023');

    // All 4 snake_case + camelCase duplicate-URI snapshots render cleanly
    const snakeDaily = within(drawer).getByTestId('bg-task-scheduled-snapshot-0');
    expect(snakeDaily).toHaveTextContent('\\AIMaintenance\\DailyGovernanceCheck');
    expect(snakeDaily).toHaveTextContent('上次运行:');
    expect(snakeDaily).not.toHaveTextContent('上次运行: —');
    expect(snakeDaily).toHaveTextContent('下次计划:');
    expect(snakeDaily).not.toHaveTextContent('下次计划: —');
    expect(snakeDaily).toHaveTextContent('上次结果码: 0');

    const snakeWeekly = within(drawer).getByTestId('bg-task-scheduled-snapshot-1');
    expect(snakeWeekly).toHaveTextContent('\\AIMaintenance\\WeeklyGovernanceRetro');
    expect(snakeWeekly).toHaveTextContent('上次运行: —');
    expect(snakeWeekly).toHaveTextContent('下次计划:');
    expect(snakeWeekly).not.toHaveTextContent('下次计划: —');
    expect(snakeWeekly).toHaveTextContent('上次结果码: 267011');

    const camelDaily = within(drawer).getByTestId('bg-task-scheduled-snapshot-2');
    expect(camelDaily).toHaveTextContent('\\AIMaintenance\\DailyGovernanceCheck');
    expect(camelDaily).toHaveTextContent('上次运行:');
    expect(camelDaily).not.toHaveTextContent('上次运行: —');
    expect(camelDaily).toHaveTextContent('下次计划:');
    expect(camelDaily).not.toHaveTextContent('下次计划: —');
    expect(camelDaily).toHaveTextContent('上次结果码: 0');
    expect(camelDaily).not.toHaveTextContent('[object Object]');

    const camelWeeklyCrash = within(drawer).getByTestId('bg-task-scheduled-snapshot-3');
    expect(camelWeeklyCrash).toHaveTextContent('\\AIMaintenance\\WeeklyGovernanceRetro');
    expect(camelWeeklyCrash).toHaveTextContent('上次运行: —');
    expect(camelWeeklyCrash).toHaveTextContent('下次计划: —');
    expect(camelWeeklyCrash).toHaveTextContent('上次结果码: 267011');

    // Recent run with malformed {} action/state/at renders fallback without crashing
    const runCard = within(drawer).getByTestId('bg-task-recent-run-0');
    expect(runCard).toHaveTextContent('action');
    expect(runCard).toHaveTextContent('—');

    // Copy diagnostic Markdown succeeds with zero exceptions and no [object Object]
    fireEvent.click(within(drawer).getByTestId('bg-task-copy-diagnostic-btn'));
    await waitFor(() => {
      expect(writeTextMock).toHaveBeenCalledTimes(1);
    });
    const copiedMarkdown = writeTextMock.mock.calls[0][0] as string;
    expect(copiedMarkdown).toContain('periodic_governance_retro');
    expect(copiedMarkdown).toContain('- **上次运行**: —');
    expect(copiedMarkdown).toContain('- **下次计划**: —');
    expect(copiedMarkdown).not.toContain('[object Object]');
    expect(copiedMarkdown).not.toContain('PROBE_SECRET_023');

    // Click "发送排查" navigates to /guid with sanitized prefill and never auto-sends
    fireEvent.click(within(drawer).getByTestId('bg-task-troubleshoot-btn'));
    const prefillInput = (await screen.findByTestId('guid-prefill-input')) as HTMLTextAreaElement;
    expect(prefillInput.value).toContain('periodic_governance_retro');
    expect(prefillInput.value).not.toContain('[object Object]');
    expect(prefillInput.value).not.toContain('PROBE_SECRET_023');
    expect(screen.getByTestId('guid-focus-flag')).toHaveTextContent('true');
    expect(sendMessageSpy).not.toHaveBeenCalled();

    // Zero React child object or duplicate-key console errors
    const reactErrorMessages = consoleErrorSpy.mock.calls.map((args) => args.map(String).join(' '));
    expect(reactErrorMessages.some((msg) => msg.includes('Objects are not valid as a React child'))).toBe(false);
    expect(reactErrorMessages.some((msg) => msg.includes('Encountered two children with the same key'))).toBe(false);
  });

  it('[023-A2-sider] renders collapsed sider hover popover safely when generatedAt, task.name, or task.summary are malformed {} objects', async () => {
    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const malformedSummary = {
      overallLevel: 'YELLOW' as const,
      counts: { total: 1, green: 0, yellow: 1, red: 0, inactive: 0 },
      generatedAt: {} as unknown as string | null,
      stale: false,
    };
    const malformedStatus: BackgroundTasksStatusResponse = {
      schemaVersion: 1,
      revision: 12,
      generatedAt: {} as unknown as string,
      overallLevel: 'YELLOW',
      counts: { total: 1, green: 0, yellow: 1, red: 0, inactive: 0 },
      tasks: [
        {
          id: 'periodic_governance_retro',
          name: {} as unknown as string,
          mode: 'scheduled',
          level: 'YELLOW',
          status: 'warning',
          summary: {} as unknown as string,
          lastRunAt: {} as unknown as string | null,
          nextRunAt: {} as unknown as string | null,
          alerts: [],
        },
      ],
    };
    backgroundTasksMock.summary.invoke.mockResolvedValueOnce(malformedSummary);
    backgroundTasksMock.status.invoke.mockResolvedValueOnce(malformedStatus);

    render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/background-tasks']}>
          <Routes>
            <Route element={<Layout sider={<TestSider />} />}>
              <Route path='/background-tasks' element={<BackgroundTasksPage />} />
            </Route>
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    await screen.findByTestId('bg-task-card-periodic_governance_retro');
    fireEvent.click(screen.getByText('toggle-sider'));
    const floatingTrigger = screen.getByTestId('sider-background-tasks-floating-entry');
    fireEvent.mouseEnter(floatingTrigger);

    const popover = await screen.findByTestId('sider-background-tasks-popover-content');
    expect(popover).toHaveTextContent('1 项需关注');
    expect(popover).toHaveTextContent('—');
    expect(popover).not.toHaveTextContent('[object Object]');

    const reactErrorMessages = consoleErrorSpy.mock.calls.map((args) => args.map(String).join(' '));
    expect(reactErrorMessages.some((msg) => msg.includes('Objects are not valid as a React child'))).toBe(false);
    expect(reactErrorMessages.some((msg) => msg.includes('Encountered two children with the same key'))).toBe(false);
  });

  it('[023-A2-fix] preserves keyboard focus on hot_state_mirror detail button across 1-minute auto-refresh reordering and opens original task via keyboard', async () => {
    vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] });
    vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible');
    const user = userEvent.setup({ delay: null });

    const dreamTask = richStatus.tasks[0];
    const mirrorTask = richStatus.tasks[1];
    const initialStatus: BackgroundTasksStatusResponse = {
      schemaVersion: 1,
      revision: 20,
      generatedAt: '2026-12-09T09:00:00Z',
      overallLevel: 'RED',
      counts: { total: 2, green: 0, yellow: 1, red: 1, inactive: 0 },
      tasks: [dreamTask, mirrorTask],
    };
    const afterPollStatus: BackgroundTasksStatusResponse = {
      schemaVersion: 1,
      revision: 21,
      generatedAt: '2026-12-09T09:01:00Z',
      overallLevel: 'YELLOW',
      counts: { total: 2, green: 1, yellow: 1, red: 0, inactive: 0 },
      tasks: [
        {
          ...dreamTask,
          level: 'GREEN',
          status: 'healthy',
          summary: '整编已恢复正常',
          alerts: [],
        },
        mirrorTask,
      ],
    };
    const mirrorDetail: BackgroundTaskDetailResponse = {
      ...mirrorTask,
      spec: {
        id: 'hot_state_mirror',
        name: '热状态实时镜像',
        description: '常驻同步守护',
        enabled: true,
        mode: 'resident',
        probes: [],
        actions: {},
      },
      probeResults: [],
      scheduledTasks: [],
      recentRuns: [],
    };

    backgroundTasksMock.status.invoke.mockResolvedValueOnce(initialStatus);
    backgroundTasksMock.refresh.invoke.mockResolvedValueOnce(afterPollStatus);
    backgroundTasksMock.getTask.invoke.mockImplementation(async ({ id }: { id: string }) =>
      id === 'hot_state_mirror' ? mirrorDetail : dreamDetail
    );

    const { container } = render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/background-tasks']}>
          <Routes>
            <Route path='/background-tasks' element={<BackgroundTasksPage />} />
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    await act(async () => {});

    // Before polling: RED dream_consolidation sorts before YELLOW hot_state_mirror
    const initialCards = Array.from(container.querySelectorAll('article'));
    expect(initialCards.map((el) => el.getAttribute('data-testid'))).toEqual([
      'bg-task-card-dream_consolidation',
      'bg-task-card-hot_state_mirror',
    ]);

    // Enable 1-minute auto-refresh
    const select = screen.getByRole('combobox', { name: '自动刷新' });
    fireEvent.click(select);
    fireEvent.click(screen.getByRole('option', { name: '每 1 分钟' }));

    // Focus the detail button of YELLOW hot_state_mirror
    const mirrorDetailBtn = screen.getByTestId('bg-task-detail-btn-hot_state_mirror');
    mirrorDetailBtn.focus();
    expect(document.activeElement).toBe(mirrorDetailBtn);

    // Advance 60 seconds: dream_consolidation turns GREEN, so hot_state_mirror moves to index 0
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    expect(backgroundTasksMock.refresh.invoke).toHaveBeenCalledTimes(1);
    const reorderedCards = Array.from(container.querySelectorAll('article'));
    expect(reorderedCards.map((el) => el.getAttribute('data-testid'))).toEqual([
      'bg-task-card-hot_state_mirror',
      'bg-task-card-dream_consolidation',
    ]);
    expect(screen.getByTestId('bg-task-card-dream_consolidation')).toHaveTextContent('正常');

    // Keyboard focus MUST stay on the exact hot_state_mirror detail button (not fall back to BODY)
    expect(screen.getByTestId('bg-task-detail-btn-hot_state_mirror')).toBe(mirrorDetailBtn);
    expect(document.activeElement).toBe(mirrorDetailBtn);

    // Pressing Enter via keyboard activates the still-focused button and opens hot_state_mirror detail
    await user.keyboard('{Enter}');
    await act(async () => {});

    expect(backgroundTasksMock.getTask.invoke).toHaveBeenCalledTimes(1);
    expect(backgroundTasksMock.getTask.invoke).toHaveBeenCalledWith({ id: 'hot_state_mirror' });
    const drawer = screen.getByTestId('bg-task-detail-drawer');
    expect(drawer).toHaveTextContent('hot_state_mirror');
    expect(drawer).toHaveTextContent('最近一次心跳略有延迟');
  });
});
