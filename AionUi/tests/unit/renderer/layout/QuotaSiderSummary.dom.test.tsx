/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React from 'react';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { createInstance } from 'i18next';
import { I18nextProvider } from 'react-i18next';
import { MemoryRouter, Route, Routes, useLocation, useNavigate } from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { QuotaSnapshot } from '@/common/types/quota';
import commonEn from '@renderer/services/i18n/locales/en-US/common.json';
import commonZh from '@renderer/services/i18n/locales/zh-CN/common.json';
import settingsEn from '@renderer/services/i18n/locales/en-US/settings.json';
import settingsZh from '@renderer/services/i18n/locales/zh-CN/settings.json';

const quotaMock = vi.hoisted(() => ({
  get: { invoke: vi.fn() },
  refresh: { invoke: vi.fn() },
  switchAccount: { invoke: vi.fn() },
  removeAccount: { invoke: vi.fn() },
}));

vi.mock('@/common/adapter/ipcBridge', () => ({
  quota: quotaMock,
  backgroundTasks: {
    summary: {
      invoke: () =>
        Promise.resolve({
          overallLevel: 'INACTIVE',
          counts: { total: 0, green: 0, yellow: 0, red: 0, inactive: 0 },
          generatedAt: null,
          stale: false,
        }),
    },
    status: {
      invoke: () =>
        Promise.resolve({
          schemaVersion: 1,
          revision: 0,
          generatedAt: '',
          overallLevel: 'INACTIVE',
          counts: { total: 0, green: 0, yellow: 0, red: 0, inactive: 0 },
          tasks: [],
        }),
    },
    refresh: {
      invoke: () =>
        Promise.resolve({
          schemaVersion: 1,
          revision: 0,
          generatedAt: '',
          overallLevel: 'INACTIVE',
          counts: { total: 0, green: 0, yellow: 0, red: 0, inactive: 0 },
          tasks: [],
        }),
    },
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
    ArrowCircleLeft: icon('ArrowCircleLeft'),
    ChartPie: icon('ChartPie'),
    CloseOne: icon('CloseOne'),
    CloseSmall: icon('CloseSmall'),
    Delete: icon('Delete'),
    Moon: icon('Moon'),
    Refresh: icon('Refresh'),
    SettingTwo: icon('SettingTwo'),
    SunOne: icon('SunOne'),
    Switch: icon('Switch'),
  };
});

vi.mock('@/common/config/constants', () => ({
  TEAM_MODE_ENABLED: true,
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
import { QuotaStateProvider } from '@renderer/components/layout/QuotaStateContext';
import SiderFooter from '@renderer/components/layout/Sider/SiderFooter';
import { useLayoutContext } from '@renderer/hooks/context/LayoutContext';
import QuotaPage from '@renderer/pages/quota';
import { getSiderTooltipProps } from '@renderer/utils/ui/siderTooltip';

const readTime = Date.parse('2026-11-30T01:30:00Z');
const baseNow = readTime + 30 * 60_000;
const agyWindows = [
  {
    key: 'agy_gemini-5h',
    label: 'Gemini 5h',
    longLabel: 'Gemini Models · Five Hour Limit Remaining',
    usedPercent: 3,
    windowSeconds: 18_000,
    resetsAt: '2026-11-30T04:30:00Z',
  },
  {
    key: 'agy_claude-weekly',
    label: 'Claude 7d',
    longLabel: 'Claude Models · Weekly Limit Remaining',
    usedPercent: 100,
    windowSeconds: 604_800,
    resetsAt: '2026-12-01T01:30:00Z',
  },
  {
    key: 'agy_gemini-weekly',
    label: 'Gemini 7d',
    longLabel: 'Gemini Models · Weekly Limit Remaining',
    windowSeconds: 604_800,
    resetsAt: '2026-12-03T01:30:00Z',
  },
];

const richSnapshot: QuotaSnapshot = {
  accounts: [
    {
      provider: 'claude',
      serviceName: 'CLAUDE CODE',
      status: 'ok',
      email: 'claude@example.test',
      fetchedAt: readTime,
      windows: [
        {
          key: 'five_hour',
          label: '5h',
          longLabel: '5 hours',
          usedPercent: 35,
          windowSeconds: 18_000,
          resetsAt: '2026-11-30T05:00:00Z',
        },
      ],
    },
    {
      provider: 'codex',
      serviceName: 'CODEX',
      status: 'ok',
      email: 'codex@example.test',
      fetchedAt: readTime,
      windows: [
        {
          key: 'codex_primary',
          label: '5h',
          longLabel: '5 hours',
          usedPercent: 18,
          windowSeconds: 18_000,
          resetsAt: '2026-11-30T05:00:00Z',
        },
        {
          key: 'codex_secondary',
          label: '7d',
          longLabel: '7 days',
          usedPercent: 60,
          windowSeconds: 604_800,
          resetsAt: '2026-12-06T01:30:00Z',
        },
      ],
      savedAccounts: [
        {
          accountKey: 'codex-1',
          provider: 'codex',
          displayAccount: 'codex@example.test',
          isActive: true,
          lastActiveAt: readTime,
        },
        {
          accountKey: 'codex-2',
          provider: 'codex',
          displayAccount: 'codex-backup@example.test',
          isActive: false,
          lastActiveAt: readTime - 60_000,
        },
      ],
    },
    {
      provider: 'antigravity',
      serviceName: 'ANTIGRAVITY',
      status: 'ok',
      email: 'agy@example.test',
      warningCode: 'AGY_OFFICIAL_USAGE_ONLY',
      source: 'Antigravity CLI · /usage',
      reason: 'Use /usage in Antigravity CLI to view live quota.',
      fetchedAt: readTime,
      windows: [],
    },
  ],
  history: {},
  updatedAt: readTime,
};

const i18n = createInstance();

beforeEach(async () => {
  vi.resetAllMocks();
  localStorage.clear();
  vi.spyOn(Date, 'now').mockReturnValue(baseNow);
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
  await i18n.init({
    lng: 'zh-CN',
    resources: {
      'zh-CN': { translation: { common: commonZh, settings: settingsZh } },
      'en-US': { translation: { common: commonEn, settings: settingsEn } },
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
  return (
    <div>
      <button type='button' onClick={() => navigate('/conversation/conv-1')}>
        go-chat
      </button>
      <button type='button' onClick={() => navigate('/team/team-1')}>
        go-team
      </button>
      <button type='button' onClick={() => navigate('/settings/agent')}>
        go-settings
      </button>
      <button type='button' onClick={() => layout?.setSiderCollapsed(!collapsed)}>
        toggle-sider
      </button>
      <SiderFooter
        isMobile={false}
        isSettings={isSettings}
        collapsed={collapsed}
        theme='light'
        siderTooltipProps={getSiderTooltipProps(collapsed)}
        onSettingsClick={() => navigate('/settings/agent')}
        onThemeToggle={() => {}}
        onQuotaClick={() => navigate('/quota')}
        isQuotaActive={location.pathname === '/quota'}
      />
    </div>
  );
};

describe('Global QuotaStateProvider and SiderFooter quota summary', () => {
  it('shares a single quota snapshot and single auto-refresh loop across chat, team, and /quota routes and syncs account switch', async () => {
    vi.useFakeTimers();
    vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible');

    const activeSnapshot: QuotaSnapshot = {
      ...richSnapshot,
      accounts: richSnapshot.accounts.map((account) =>
        account.provider === 'antigravity'
          ? {
              ...account,
              accountKey: 'agy-1',
              windows: agyWindows,
              warningCode: undefined,
              reason: undefined,
              source: 'Antigravity CLI · agy -p /usage',
              savedAccounts: [
                {
                  provider: 'antigravity',
                  accountKey: 'agy-1',
                  displayAccount: 'agy@example.test',
                  isActive: true,
                  lastActiveAt: readTime,
                },
                {
                  provider: 'antigravity',
                  accountKey: 'agy-2',
                  displayAccount: 'agy-backup@example.test',
                  isActive: false,
                  lastActiveAt: readTime - 60_000,
                },
              ],
            }
          : account
      ),
    };

    const refreshedSnapshot: QuotaSnapshot = {
      ...activeSnapshot,
      accounts: activeSnapshot.accounts.map((account) =>
        account.provider === 'antigravity'
          ? { ...account, windows: [{ ...agyWindows[0], usedPercent: 11 }, ...agyWindows.slice(1)] }
          : account
      ),
      updatedAt: readTime + 60_000,
    };

    const switchedSnapshot: QuotaSnapshot = {
      ...refreshedSnapshot,
      accounts: refreshedSnapshot.accounts.map((account) =>
        account.provider === 'codex'
          ? {
              ...account,
              email: 'codex-backup@example.test',
              windows: [{ ...account.windows[0], usedPercent: 5 }],
              savedAccounts: [
                { ...account.savedAccounts![0], isActive: false },
                { ...account.savedAccounts![1], isActive: true },
              ],
            }
          : account
      ),
    };

    const agySwitchedSnapshot: QuotaSnapshot = {
      ...switchedSnapshot,
      accounts: switchedSnapshot.accounts.map((account) =>
        account.provider === 'antigravity'
          ? {
              ...account,
              accountKey: 'agy-2',
              email: 'agy-backup@example.test',
              windows: [{ ...agyWindows[0], usedPercent: 44 }],
              savedAccounts: [
                {
                  ...account.savedAccounts![0],
                  isActive: false,
                  windows: account.windows,
                  lastFetchedAt: readTime + 60_000,
                },
                { ...account.savedAccounts![1], isActive: true },
              ],
            }
          : account
      ),
    };

    quotaMock.get.invoke.mockResolvedValue(activeSnapshot);
    quotaMock.refresh.invoke.mockResolvedValue(refreshedSnapshot);
    quotaMock.switchAccount.invoke.mockResolvedValueOnce(switchedSnapshot).mockResolvedValueOnce(agySwitchedSnapshot);

    render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/conversation/conv-1']}>
          <Routes>
            <Route element={<Layout sider={<TestSider />} />}>
              <Route path='/conversation/:id' element={<div data-testid='chat-page'>Chat</div>} />
              <Route path='/team/:id' element={<div data-testid='team-page'>Team</div>} />
              <Route path='/quota' element={<QuotaPage />} />
            </Route>
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    await act(async () => {});

    // Initial load on single-chat route fetched once and rendered all 3 providers in Codex -> AGY -> Claude order
    expect(quotaMock.get.invoke).toHaveBeenCalledTimes(1);
    const summaryButton = screen.getByTestId('sider-quota-summary');
    const rows = [
      within(summaryButton).getByTestId('sider-quota-row-codex'),
      within(summaryButton).getByTestId('sider-quota-row-antigravity'),
      within(summaryButton).getByTestId('sider-quota-row-claude'),
    ];
    expect(rows[0].compareDocumentPosition(rows[1]) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(rows[1].compareDocumentPosition(rows[2]) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(rows[0]).toHaveTextContent('Codex');
    expect(rows[0]).toHaveTextContent('5h 82% · 7d 40%');
    expect(rows[1]).toHaveTextContent('AGY');
    expect(rows[1]).toHaveTextContent('Gemini 5h 97% · Claude 7d 0% · Gemini 7d —');
    expect(rows[2]).toHaveTextContent('Claude');
    expect(rows[2]).toHaveTextContent('5h 65%');

    // Switch to Team route: shares snapshot without refetching
    fireEvent.click(screen.getByText('go-team'));
    expect(screen.getByTestId('team-page')).toBeVisible();
    expect(quotaMock.get.invoke).toHaveBeenCalledTimes(1);
    expect(within(summaryButton).getByTestId('sider-quota-row-claude')).toHaveTextContent('5h 65%');

    // Click SiderFooter summary to navigate to /quota: still single quota.get call
    fireEvent.click(summaryButton);
    expect(screen.getByRole('heading', { name: '额度' })).toBeVisible();
    expect(quotaMock.get.invoke).toHaveBeenCalledTimes(1);

    // Enable 1-minute auto-refresh on /quota, then leave back to chat route
    const interval = screen.getByRole('combobox', { name: '自动刷新' });
    fireEvent.click(interval);
    fireEvent.click(screen.getByRole('option', { name: '每 1 分钟' }));
    fireEvent.click(screen.getByText('go-chat'));
    expect(screen.getByTestId('chat-page')).toBeVisible();

    // Auto-refresh keeps running while on chat route and updates SiderFooter with a single refresh call
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });
    expect(quotaMock.refresh.invoke).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId('sider-quota-row-antigravity')).toHaveTextContent('Gemini 5h 89%');

    // Navigate back to /quota and switch Codex account -> SiderFooter immediately reflects new active account quota
    fireEvent.click(screen.getByTestId('sider-quota-summary'));
    const codexRegion = within(screen.getByRole('region', { name: 'CODEX' }));
    fireEvent.click(codexRegion.getByRole('button', { name: '切换到 codex-backup@example.test' }));
    await act(async () => {});
    expect(within(screen.getByTestId('sider-quota-summary')).getByTestId('sider-quota-row-codex')).toHaveTextContent(
      '5h 95%'
    );

    // Switching AGY updates both entry points while preserving the old account's own readout.
    const agyRegion = within(screen.getByRole('region', { name: 'ANTIGRAVITY' }));
    fireEvent.click(agyRegion.getByRole('button', { name: '切换到 agy-backup@example.test' }));
    await act(async () => {});
    expect(screen.getByTestId('sider-quota-row-antigravity')).toHaveTextContent('Gemini 5h 56%');
    expect(agyRegion.getByText('56%')).toBeVisible();
    const oldAccount = agyRegion.getByRole('button', { name: '切换到 agy@example.test' });
    expect(oldAccount).toHaveTextContent('89%');
    expect(within(oldAccount).getByText(/^上次读取/)).toHaveAttribute('datetime', '2026-11-30T01:31:00.000Z');
  });

  it('displays stale timestamp, pending-refresh, signed-out, and load-failed states accurately without fake 0%', async () => {
    const edgeSnapshot: QuotaSnapshot = {
      accounts: [
        {
          provider: 'codex',
          serviceName: 'CODEX',
          status: 'stale',
          email: 'codex@example.test',
          fetchedAt: readTime,
          failedAt: readTime + 60_000,
          reason: 'Usage request timed out.',
          windows: [{ key: 'codex_primary', label: '5h', longLabel: '5 hours', usedPercent: 25 }],
        },
        {
          provider: 'antigravity',
          serviceName: 'ANTIGRAVITY',
          status: 'unavailable',
          fetchedAt: readTime,
          reason: 'No supported local account is signed in.',
          windows: [],
        },
        {
          provider: 'claude',
          serviceName: 'CLAUDE CODE',
          status: 'ok',
          email: 'claude@example.test',
          fetchedAt: readTime,
          windows: [
            {
              key: 'five_hour',
              label: '5h',
              longLabel: '5 hours',
              usedPercent: 100,
              expiredPendingRefresh: true,
              resetsAt: '2026-11-30T05:00:00Z',
            },
          ],
        },
      ],
      history: {},
      updatedAt: readTime,
    };

    quotaMock.get.invoke.mockResolvedValue(edgeSnapshot);

    render(
      <I18nextProvider i18n={i18n}>
        <QuotaStateProvider>
          <SiderFooter
            isMobile={false}
            isSettings={false}
            collapsed={false}
            theme='light'
            siderTooltipProps={getSiderTooltipProps(false)}
            onSettingsClick={() => {}}
            onThemeToggle={() => {}}
            onQuotaClick={() => {}}
            isQuotaActive={false}
          />
        </QuotaStateProvider>
      </I18nextProvider>
    );

    await waitFor(() => {
      expect(screen.getByTestId('sider-quota-row-codex')).toHaveTextContent('5h 75%');
    });
    const codexRow = screen.getByTestId('sider-quota-row-codex');
    expect(codexRow).toHaveTextContent(/上次/);

    const agyRow = screen.getByTestId('sider-quota-row-antigravity');
    expect(agyRow).toHaveTextContent('未登录');
    expect(agyRow).not.toHaveTextContent('0%');

    const claudeRow = screen.getByTestId('sider-quota-row-claude');
    expect(claudeRow).toHaveTextContent('5h 待刷新');
    expect(claudeRow).not.toHaveTextContent('0%');
  });

  it('shows load-failed instead of 0% when initial quota fetch rejects without cached snapshot', async () => {
    quotaMock.get.invoke.mockRejectedValue(new Error('network error'));

    render(
      <I18nextProvider i18n={i18n}>
        <QuotaStateProvider>
          <SiderFooter
            isMobile={false}
            isSettings={false}
            collapsed={false}
            theme='light'
            siderTooltipProps={getSiderTooltipProps(false)}
            onSettingsClick={() => {}}
            onThemeToggle={() => {}}
            onQuotaClick={() => {}}
            isQuotaActive={false}
          />
        </QuotaStateProvider>
      </I18nextProvider>
    );

    await waitFor(() => {
      expect(screen.getByTestId('sider-quota-row-codex')).toHaveTextContent('读取失败');
    });
    expect(screen.getByTestId('sider-quota-row-antigravity')).toHaveTextContent('读取失败');
    expect(screen.getByTestId('sider-quota-row-claude')).toHaveTextContent('读取失败');
    expect(screen.queryByText('0%')).toBeNull();
  });

  it.each([
    ['SIGNED_OUT', '未登录', '本机未登录受支持的账号。'],
    ['AGY CLI not found', '读取失败', 'AGY CLI not found'],
  ])('shows unavailable AGY state %s in the expanded row and keeps /usage on hover', async (reason, state, detail) => {
    quotaMock.get.invoke.mockResolvedValue({
      ...richSnapshot,
      accounts: richSnapshot.accounts.map((account) =>
        account.provider === 'antigravity'
          ? { ...account, status: 'unavailable', email: undefined, failedAt: readTime, reason }
          : account
      ),
    });

    render(
      <I18nextProvider i18n={i18n}>
        <QuotaStateProvider>
          <TestSider />
        </QuotaStateProvider>
      </I18nextProvider>,
      { wrapper: MemoryRouter }
    );

    const agyRow = screen.getByTestId('sider-quota-row-antigravity');
    await waitFor(() => expect(agyRow).toHaveTextContent(state));
    fireEvent.mouseEnter(screen.getByTestId('sider-quota-summary'));
    const agyHover = await screen.findByTestId('sider-quota-tooltip-detail-antigravity');
    expect(agyHover).toHaveTextContent(detail);
    expect(agyHover).toHaveTextContent('请在 Antigravity CLI 中运行 /usage 查看实时额度。');
  });

  it('renders a compact icon in collapsed state with full 3-provider summary in hover Tooltip and navigates on click', async () => {
    quotaMock.get.invoke.mockResolvedValue(richSnapshot);
    const onQuotaClick = vi.fn();

    render(
      <I18nextProvider i18n={i18n}>
        <QuotaStateProvider>
          <SiderFooter
            isMobile={false}
            isSettings={false}
            collapsed={true}
            theme='light'
            siderTooltipProps={getSiderTooltipProps(true)}
            onSettingsClick={() => {}}
            onThemeToggle={() => {}}
            onQuotaClick={onQuotaClick}
            isQuotaActive={false}
          />
        </QuotaStateProvider>
      </I18nextProvider>
    );

    const trigger = screen.getByTestId('sider-quota-summary');
    expect(trigger.tagName).toBe('BUTTON');
    expect(trigger.className).toContain('arco-btn');
    expect(trigger).toHaveAttribute('aria-label', '额度');
    // Inline expanded rows are not rendered in collapsed mode
    expect(screen.queryByTestId('sider-quota-row-codex')).toBeNull();

    // Hovering opens the Arco Tooltip with full 3-provider summary including AGY /usage guidance
    fireEvent.mouseEnter(trigger);
    const tooltip = await screen.findByTestId('sider-quota-tooltip-content');
    await waitFor(() => {
      expect(within(tooltip).getByTestId('sider-quota-tooltip-row-codex')).toHaveTextContent('5h 82% · 7d 40%');
    });
    const agyTooltipRow = within(tooltip).getByTestId('sider-quota-tooltip-row-antigravity');
    expect(agyTooltipRow).toHaveTextContent('在 AGY 中查看');
    expect(agyTooltipRow).toHaveTextContent('/usage');
    expect(within(tooltip).getByTestId('sider-quota-tooltip-detail-antigravity')).toHaveTextContent('/usage');
    expect(within(tooltip).getByTestId('sider-quota-tooltip-row-claude')).toHaveTextContent('5h 65%');

    // Clicking still navigates to /quota
    fireEvent.click(trigger);
    expect(onQuotaClick).toHaveBeenCalledTimes(1);
  });

  it('shows stale AGY windows and guidance in the floating summary outside the 0px desktop sider', async () => {
    const staleAgy = {
      ...richSnapshot.accounts.find((account) => account.provider === 'antigravity')!,
      status: 'stale',
      windows: agyWindows,
      failedAt: readTime + 60_000,
      reason: 'AGY /usage timed out.',
      source: 'Antigravity CLI · agy -p /usage',
    };
    quotaMock.get.invoke.mockResolvedValue({
      ...richSnapshot,
      accounts: richSnapshot.accounts.map((account) => (account.provider === 'antigravity' ? staleAgy : account)),
    });

    const { container } = render(
      <I18nextProvider i18n={i18n}>
        <MemoryRouter initialEntries={['/conversation/conv-1']}>
          <Routes>
            <Route element={<Layout sider={<TestSider />} />}>
              <Route path='/conversation/:id' element={<div data-testid='chat-page'>Chat</div>} />
              <Route path='/quota' element={<QuotaPage />} />
              <Route path='/settings/agent' element={<div data-testid='settings-page'>Settings</div>} />
            </Route>
          </Routes>
        </MemoryRouter>
      </I18nextProvider>
    );

    await waitFor(() => {
      expect(screen.getByTestId('sider-quota-row-codex')).toHaveTextContent('5h 82% · 7d 40%');
    });
    const expandedAgy = screen.getByTestId('sider-quota-row-antigravity');
    expect(expandedAgy).toHaveTextContent('Gemini 5h 97% · Claude 7d 0% · Gemini 7d —');
    expect(expandedAgy).toHaveTextContent('上次');
    expect(screen.queryByTestId('layout-collapsed-quota-dock')).toBeNull();

    // Collapse the real desktop Layout.Sider (collapsedWidth={0})
    fireEvent.click(screen.getByText('toggle-sider'));

    const siderEl = container.querySelector('.layout-sider') as HTMLElement | null;
    expect(siderEl).not.toBeNull();
    expect(siderEl).toHaveClass('collapsed');
    expect(siderEl?.style.width).toBe('0px');

    // Compact collapsed entry is mounted in the outer bottom-left dock outside the 0px sider
    const dock = screen.getByTestId('layout-collapsed-quota-dock');
    expect(siderEl!.contains(dock)).toBe(false);

    // Exactly one quota trigger exists in the DOM (no duplicate hidden trigger inside 0px Sider)
    const trigger = screen.getByTestId('sider-quota-summary');
    expect(dock.contains(trigger)).toBe(true);
    expect(siderEl!.contains(trigger)).toBe(false);
    expect(trigger.tagName).toBe('BUTTON');
    expect(trigger.className).toContain('arco-btn');
    expect(trigger).toHaveAttribute('aria-label', '额度');

    // Hovering opens Tooltip mounted outside the 0px sider with full 3-provider summary + AGY /usage command guidance
    fireEvent.mouseEnter(trigger);
    const tooltip = await screen.findByTestId('sider-quota-tooltip-content');
    expect(siderEl!.contains(tooltip)).toBe(false);
    expect(within(tooltip).getByTestId('sider-quota-tooltip-row-codex')).toHaveTextContent('5h 82% · 7d 40%');
    const agyHover = within(tooltip).getByTestId('sider-quota-tooltip-row-antigravity');
    expect(agyHover).toHaveTextContent(/Gemini Models · Five Hour Limit Remaining.*剩余 97%.*重置于/);
    expect(agyHover).toHaveTextContent(/Claude Models · Weekly Limit Remaining.*剩余 0%/);
    expect(agyHover).toHaveTextContent('上次读取');
    expect(agyHover).toHaveTextContent('AGY /usage timed out.');
    expect(agyHover).toHaveTextContent('请在 Antigravity CLI 中运行 /usage 查看实时额度。');
    expect(within(tooltip).getByTestId('sider-quota-tooltip-row-claude')).toHaveTextContent('5h 65%');

    // Clicking navigates to /quota
    fireEvent.click(trigger);
    expect(await screen.findByRole('heading', { name: '额度' })).toBeVisible();
    expect(screen.getByTestId('sider-quota-summary')).toHaveAttribute('aria-current', 'page');

    // Navigating to /settings/* hides the collapsed floating quota dock
    fireEvent.click(screen.getByText('go-settings'));
    expect(screen.getByTestId('settings-page')).toBeVisible();
    expect(screen.queryByTestId('layout-collapsed-quota-dock')).toBeNull();
  });
});
