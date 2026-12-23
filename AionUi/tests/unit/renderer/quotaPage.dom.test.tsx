/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React from 'react';
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { createInstance } from 'i18next';
import { I18nextProvider } from 'react-i18next';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { BackendHttpError } from '@/common/adapter/httpBridge';
import type { QuotaAccount, QuotaSnapshot } from '@/common/types/quota';
import QuotaPage from '@renderer/pages/quota';
import common from '@renderer/services/i18n/locales/en-US/common.json';
import zhCommon from '@renderer/services/i18n/locales/zh-CN/common.json';

const quota = vi.hoisted(() => ({
  get: { invoke: vi.fn() },
  refresh: { invoke: vi.fn() },
  switchAccount: { invoke: vi.fn() },
  removeAccount: { invoke: vi.fn() },
}));
vi.mock('@/common/adapter/ipcBridge', () => ({ quota }));
vi.mock('@icon-park/react', async () => {
  const ReactModule = await vi.importActual<typeof import('react')>('react');
  const icon = (name: string) =>
    function MockIcon(props: Record<string, unknown>) {
      return ReactModule.createElement('span', { ...props, 'data-mock-icon': name });
    };
  return {
    Refresh: icon('Refresh'),
    CloseSmall: icon('CloseSmall'),
    Delete: icon('Delete'),
    Switch: icon('Switch'),
  };
});

const readTime = Date.parse('2026-11-30T01:30:00Z');
const failedTime = readTime + 60_000;
const agyAccount: QuotaAccount = {
  provider: 'antigravity',
  serviceName: 'ANTIGRAVITY',
  status: 'ok',
  email: 'agy@example.test',
  fetchedAt: readTime,
  source: 'Antigravity CLI · agy -p /usage',
  windows: [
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
  ],
};
const latest: QuotaSnapshot = {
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
          usedPercent: 0,
          windowSeconds: 18_000,
          resetsAt: '2026-11-30T04:00:00Z',
        },
      ],
    },
    {
      provider: 'codex',
      serviceName: 'CODEX',
      status: 'stale',
      fetchedAt: readTime,
      failedAt: failedTime,
      email: 'codex@example.test',
      plan: 'Pro',
      reason: 'Temporary outage',
      windows: [
        { key: 'codex_primary', label: '5h', longLabel: '5 hours', usedPercent: 25 },
        { key: 'codex_secondary', label: '7d', longLabel: '7 days', usedPercent: 80 },
      ],
      extras: { resetCardsAvailable: 2, resetCardsApplicable: 0 },
    },
    {
      provider: 'antigravity',
      serviceName: 'ANTIGRAVITY',
      status: 'unavailable',
      fetchedAt: readTime,
      reason: 'Not signed in',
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
  vi.spyOn(Date, 'now').mockReturnValue(readTime + 30 * 60_000);
  await i18n.init({
    lng: 'en-US',
    resources: { 'en-US': { translation: { common } }, 'zh-CN': { translation: { common: zhCommon } } },
    interpolation: { escapeValue: false },
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

function renderPage() {
  return render(
    <I18nextProvider i18n={i18n}>
      <QuotaPage />
    </I18nextProvider>
  );
}

describe('quota page', () => {
  it('keeps the last AGY reading and refresh failure visible beside official guidance', async () => {
    quota.get.invoke.mockResolvedValue({
      accounts: [
        {
          ...agyAccount,
          status: 'stale',
          windows: [
            agyAccount.windows[0],
            { ...agyAccount.windows[1], expiredPendingRefresh: true },
            agyAccount.windows[2],
          ],
          failedAt: failedTime,
          reason: 'AGY /usage timed out',
          warningCode: 'AGY_OFFICIAL_USAGE_ONLY',
        },
      ],
      history: {},
      updatedAt: failedTime,
    });
    renderPage();

    const agy = within(await screen.findByRole('region', { name: 'ANTIGRAVITY' }));
    expect(agy.getByText('97%')).toBeVisible();
    expect(agy.getByLabelText(/Claude Models · Weekly Limit Remaining · 7 days.*pending refresh/i)).toHaveTextContent(
      '—'
    );
    expect(agy.getByText(/^Last read /)).toHaveAttribute('datetime', '2026-11-30T01:30:00.000Z');
    expect(agy.getByText(/^Refresh failed /)).toHaveAttribute('datetime', '2026-11-30T01:31:00.000Z');
    expect(agy.getByText('AGY /usage timed out')).toBeVisible();
    expect(agy.getByRole('link', { name: 'Official /usage documentation' })).toBeVisible();
  });

  it.each([undefined, null])(
    'shows each AGY model window and its own pace reference with a missing reading (%s)',
    async (usedPercent) => {
      quota.get.invoke.mockResolvedValue({
        accounts: [
          { ...agyAccount, windows: [...agyAccount.windows.slice(0, 2), { ...agyAccount.windows[2], usedPercent }] },
        ],
        history: {},
        updatedAt: readTime,
      });
      renderPage();

      const agy = within(await screen.findByRole('region', { name: 'ANTIGRAVITY' }));
      expect(agy.getByLabelText(/Gemini Models · Five Hour Limit Remaining · 5 hours · 97% left/)).toBeVisible();
      expect(agy.getByLabelText(/Claude Models · Weekly Limit Remaining · 7 days · 0% left/)).toBeVisible();
      expect(agy.getByLabelText(/No reading for Gemini Models · Weekly Limit Remaining · 7 days/)).toHaveTextContent(
        '—'
      );

      for (const windowName of ['Gemini Models · Five Hour', 'Claude Models · Weekly', 'Gemini Models · Weekly']) {
        const chart = agy.getByRole('img', { name: new RegExp(windowName) });
        expect(within(chart).getByTestId('quota-pace-line')).toBeInTheDocument();
      }
    }
  );

  it.each([
    ['SIGNED_OUT', '本机未登录受支持的账号。'],
    ['AGY CLI not found', 'AGY CLI not found'],
  ])('displays unavailable AGY reason %s alongside official guidance', async (reason, expectedReason) => {
    await i18n.changeLanguage('zh-CN');
    quota.get.invoke.mockResolvedValue({
      accounts: [
        {
          ...agyAccount,
          status: 'unavailable',
          reason,
          fetchedAt: 0,
          failedAt: failedTime,
          windows: [],
          warningCode: 'AGY_OFFICIAL_USAGE_ONLY',
        },
      ],
      history: {},
      updatedAt: failedTime,
    });
    renderPage();

    const agy = within(await screen.findByRole('region', { name: 'ANTIGRAVITY' }));
    expect(agy.getByText(expectedReason)).toBeVisible();
    expect(agy.getByRole('link', { name: '查看官方 /usage 文档' })).toBeVisible();
    expect(agy.queryByText(/^上次读取/)).toBeNull();
  });

  it('shows the readout for each service and keeps its earlier values visible when a refresh failed', async () => {
    quota.get.invoke.mockResolvedValue(latest);
    renderPage();

    const claude = await screen.findByRole('region', { name: 'CLAUDE CODE' });
    const codex = screen.getByRole('region', { name: 'CODEX' });
    const antigravity = screen.getByRole('region', { name: 'ANTIGRAVITY' });
    expect(within(claude).getByText('100%')).toBeVisible();
    expect(within(codex).getByText('75%')).toBeVisible();
    expect(within(codex).getByText('20%')).toBeVisible();
    expect(within(codex).getByText(/temporary outage/i)).toBeVisible();
    expect(within(codex).getByText(/available reset cards \(2\)/i)).toBeVisible();
    expect(within(antigravity).getByText(/not signed in/i)).toBeVisible();
    expect(within(antigravity).queryByText('100%')).toBeNull();
    expect(quota.refresh.invoke).not.toHaveBeenCalled();
  });

  it('shows read and failure timestamps separately and suppresses a trend for stale readings', async () => {
    quota.get.invoke.mockResolvedValue(latest);
    renderPage();

    const codex = await screen.findByRole('region', { name: 'CODEX' });
    expect(within(codex).getByText(/last read/i)).toHaveAttribute('datetime', '2026-11-30T01:30:00.000Z');
    expect(within(codex).getByText(/refresh failed/i)).toHaveAttribute('datetime', '2026-11-30T01:31:00.000Z');
    expect(within(codex).queryByRole('img')).toBeNull();
    expect(screen.getByRole('img', { name: /usage trend for 5 hours/i })).toBeVisible();
    expect(screen.getByText(/^resets/i)).toHaveAttribute('datetime', '2026-11-30T04:00:00.000Z');
  });

  it.each([
    {
      reason: 'Usage endpoint returned HTTP 429.',
      source: 'Local Codex session snapshot (account unverified)',
      expectedReason: '额度接口返回 HTTP 429。',
      expectedSource: 'Codex 本地会话快照（账号未经核实）',
    },
    {
      reason: 'No supported local account is signed in.',
      source: 'Codex · wham/usage',
      expectedReason: '本机未登录受支持的账号。',
      expectedSource: 'Codex · wham/usage 接口',
    },
    {
      reason: 'Future reason D-42',
      source: 'Future source v2',
      expectedReason: 'Future reason D-42',
      expectedSource: 'Future source v2',
    },
  ])(
    'renders the previous reading and the Chinese diagnostic for $reason',
    async ({ reason, source, expectedReason, expectedSource }) => {
      await i18n.changeLanguage('zh-CN');
      quota.get.invoke.mockResolvedValue({
        ...latest,
        accounts: latest.accounts.map((account) =>
          account.provider === 'codex' ? { ...account, reason, source } : account
        ),
      });
      renderPage();

      const card = within(await screen.findByRole('region', { name: 'CODEX' }));
      expect(card.getByText('上次读数')).toBeVisible();
      expect(card.getByText('75%')).toBeVisible();
      expect(card.getByText(/^刷新失败于/)).toHaveAttribute('datetime', '2026-11-30T01:31:00.000Z');
      expect(card.getByText(expectedReason)).toBeVisible();
      expect(card.getByText(`数据来源 · ${expectedSource}`)).toBeVisible();
    }
  );

  it('does not turn a missing used percentage into 100 percent remaining', async () => {
    quota.get.invoke.mockResolvedValue({
      ...latest,
      accounts: [{ ...latest.accounts[0], windows: [{ ...latest.accounts[0].windows[0], usedPercent: undefined }] }],
    });
    renderPage();

    const claude = await screen.findByRole('region', { name: 'CLAUDE CODE' });
    expect(within(claude).getByLabelText('No reading for 5 hours')).toBeVisible();
    expect(within(claude).queryByText('100%')).toBeNull();
  });

  it('refreshes explicitly and shows the new response', async () => {
    quota.get.invoke.mockResolvedValue(latest);
    quota.refresh.invoke.mockResolvedValue({
      ...latest,
      accounts: [{ ...latest.accounts[0], windows: [{ ...latest.accounts[0].windows[0], usedPercent: 5 }] }],
    });
    renderPage();

    fireEvent.click(await screen.findByRole('button', { name: 'Refresh' }));

    expect(await screen.findByText('95%')).toBeVisible();
    expect(quota.refresh.invoke).toHaveBeenCalledTimes(1);
    expect(quota.get.invoke).toHaveBeenCalledTimes(1);
  });

  it('shows the previous readings if the refresh IPC rejects', async () => {
    quota.get.invoke.mockResolvedValue(latest);
    quota.refresh.invoke.mockRejectedValue(new Error('disconnected'));
    renderPage();

    fireEvent.click(await screen.findByRole('button', { name: 'Refresh' }));

    expect(await screen.findByText(/showing the previous readings/i)).toBeVisible();
    expect(screen.getByText('75%')).toBeVisible();
  });

  it('turns on real auto-refresh from the selector and stops on leaving the page', async () => {
    vi.useFakeTimers();
    vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible');
    quota.get.invoke.mockResolvedValue(latest);
    quota.refresh.invoke.mockResolvedValue({
      ...latest,
      accounts: [{ ...latest.accounts[0], windows: [{ ...latest.accounts[0].windows[0], usedPercent: 10 }] }],
    });
    const { unmount } = renderPage();
    await act(async () => {});

    const interval = screen.getByRole('combobox', { name: 'Auto-refresh' });
    expect(interval).toHaveTextContent('Off');
    fireEvent.click(interval);
    fireEvent.click(screen.getByRole('option', { name: 'Every 1 min' }));
    await act(async () => vi.advanceTimersByTimeAsync(59_999));
    expect(quota.refresh.invoke).not.toHaveBeenCalled();
    await act(async () => vi.advanceTimersByTimeAsync(1));
    expect(screen.getByText('90%')).toBeVisible();

    unmount();
    await act(async () => vi.advanceTimersByTimeAsync(180_000));
    expect(quota.refresh.invoke).toHaveBeenCalledTimes(1);
  });

  it('shows pending-refresh status and read time instead of 0% when a window is past its reset time or marked expiredPendingRefresh', async () => {
    await i18n.changeLanguage('zh-CN');
    quota.get.invoke.mockResolvedValue({
      ...latest,
      accounts: [
        {
          provider: 'codex',
          serviceName: 'CODEX',
          status: 'ok',
          email: 'co***x@example.test',
          fetchedAt: readTime,
          windows: [
            {
              key: 'codex_primary',
              label: '5h',
              longLabel: '5 hours',
              usedPercent: 100,
              windowSeconds: 18_000,
              resetsAt: '2026-11-30T01:45:00Z', // <= mocked Date.now() (02:00Z)
            },
          ],
        },
        {
          provider: 'claude',
          serviceName: 'CLAUDE CODE',
          status: 'stale',
          email: 'cl***e@example.test',
          fetchedAt: readTime,
          windows: [
            {
              key: 'five_hour',
              label: '5h',
              longLabel: '5 hours',
              usedPercent: 98,
              expiredPendingRefresh: true,
              resetsAt: '2026-11-30T05:00:00Z',
            },
          ],
        },
      ],
    });

    renderPage();

    const codex = within(await screen.findByRole('region', { name: 'CODEX' }));
    expect(codex.getByText('已过重置点 · 待刷新')).toBeVisible();
    expect(codex.getByText(/^上次读取/)).toHaveAttribute('datetime', '2026-11-30T01:30:00.000Z');
    expect(codex.queryByText('0%')).toBeNull();
    expect(codex.queryByText('100%')).toBeNull();
    expect(codex.queryByRole('img')).toBeNull();

    const claude = within(screen.getByRole('region', { name: 'CLAUDE CODE' }));
    expect(claude.getByText('已过重置点 · 待刷新')).toBeVisible();
    expect(claude.queryByText('2%')).toBeNull();
    expect(claude.queryByText('0%')).toBeNull();
  });

  it('renders windowSeconds pace reference line, plan badge, unlimited Codex credits, Claude extra_usage, and retrieveUserQuotaSummary source', async () => {
    await i18n.changeLanguage('zh-CN');
    quota.get.invoke.mockResolvedValue({
      accounts: [
        {
          provider: 'antigravity',
          serviceName: 'ANTIGRAVITY',
          status: 'ok',
          email: 'ag***y@gmail.com',
          plan: 'Google AI Pro',
          source: 'Antigravity · retrieveUserQuotaSummary',
          fetchedAt: readTime,
          windows: [
            {
              key: 'ag_pool_gemini_5h',
              label: 'Gemini 5h',
              longLabel: 'Gemini Models',
              usedPercent: 40,
              windowSeconds: 18_000,
              resetsAt: '2026-11-30T04:30:00Z',
            },
          ],
        },
        {
          provider: 'codex',
          serviceName: 'CODEX',
          status: 'ok',
          email: 'co***x@openai.com',
          plan: 'Enterprise',
          fetchedAt: readTime,
          windows: [
            {
              key: 'codex_primary',
              label: '5h',
              longLabel: '5 hours',
              usedPercent: 10,
              windowSeconds: 18_000,
              resetsAt: '2026-11-30T04:00:00Z',
            },
          ],
          extras: { creditsUnlimited: true },
        },
        {
          provider: 'claude',
          serviceName: 'CLAUDE CODE',
          status: 'ok',
          email: 'cl***e@anthropic.com',
          plan: 'Max',
          fetchedAt: readTime,
          windows: [
            {
              key: 'five_hour',
              label: '5h',
              longLabel: '5 hours',
              usedPercent: 30,
              windowSeconds: 18_000,
              resetsAt: '2026-11-30T04:00:00Z',
            },
          ],
          extras: {
            extraUsage: {
              enabled: true,
              used: 12.5,
              limit: 50,
              currency: 'USD',
            },
          },
        },
      ],
      history: {},
      updatedAt: readTime,
    });

    renderPage();

    const agy = within(await screen.findByRole('region', { name: 'ANTIGRAVITY' }));
    expect(agy.getByText('Google AI Pro')).toBeVisible();
    expect(agy.getByText('60%')).toBeVisible();
    expect(agy.getByText('数据来源 · Antigravity · retrieveUserQuotaSummary 接口')).toBeVisible();
    const agyChart = agy.getByRole('img');
    expect(agyChart.querySelector('polyline[stroke-dasharray="2 4"]')).not.toBeNull();

    const codex = within(screen.getByRole('region', { name: 'CODEX' }));
    expect(codex.getByText('积分余额 · 无限制')).toBeVisible();

    const claude = within(screen.getByRole('region', { name: 'CLAUDE CODE' }));
    expect(claude.getByText(/额外用量 · .*12\.50 \/ .*50\.00/)).toBeVisible();
  });

  it('displays saved accounts and switches account in one click on 200 OK', async () => {
    await i18n.changeLanguage('zh-CN');
    const multiAccountSnapshot: QuotaSnapshot = {
      accounts: [
        {
          provider: 'antigravity',
          serviceName: 'ANTIGRAVITY',
          status: 'ok',
          accountKey: 'acc-active',
          email: 'bl***1@gmail.com',
          plan: 'Google AI Pro',
          fetchedAt: readTime,
          windows: [
            {
              key: 'ag_pool_gemini_5h',
              label: 'Gemini 5h',
              longLabel: 'Gemini Models',
              usedPercent: 75,
              windowSeconds: 18_000,
              resetsAt: '2026-11-30T04:30:00Z',
            },
          ],
          savedAccounts: [
            {
              accountKey: 'acc-active',
              provider: 'antigravity',
              displayAccount: 'bl***1@gmail.com',
              plan: 'Google AI Pro',
              isActive: true,
              lastActiveAt: readTime,
              windows: [
                {
                  key: 'ag_pool_gemini_5h',
                  label: 'Gemini 5h',
                  longLabel: 'Gemini Models',
                  usedPercent: 75,
                  resetsAt: '2026-11-30T04:30:00Z',
                },
              ],
            },
            {
              accountKey: 'acc-backup',
              provider: 'antigravity',
              displayAccount: 'bl***2@gmail.com',
              label: '备用号',
              plan: 'Google AI Ultra',
              isActive: false,
              lastActiveAt: readTime - 3_600_000,
              windows: [
                {
                  key: 'ag_pool_gemini_5h',
                  label: 'Gemini 5h',
                  longLabel: 'Gemini Models',
                  usedPercent: 15,
                  resetsAt: '2026-11-30T04:30:00Z',
                },
              ],
            },
          ],
        },
      ],
      history: {},
      updatedAt: readTime,
    };

    const switchedSnapshot: QuotaSnapshot = {
      ...multiAccountSnapshot,
      accounts: [
        {
          ...multiAccountSnapshot.accounts[0],
          accountKey: 'acc-backup',
          email: 'bl***2@gmail.com',
          plan: 'Google AI Ultra',
          windows: [
            {
              key: 'ag_pool_gemini_5h',
              label: 'Gemini 5h',
              longLabel: 'Gemini Models',
              usedPercent: 15,
              windowSeconds: 18_000,
              resetsAt: '2026-11-30T04:30:00Z',
            },
          ],
          savedAccounts: [
            { ...multiAccountSnapshot.accounts[0].savedAccounts![0], isActive: false },
            { ...multiAccountSnapshot.accounts[0].savedAccounts![1], isActive: true },
          ],
        },
      ],
    };

    quota.get.invoke.mockResolvedValue(multiAccountSnapshot);
    quota.switchAccount.invoke.mockResolvedValue(switchedSnapshot);

    renderPage();

    const agy = within(await screen.findByRole('region', { name: 'ANTIGRAVITY' }));
    expect(agy.getByText('当前使用')).toBeVisible();
    expect(agy.queryByRole('button', { name: '移除备用账号 bl***1@gmail.com' })).toBeNull();
    expect(agy.getByText(/备用号/)).toBeVisible();
    expect(agy.getByText('85%')).toBeVisible();

    fireEvent.click(agy.getByRole('button', { name: '切换到 bl***2@gmail.com' }));

    expect(await screen.findByText('已切换到 bl***2@gmail.com，并已回收旧账号空闲会话。')).toBeVisible();
    expect(agy.getByTitle('bl***2@gmail.com')).toBeVisible();
    expect(quota.switchAccount.invoke).toHaveBeenCalledExactlyOnceWith({
      provider: 'antigravity',
      accountKey: 'acc-backup',
    });
  });

  it('opens confirmation modal on 409 ACCOUNT_SWITCH_PRECONDITION and retries with force: true when confirmed', async () => {
    await i18n.changeLanguage('zh-CN');
    const baseSnapshot: QuotaSnapshot = {
      accounts: [
        {
          provider: 'antigravity',
          serviceName: 'ANTIGRAVITY',
          status: 'ok',
          accountKey: 'acc-active',
          email: 'bl***1@gmail.com',
          fetchedAt: readTime,
          windows: [],
          savedAccounts: [
            {
              accountKey: 'acc-active',
              provider: 'antigravity',
              displayAccount: 'bl***1@gmail.com',
              isActive: true,
              lastActiveAt: readTime,
            },
            {
              accountKey: 'acc-backup',
              provider: 'antigravity',
              displayAccount: 'bl***2@gmail.com',
              isActive: false,
              lastActiveAt: readTime - 60_000,
            },
          ],
        },
      ],
      history: {},
      updatedAt: readTime,
    };

    const preconditionError = new BackendHttpError({
      method: 'POST',
      path: '/api/quota/accounts/switch',
      status: 409,
      body: {
        code: 'ACCOUNT_SWITCH_PRECONDITION',
        inFlightConversations: [{ id: 'conv-9', title: '重构前端模块', isTeam: true }],
        externalProcesses: [{ pid: 9527, name: 'Antigravity.exe' }],
      },
    });

    const forcedSnapshot: QuotaSnapshot = {
      ...baseSnapshot,
      accounts: [
        {
          ...baseSnapshot.accounts[0],
          accountKey: 'acc-backup',
          email: 'bl***2@gmail.com',
          savedAccounts: [
            { ...baseSnapshot.accounts[0].savedAccounts![0], isActive: false },
            { ...baseSnapshot.accounts[0].savedAccounts![1], isActive: true },
          ],
        },
      ],
    };

    quota.get.invoke.mockResolvedValue(baseSnapshot);
    quota.switchAccount.invoke
      .mockRejectedValueOnce(preconditionError)
      .mockRejectedValueOnce(preconditionError)
      .mockResolvedValueOnce(forcedSnapshot);

    renderPage();

    const agy = within(await screen.findByRole('region', { name: 'ANTIGRAVITY' }));
    fireEvent.click(agy.getByRole('button', { name: '切换到 bl***2@gmail.com' }));

    const dialog = within(await screen.findByRole('dialog'));
    expect(dialog.getByText('检测到运行中的会话或外部进程')).toBeVisible();
    expect(dialog.getByText('重构前端模块')).toBeVisible();
    expect(dialog.getByText('团队')).toBeVisible();
    expect(dialog.getByText('Antigravity.exe (PID 9527)')).toBeVisible();

    // Cancel should not retry with force
    fireEvent.click(dialog.getByRole('button', { name: '取消' }));
    expect(quota.switchAccount.invoke).toHaveBeenCalledTimes(1);

    // Trigger again and confirm force switch
    fireEvent.click(agy.getByRole('button', { name: '切换到 bl***2@gmail.com' }));
    const secondDialog = within(await screen.findByRole('dialog'));
    fireEvent.click(secondDialog.getByRole('button', { name: '仍然切换' }));

    expect(await screen.findByText('已切换到 bl***2@gmail.com，并已回收旧账号空闲会话。')).toBeVisible();
    expect(agy.getByTitle('bl***2@gmail.com')).toBeVisible();
    expect(quota.switchAccount.invoke).toHaveBeenNthCalledWith(3, {
      provider: 'antigravity',
      accountKey: 'acc-backup',
      force: true,
    });
  });

  it('confirms and removes an inactive saved account from the vault', async () => {
    await i18n.changeLanguage('zh-CN');
    const initialSnapshot: QuotaSnapshot = {
      accounts: [
        {
          provider: 'codex',
          serviceName: 'CODEX',
          status: 'ok',
          accountKey: 'codex-1',
          email: 'co***1@openai.com',
          fetchedAt: readTime,
          windows: [],
          savedAccounts: [
            {
              accountKey: 'codex-1',
              provider: 'codex',
              displayAccount: 'co***1@openai.com',
              isActive: true,
              lastActiveAt: readTime,
            },
            {
              accountKey: 'codex-2',
              provider: 'codex',
              displayAccount: 'co***2@openai.com',
              isActive: false,
              lastActiveAt: readTime - 10_000,
            },
          ],
        },
      ],
      history: {},
      updatedAt: readTime,
    };

    const afterRemoveSnapshot: QuotaSnapshot = {
      ...initialSnapshot,
      accounts: [
        {
          ...initialSnapshot.accounts[0],
          savedAccounts: [initialSnapshot.accounts[0].savedAccounts![0]],
        },
      ],
    };

    quota.get.invoke.mockResolvedValue(initialSnapshot);
    quota.removeAccount.invoke.mockResolvedValue(afterRemoveSnapshot);

    renderPage();

    const codex = within(await screen.findByRole('region', { name: 'CODEX' }));
    fireEvent.click(codex.getByRole('button', { name: '移除备用账号 co***2@openai.com' }));

    const dialog = within(await screen.findByRole('dialog'));
    expect(dialog.getByText('移除已保存账号')).toBeVisible();
    fireEvent.click(dialog.getByRole('button', { name: '删除' }));

    await act(async () => {});
    expect(quota.removeAccount.invoke).toHaveBeenCalledExactlyOnceWith({
      provider: 'codex',
      accountKey: 'codex-2',
    });
    expect(codex.queryByRole('button', { name: '切换到 co***2@openai.com' })).toBeNull();
  });

  it('re-enables manual refresh button when account switch or removal finishes before an in-flight manual refresh', async () => {
    await i18n.changeLanguage('zh-CN');
    const initialSnapshot: QuotaSnapshot = {
      accounts: [
        {
          provider: 'antigravity',
          serviceName: 'ANTIGRAVITY',
          status: 'ok',
          accountKey: 'acc-active',
          email: 'bl***1@gmail.com',
          fetchedAt: readTime,
          windows: [
            {
              key: 'ag_pool_gemini_5h',
              label: 'Gemini 5h',
              longLabel: 'Gemini Models',
              usedPercent: 60,
              windowSeconds: 18_000,
              resetsAt: '2026-11-30T04:30:00Z',
            },
          ],
          savedAccounts: [
            {
              accountKey: 'acc-active',
              provider: 'antigravity',
              displayAccount: 'bl***1@gmail.com',
              isActive: true,
              lastActiveAt: readTime,
            },
            {
              accountKey: 'acc-backup',
              provider: 'antigravity',
              displayAccount: 'bl***2@gmail.com',
              isActive: false,
              lastActiveAt: readTime - 60_000,
            },
            {
              accountKey: 'acc-extra',
              provider: 'antigravity',
              displayAccount: 'bl***3@gmail.com',
              isActive: false,
              lastActiveAt: readTime - 120_000,
            },
          ],
        },
      ],
      history: {},
      updatedAt: readTime,
    };

    const switchedSnapshot: QuotaSnapshot = {
      ...initialSnapshot,
      accounts: [
        {
          ...initialSnapshot.accounts[0],
          accountKey: 'acc-backup',
          email: 'bl***2@gmail.com',
          windows: [{ ...initialSnapshot.accounts[0].windows[0], usedPercent: 10 }],
          savedAccounts: [
            { ...initialSnapshot.accounts[0].savedAccounts![0], isActive: false },
            { ...initialSnapshot.accounts[0].savedAccounts![1], isActive: true },
            initialSnapshot.accounts[0].savedAccounts![2],
          ],
        },
      ],
    };

    const afterRemoveSnapshot: QuotaSnapshot = {
      ...switchedSnapshot,
      accounts: [
        {
          ...switchedSnapshot.accounts[0],
          savedAccounts: switchedSnapshot.accounts[0].savedAccounts!.slice(0, 2),
        },
      ],
    };

    let resolveFirstRefresh!: (value: QuotaSnapshot) => void;
    let resolveSecondRefresh!: (value: QuotaSnapshot) => void;
    quota.get.invoke.mockResolvedValue(initialSnapshot);
    quota.refresh.invoke
      .mockImplementationOnce(
        () =>
          new Promise<QuotaSnapshot>((resolve) => {
            resolveFirstRefresh = resolve;
          })
      )
      .mockImplementationOnce(
        () =>
          new Promise<QuotaSnapshot>((resolve) => {
            resolveSecondRefresh = resolve;
          })
      );
    quota.switchAccount.invoke.mockResolvedValue(switchedSnapshot);
    quota.removeAccount.invoke.mockResolvedValue(afterRemoveSnapshot);

    renderPage();

    const agy = within(await screen.findByRole('region', { name: 'ANTIGRAVITY' }));
    const switchBtn = agy.getByRole('button', { name: '切换到 bl***2@gmail.com' });

    // 1. Start slow manual refresh, then complete account switch first
    fireEvent.click(screen.getByRole('button', { name: '刷新' }));
    expect(screen.getByRole('button', { name: /刷新中/ })).toBeDisabled();

    fireEvent.click(switchBtn);
    expect(await screen.findByText('已切换到 bl***2@gmail.com，并已回收旧账号空闲会话。')).toBeVisible();
    expect(screen.getByRole('button', { name: '刷新' })).toBeEnabled();

    await act(async () => {
      resolveFirstRefresh(initialSnapshot);
    });
    expect(agy.getByTitle('bl***2@gmail.com')).toBeVisible();
    expect(screen.getByRole('button', { name: '刷新' })).toBeEnabled();

    // 2. Start another slow manual refresh, then complete saved-account removal first
    fireEvent.click(screen.getByRole('button', { name: '刷新' }));
    expect(screen.getByRole('button', { name: /刷新中/ })).toBeDisabled();

    fireEvent.click(agy.getByRole('button', { name: '移除备用账号 bl***3@gmail.com' }));
    const dialog = within(await screen.findByRole('dialog'));
    fireEvent.click(dialog.getByRole('button', { name: '删除' }));

    expect(await screen.findByText('已移除备用账号 bl***3@gmail.com。')).toBeVisible();
    expect(screen.getByRole('button', { name: '刷新' })).toBeEnabled();

    await act(async () => {
      resolveSecondRefresh(initialSnapshot);
    });
    expect(agy.queryByRole('button', { name: '切换到 bl***3@gmail.com' })).toBeNull();
    expect(screen.getByRole('button', { name: '刷新' })).toBeEnabled();
    expect(agy.getByRole('button', { name: '切换到 bl***1@gmail.com' })).toHaveClass('arco-btn');
    expect(agy.getByRole('button', { name: '移除备用账号 bl***1@gmail.com' })).toHaveClass('arco-btn');
  });

  it('transitions a 0% window to expired-pending-refresh automatically when staying on the page past resetsAt with auto-refresh off', async () => {
    vi.restoreAllMocks();
    vi.useFakeTimers();
    const openAt = Date.parse('2026-11-30T03:59:50Z');
    vi.setSystemTime(openAt);
    await i18n.changeLanguage('zh-CN');

    quota.get.invoke.mockResolvedValue({
      accounts: [
        {
          provider: 'claude',
          serviceName: 'CLAUDE CODE',
          status: 'ok',
          email: 'cl***e@example.test',
          fetchedAt: readTime,
          windows: [
            {
              key: 'five_hour',
              label: '5h',
              longLabel: '5 hours',
              usedPercent: 100,
              windowSeconds: 18_000,
              resetsAt: '2026-11-30T04:00:00Z',
            },
          ],
        },
      ],
      history: {},
      updatedAt: readTime,
    });

    renderPage();
    await act(async () => {});

    const claude = within(screen.getByRole('region', { name: 'CLAUDE CODE' }));
    expect(claude.getByText('0%')).toBeVisible();
    expect(claude.queryByText('已过重置点 · 待刷新')).toBeNull();
    expect(screen.getByRole('combobox', { name: '自动刷新' })).toHaveTextContent('关闭');

    // Advance past resetsAt (10s + 50ms buffer) without triggering network refresh
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_100);
    });

    expect(claude.getByText('已过重置点 · 待刷新')).toBeVisible();
    expect(claude.queryByText('0%')).toBeNull();
    expect(quota.refresh.invoke).not.toHaveBeenCalled();
  });

  it('renders AGY official /usage guidance without 0% or error styling while keeping account switching and removal', async () => {
    await i18n.changeLanguage('zh-CN');
    const agyOfficialSnapshot: QuotaSnapshot = {
      accounts: [
        {
          provider: 'antigravity',
          serviceName: 'ANTIGRAVITY',
          status: 'ok',
          accountKey: 'agy-1',
          email: 'ag***1@gmail.com',
          plan: 'Google AI Pro',
          warningCode: 'AGY_OFFICIAL_USAGE_ONLY',
          source: 'Antigravity CLI · /usage',
          reason: 'Use /usage in Antigravity CLI to view live quota.',
          fetchedAt: readTime,
          windows: [],
          savedAccounts: [
            {
              accountKey: 'agy-1',
              provider: 'antigravity',
              displayAccount: 'ag***1@gmail.com',
              plan: 'Google AI Pro',
              isActive: true,
              lastActiveAt: readTime,
            },
            {
              accountKey: 'agy-2',
              provider: 'antigravity',
              displayAccount: 'ag***2@gmail.com',
              plan: 'Google AI Ultra',
              isActive: false,
              lastActiveAt: readTime - 60_000,
            },
          ],
        },
      ],
      history: {},
      updatedAt: readTime,
    };

    const switchedSnapshot: QuotaSnapshot = {
      ...agyOfficialSnapshot,
      accounts: [
        {
          ...agyOfficialSnapshot.accounts[0],
          accountKey: 'agy-2',
          email: 'ag***2@gmail.com',
          plan: 'Google AI Ultra',
          windows: [],
          savedAccounts: [
            { ...agyOfficialSnapshot.accounts[0].savedAccounts![0], isActive: false },
            { ...agyOfficialSnapshot.accounts[0].savedAccounts![1], isActive: true },
          ],
        },
      ],
    };

    quota.get.invoke.mockResolvedValue(agyOfficialSnapshot);
    quota.switchAccount.invoke.mockResolvedValue(switchedSnapshot);

    renderPage();

    const agy = within(await screen.findByRole('region', { name: 'ANTIGRAVITY' }));
    expect(agy.getByText('在 AGY 中查看')).toBeVisible();
    expect(agy.getByText('请在 Antigravity CLI 中运行 /usage 查看实时额度。')).toBeVisible();
    const docsLink = agy.getByRole('link', { name: '查看官方 /usage 文档' });
    expect(docsLink).toHaveAttribute('href', 'https://antigravity.google/docs/cli/commands/usage');
    expect(agy.getByTitle('ag***1@gmail.com')).toBeVisible();
    expect(agy.queryByText('0%')).toBeNull();
    expect(agy.queryByText('暂不可得')).toBeNull();
    expect(agy.queryByRole('img')).toBeNull();
    expect(agy.getByRole('button', { name: '移除备用账号 ag***2@gmail.com' })).toBeVisible();

    fireEvent.click(agy.getByRole('button', { name: '切换到 ag***2@gmail.com' }));
    expect(await screen.findByText('已切换到 ag***2@gmail.com，并已回收旧账号空闲会话。')).toBeVisible();
    expect(agy.getByTitle('ag***2@gmail.com')).toBeVisible();
    expect(agy.getByText('在 AGY 中查看')).toBeVisible();
  });
});
