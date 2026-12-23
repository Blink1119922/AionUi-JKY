import fs from 'node:fs';
import path from 'node:path';
import React from 'react';
import '@arco-design/web-react/es/_util/react-19-adapter';
import '@arco-design/web-react/lib/_util/react-19-adapter';
import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Modal } from '@arco-design/web-react';
import { MemoryRouter } from 'react-router-dom';
import type { TChatConversation } from '@/common/config/storage';

const {
  resetContextMock,
  legacyResetMock,
  getContextResetStatusMock,
  retryContextHandoffMock,
  skipContextHandoffMock,
  runtimeViewState,
  eventHandlers,
  makeEventChannel,
  messageSuccessMock,
  messageInfoMock,
  messageWarningMock,
  messageErrorMock,
} = vi.hoisted(() => {
  const handlers: Record<string, Array<(event: unknown) => void>> = {};
  const makeChannel = (name: string) => ({
    on: vi.fn((handler: (event: unknown) => void) => {
      handlers[name] = [...(handlers[name] ?? []), handler];
      return vi.fn();
    }),
  });
  return {
    resetContextMock: vi.fn(),
    legacyResetMock: vi.fn(),
    getContextResetStatusMock: vi.fn(),
    retryContextHandoffMock: vi.fn(),
    skipContextHandoffMock: vi.fn(),
    runtimeViewState: {
      isProcessing: false,
      state: 'idle',
      activeTurnId: null as string | null,
    },
    eventHandlers: handlers,
    makeEventChannel: makeChannel,
    messageSuccessMock: vi.fn(),
    messageInfoMock: vi.fn(),
    messageWarningMock: vi.fn(),
    messageErrorMock: vi.fn(),
  };
});

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: Record<string, unknown>) => {
      if (options && 'sessionId' in options) return `${key}:${String(options.sessionId)}`;
      if (options && 'reason' in options) return `${key}:${String(options.reason)}`;
      return (options?.defaultValue as string | undefined) ?? key;
    },
    i18n: { language: 'zh-CN' },
  }),
}));

vi.mock('@arco-design/web-react', async () => {
  const actual = await vi.importActual<typeof import('@arco-design/web-react')>('@arco-design/web-react');
  return {
    ...actual,
    Message: {
      success: messageSuccessMock,
      info: messageInfoMock,
      warning: messageWarningMock,
      error: messageErrorMock,
      useMessage: () => [null, null],
    },
  };
});

vi.mock('@/common', () => ({
  ipcBridge: {
    conversation: {
      reset: { invoke: (...args: unknown[]) => legacyResetMock(...args) },
      resetContext: { invoke: (...args: unknown[]) => resetContextMock(...args) },
      getContextResetStatus: { invoke: (...args: unknown[]) => getContextResetStatusMock(...args) },
      retryContextHandoff: { invoke: (...args: unknown[]) => retryContextHandoffMock(...args) },
      skipContextHandoff: { invoke: (...args: unknown[]) => skipContextHandoffMock(...args) },
      activeLease: { invoke: vi.fn(async () => undefined) },
      turnCompleted: makeEventChannel('turnCompleted'),
      listChanged: makeEventChannel('listChanged'),
    },
    realtime: { reconnected: makeEventChannel('reconnected') },
  },
}));

vi.mock('@/renderer/hooks/context/LayoutContext', () => ({ useLayoutContext: () => ({ isMobile: false }) }));
vi.mock('@/renderer/hooks/agent/usePresetAssistantInfo', () => ({
  usePresetAssistantInfo: () => ({ info: undefined, isLoading: false }),
}));
vi.mock('@/renderer/hooks/agent/useAcpConfigOptions', () => ({
  classifyConfigSetError: () => 'unknown',
  revalidateAcpConfigOptions: vi.fn(async () => undefined),
  useAcpConfigOptions: () => ({
    thoughtLevel: undefined,
    setStatus: 'idle',
    setConfigOption: vi.fn(),
  }),
}));
vi.mock('@/renderer/pages/conversation/runtime/useConversationRuntimeView', () => ({
  useConversationRuntimeView: () => ({
    view: {},
    hydrated: true,
    state: runtimeViewState.state,
    isProcessing: runtimeViewState.isProcessing,
    canSendMessage: !runtimeViewState.isProcessing,
    activeTurnId: runtimeViewState.activeTurnId,
    supportsMidturnDelivery: false,
    markSendStarted: vi.fn(),
    markSendAccepted: vi.fn(),
    markSendFailed: vi.fn(),
    markStopRequested: vi.fn(),
    markStopAcknowledged: vi.fn(),
    markRestartStarted: vi.fn(),
    markRestartSucceeded: vi.fn(),
    markRestartFailed: vi.fn(),
    resetLocalGate: vi.fn(),
  }),
}));
vi.mock('@/renderer/pages/conversation/hooks/useActiveLease', () => ({
  useActiveLease: () => undefined,
}));
vi.mock('@/renderer/pages/cron', () => ({
  CronJobManager: () => <div data-testid='mock-cron' />,
}));
vi.mock('@/renderer/components/agent/AcpModelSelector', () => ({
  __esModule: true,
  default: () => <div data-testid='mock-acp-model-selector' />,
}));
vi.mock('@/renderer/components/agent/AcpRuntimeRestartButton', () => ({
  __esModule: true,
  default: () => <div data-testid='mock-acp-restart-btn' />,
}));
vi.mock('@/renderer/pages/conversation/platforms/acp/AcpChat', () => ({
  __esModule: true,
  default: ({ conversation_id }: { conversation_id: string }) => <div data-testid={`acp-chat-${conversation_id}`} />,
}));
vi.mock('@/renderer/pages/conversation/platforms/aionrs/AionrsChat', () => ({
  __esModule: true,
  default: ({ conversation_id }: { conversation_id: string }) => <div data-testid={`aionrs-chat-${conversation_id}`} />,
}));
vi.mock('@/renderer/pages/conversation/platforms/aionrs/AionrsModelSelector', () => ({
  __esModule: true,
  default: () => <div data-testid='mock-aionrs-model-selector' />,
}));
vi.mock('@/renderer/pages/conversation/platforms/aionrs/useAionrsModelSelection', () => ({
  useAionrsModelSelection: () => ({}),
}));
vi.mock('@/renderer/pages/conversation/platforms/gemini/GoogleModelSelector', () => ({
  __esModule: true,
  default: () => <div data-testid='mock-google-model-selector' />,
}));
vi.mock('@/renderer/pages/conversation/platforms/legacy/LegacyReadOnlyConversation', () => ({
  __esModule: true,
  default: () => <div data-testid='mock-legacy-readonly' />,
}));
vi.mock('@/renderer/pages/conversation/components/SingleChatEmptyState', () => ({
  __esModule: true,
  default: () => <div data-testid='mock-single-empty-state' />,
}));
vi.mock('@/renderer/pages/conversation/components/ChatSlider.tsx', () => ({
  __esModule: true,
  default: () => <div data-testid='mock-chat-slider' />,
}));
vi.mock('@/renderer/pages/conversation/components/ChatLayout', () => ({
  __esModule: true,
  default: ({ headerExtra, children }: { headerExtra?: React.ReactNode; children: React.ReactNode }) => (
    <div>
      <div data-testid='single-chat-header-extra'>{headerExtra}</div>
      <div data-testid='single-chat-body'>{children}</div>
    </div>
  ),
}));

import ChatConversation, {
  isStandaloneAntigravityConversation,
} from '@/renderer/pages/conversation/components/ChatConversation';
import { BackendHttpError } from '@/common/adapter/httpBridge';
import { revalidateAcpConfigOptions } from '@/renderer/hooks/agent/useAcpConfigOptions';

function makeConversation(overrides: Partial<TChatConversation> & { id: string }): TChatConversation {
  return {
    created_at: 1,
    modified_at: 1,
    name: overrides.id,
    type: 'antigravity',
    extra: { backend: 'antigravity', workspace: 'L:/workspace/single' },
    ...overrides,
  } as TChatConversation;
}

function extractPlaceholders(text: string): string[] {
  return Array.from(text.matchAll(/\{\{(\w+)\}\}/g))
    .map((m) => m[1] ?? '')
    .toSorted();
}

function flattenStrings(obj: Record<string, unknown>, prefix = ''): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(obj)) {
    const nextKey = prefix ? `${prefix}.${k}` : k;
    if (v && typeof v === 'object' && !Array.isArray(v)) {
      Object.assign(out, flattenStrings(v as Record<string, unknown>, nextKey));
    } else if (typeof v === 'string') {
      out[nextKey] = v;
    }
  }
  return out;
}

describe('Single-chat Antigravity context reset & 13-locale completeness (Ticket 14)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    resetContextMock.mockReset();
    legacyResetMock.mockReset();
    getContextResetStatusMock.mockReset().mockResolvedValue(null);
    retryContextHandoffMock.mockReset();
    skipContextHandoffMock.mockReset();
    runtimeViewState.isProcessing = false;
    runtimeViewState.state = 'idle';
    runtimeViewState.activeTurnId = null;
    for (const key of Object.keys(eventHandlers)) delete eventHandlers[key];
  });

  afterEach(() => {
    Modal.destroyAll();
  });

  it('shows cold-state context-reset button ONLY for standalone Antigravity single chats', async () => {
    // 1. Standalone type='antigravity' in cold state -> visible and enabled
    const { rerender } = render(
      <MemoryRouter>
        <ChatConversation conversation={makeConversation({ id: 'conv-agy-cold' })} />
      </MemoryRouter>
    );
    const agyBtn = await screen.findByTestId('conversation-context-reset-conv-agy-cold');
    expect(agyBtn).not.toBeDisabled();

    // 2. Standalone type='acp' with backend='antigravity' -> visible and enabled
    rerender(
      <MemoryRouter>
        <ChatConversation
          conversation={makeConversation({
            id: 'conv-acp-agy',
            type: 'acp',
            extra: { backend: 'antigravity' },
          })}
        />
      </MemoryRouter>
    );
    expect(await screen.findByTestId('conversation-context-reset-conv-acp-agy')).not.toBeDisabled();

    // 3. Non-AGY single chats (claude, codex) -> hidden
    for (const otherBackend of ['claude', 'codex'] as const) {
      rerender(
        <MemoryRouter>
          <ChatConversation
            conversation={makeConversation({
              id: `conv-${otherBackend}`,
              type: 'acp',
              extra: { backend: otherBackend },
            })}
          />
        </MemoryRouter>
      );
      expect(screen.queryByTestId(`conversation-context-reset-conv-${otherBackend}`)).not.toBeInTheDocument();
    }

    // 4. Team-owned AGY sub-conversation -> hidden
    const teamOwnedConv = makeConversation({
      id: 'conv-team-sub',
      extra: { backend: 'antigravity', team_id: 'team-1' } as TChatConversation['extra'],
    });
    expect(isStandaloneAntigravityConversation(teamOwnedConv, 'antigravity')).toBe(false);
    rerender(
      <MemoryRouter>
        <ChatConversation conversation={teamOwnedConv} />
      </MemoryRouter>
    );
    expect(screen.queryByTestId('conversation-context-reset-conv-team-sub')).not.toBeInTheDocument();
  });

  it('disables single-chat reset button while a turn is processing', async () => {
    runtimeViewState.isProcessing = true;
    runtimeViewState.state = 'running';

    render(
      <MemoryRouter>
        <ChatConversation conversation={makeConversation({ id: 'conv-busy' })} />
      </MemoryRouter>
    );

    const busyBtn = await screen.findByTestId('conversation-context-reset-conv-busy');
    expect(busyBtn).toBeDisabled();
  });

  it('executes in-place resetContext (isolated from legacy /reset), reconciles turnCompleted/reconnected, and retries handoff', async () => {
    const user = userEvent.setup();
    resetContextMock.mockResolvedValueOnce({
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_single_new_77',
      handoff_state: 'dispatched',
      handoff_path: '.scratch/handoff.md',
      boot_generation: 5,
      state_version: 1,
    });

    render(
      <MemoryRouter>
        <ChatConversation conversation={makeConversation({ id: 'conv-agy-live' })} />
      </MemoryRouter>
    );

    await user.click(await screen.findByTestId('conversation-context-reset-conv-agy-live'));
    const handoffInput = await screen.findByTestId('context-reset-handoff-input');
    await user.type(handoffInput, '.scratch/handoff.md');
    await user.click(screen.getByRole('button', { name: 'agent.contextReset.confirmOk' }));

    await waitFor(() => {
      expect(resetContextMock).toHaveBeenCalledWith({
        id: 'conv-agy-live',
        handoff_path: '.scratch/handoff.md',
        idempotency_key: expect.stringMatching(/^ctxreset-/),
      });
    });
    expect(legacyResetMock).not.toHaveBeenCalled();

    expect(
      await screen.findByTestId('conversation-context-reset-banner-conv-agy-live-binding-bound')
    ).toHaveTextContent('agent.contextReset.status.boundWithId:ses_single_new_77');
    expect(
      screen.getByTestId('conversation-context-reset-banner-conv-agy-live-handoff-dispatched')
    ).toBeInTheDocument();

    // First turn completes -> status refreshes to version_read (v2)
    getContextResetStatusMock.mockResolvedValueOnce({
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_single_new_77',
      handoff_state: 'version_read',
      handoff_path: '.scratch/handoff.md',
      boot_generation: 5,
      state_version: 2,
    });
    await act(async () => {
      for (const handler of eventHandlers.turnCompleted ?? []) {
        handler({ session_id: 'conv-agy-live', turn_id: 'turn-1', runtime: {} });
      }
    });

    expect(
      await screen.findByTestId('conversation-context-reset-banner-conv-agy-live-handoff-version-read')
    ).toBeInTheDocument();

    // Backend restarts (boot_generation: 6, state_version: 1) -> reconnect refreshes and accepts v1 of new generation
    getContextResetStatusMock.mockResolvedValueOnce({
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_single_new_77',
      handoff_state: 'failed_awaiting_retry',
      handoff_path: '.scratch/handoff.md',
      failure_reason: 'Stream interrupted',
      boot_generation: 6,
      state_version: 1,
    });
    await act(async () => {
      for (const handler of eventHandlers.reconnected ?? []) {
        handler({});
      }
    });

    expect(
      await screen.findByTestId('conversation-context-reset-banner-conv-agy-live-handoff-failed')
    ).toHaveTextContent('agent.contextReset.status.handoffFailed:Stream interrupted');

    retryContextHandoffMock.mockResolvedValueOnce({
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_single_new_77',
      handoff_state: 'version_read',
      handoff_path: '.scratch/handoff-retry.md',
      boot_generation: 6,
      state_version: 2,
    });
    const retryInput = screen.getByTestId('conversation-context-reset-banner-conv-agy-live-retry-path-input');
    await user.clear(retryInput);
    await user.type(retryInput, '.scratch/handoff-retry.md');
    await user.click(screen.getByTestId('conversation-context-reset-banner-conv-agy-live-retry-handoff'));

    await waitFor(() => {
      expect(retryContextHandoffMock).toHaveBeenCalledWith({
        id: 'conv-agy-live',
        handoff_path: '.scratch/handoff-retry.md',
        idempotency_key: expect.stringMatching(/^ctxreset-/),
      });
    });
    expect(resetContextMock).toHaveBeenCalledTimes(1);
    expect(legacyResetMock).not.toHaveBeenCalled();
  });

  it('has non-empty translations and matching interpolation placeholders across all 13 locales', () => {
    const localesDir = path.resolve(__dirname, '../../../../packages/desktop/src/renderer/services/i18n/locales');
    const locales = fs
      .readdirSync(localesDir, { withFileTypes: true })
      .filter((entry) => entry.isDirectory())
      .map((entry) => entry.name)
      .toSorted();

    expect(locales).toHaveLength(13);

    const refAgent = flattenStrings(
      JSON.parse(fs.readFileSync(path.join(localesDir, 'en-US/agent.json'), 'utf8')).contextReset
    );
    const refTeamActions = flattenStrings(
      JSON.parse(fs.readFileSync(path.join(localesDir, 'en-US/team.json'), 'utf8')).agentActions
    );

    expect(Object.keys(refAgent).length).toBeGreaterThanOrEqual(25);
    expect(refTeamActions['leaderResetTitle']).toBeTruthy();
    expect(refTeamActions['contextReset.leaderConfirmTitle']).toBeTruthy();

    for (const locale of locales) {
      const localeAgent = flattenStrings(
        JSON.parse(fs.readFileSync(path.join(localesDir, `${locale}/agent.json`), 'utf8')).contextReset ?? {}
      );
      const localeTeamActions = flattenStrings(
        JSON.parse(fs.readFileSync(path.join(localesDir, `${locale}/team.json`), 'utf8')).agentActions ?? {}
      );

      for (const [key, refVal] of Object.entries(refAgent)) {
        expect(localeAgent[key], `${locale}/agent.json missing contextReset.${key}`).toBeTruthy();
        expect(localeAgent[key]!.trim().length).toBeGreaterThan(0);
        expect(extractPlaceholders(localeAgent[key]!)).toEqual(extractPlaceholders(refVal));
      }

      for (const key of [
        'leaderResetTitle',
        'leaderResetTooltip',
        'leaderUnsupportedTooltip',
        'contextReset.leaderConfirmTitle',
        'contextReset.leaderConfirmContent',
      ]) {
        expect(localeTeamActions[key], `${locale}/team.json missing agentActions.${key}`).toBeTruthy();
        expect(localeTeamActions[key]!.trim().length).toBeGreaterThan(0);
        expect(extractPlaceholders(localeTeamActions[key]!)).toEqual(extractPlaceholders(refTeamActions[key]!));
      }
    }
  });

  it('distinguishes uncertain packet-loss errors from pre-clear rejections, rotates key after status sync, and isolates config refresh errors', async () => {
    const user = userEvent.setup();
    getContextResetStatusMock
      .mockResolvedValueOnce(null) // initial mount
      .mockResolvedValueOnce({
        // triggered automatically after packet-loss error on resetContext
        request_id: 'req-packet-loss-1',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_recovered_99',
        handoff_state: 'none',
        boot_generation: 'boot-1',
        state_version: 1,
      });

    resetContextMock
      .mockRejectedValueOnce(new TypeError('Failed to fetch'))
      .mockResolvedValueOnce({
        request_id: 'req-fresh-2',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_fresh_100',
        handoff_state: 'none',
        boot_generation: 'boot-1',
        state_version: 2,
      })
      .mockRejectedValueOnce(
        new BackendHttpError({
          method: 'POST',
          path: '/api/conversations/conv-loss/context/reset',
          status: 422,
          body: { code: 'handoff_path_outside_allowed_roots', error: 'Invalid path' },
        })
      );
    vi.mocked(revalidateAcpConfigOptions).mockRejectedValueOnce(new Error('transient config error'));

    render(
      <MemoryRouter>
        <ChatConversation conversation={makeConversation({ id: 'conv-loss' })} />
      </MemoryRouter>
    );

    // 1. Packet-loss error MUST warn outcomeUncertain (NOT failed) and sync status
    const resetBtn = await screen.findByTestId('conversation-context-reset-conv-loss');
    await waitFor(() => expect(getContextResetStatusMock).toHaveBeenCalledTimes(1));
    await user.click(resetBtn);
    await user.click(await screen.findByRole('button', { name: 'agent.contextReset.confirmOk' }));

    await waitFor(() => expect(resetContextMock).toHaveBeenCalledTimes(1));
    const firstKey = (resetContextMock.mock.calls[0]?.[0] as { idempotency_key?: string })?.idempotency_key;
    expect(firstKey).toMatch(/^ctxreset-/);
    expect(messageWarningMock).toHaveBeenCalledWith('agent.contextReset.outcomeUncertain');
    expect(messageErrorMock).not.toHaveBeenCalledWith('agent.contextReset.failed');

    // Status sync observes ses_recovered_99 and updates banner -> rotates pending idempotency key!
    expect(await screen.findByTestId('conversation-context-reset-banner-conv-loss-binding-bound')).toHaveTextContent(
      'agent.contextReset.status.boundWithId:ses_recovered_99'
    );

    // 2. Subsequent brand-new reset gets a fresh key !== firstKey, and config refresh failure does NOT trigger error toast
    Modal.destroyAll();
    await user.click(screen.getByTestId('conversation-context-reset-conv-loss'));
    await user.click(await screen.findByRole('button', { name: 'agent.contextReset.confirmOk' }));

    await waitFor(() => expect(resetContextMock).toHaveBeenCalledTimes(2));
    const secondKey = (resetContextMock.mock.calls[1]?.[0] as { idempotency_key?: string })?.idempotency_key;
    expect(secondKey).toMatch(/^ctxreset-/);
    expect(secondKey).not.toBe(firstKey);
    expect(messageSuccessMock).toHaveBeenCalledWith('agent.contextReset.toastBound:ses_fresh_100');
    expect(messageErrorMock).not.toHaveBeenCalled();

    // 3. Confirmed pre-clear 422 rejection shows agent.contextReset.failed
    Modal.destroyAll();
    await user.click(screen.getByTestId('conversation-context-reset-conv-loss'));
    await user.click(await screen.findByRole('button', { name: 'agent.contextReset.confirmOk' }));
    await waitFor(() => expect(messageErrorMock).toHaveBeenCalledWith('agent.contextReset.failed'));
  });

  it('shows a failed 200 handoff receipt and only celebrates a confirmed read', async () => {
    const user = userEvent.setup();
    const receipt = {
      request_id: 'chat-request',
      binding_state: 'backend_bound',
      new_backend_session_id: 'same-session',
      handoff_state: 'failed_awaiting_retry',
      boot_generation: 23,
      state_version: 1,
    } as const;
    getContextResetStatusMock.mockResolvedValueOnce(receipt);
    retryContextHandoffMock
      .mockResolvedValueOnce({ ...receipt, failure_reason: 'Handoff interrupted', state_version: 2 })
      .mockResolvedValueOnce({ ...receipt, handoff_state: 'version_read', state_version: 3 });
    render(
      <MemoryRouter>
        <ChatConversation conversation={makeConversation({ id: 'conv-handoff-receipt' })} />
      </MemoryRouter>
    );

    const banner = 'conversation-context-reset-banner-conv-handoff-receipt';
    const retry = await screen.findByTestId(banner + '-retry-handoff');
    await user.click(retry);
    await waitFor(() =>
      expect(messageErrorMock).toHaveBeenCalledWith('agent.contextReset.status.handoffFailed:Handoff interrupted')
    );
    expect(messageSuccessMock).not.toHaveBeenCalled();
    expect(retry).not.toBeDisabled();

    await user.click(retry);
    await waitFor(() =>
      expect(messageSuccessMock).toHaveBeenCalledWith('agent.contextReset.status.handoffVersionRead')
    );
    expect(retryContextHandoffMock.mock.calls[1]![0].idempotency_key).not.toBe(
      retryContextHandoffMock.mock.calls[0]![0].idempotency_key
    );
    expect(screen.getByTestId(banner + '-handoff-version-read')).toBeInTheDocument();
  });

  it('reuses exact idempotency_key on single-chat handoff retry & skip network failures', async () => {
    const user = userEvent.setup();
    getContextResetStatusMock.mockResolvedValueOnce({
      request_id: 'req-handoff-1',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_retry_keep_key',
      handoff_state: 'failed_awaiting_retry',
      handoff_path: '.scratch/h.md',
      boot_generation: 'boot-2',
      state_version: 1,
    });

    render(
      <MemoryRouter>
        <ChatConversation conversation={makeConversation({ id: 'conv-handoff-keys' })} />
      </MemoryRouter>
    );

    const retryBtn = await screen.findByTestId('conversation-context-reset-banner-conv-handoff-keys-retry-handoff');
    retryContextHandoffMock.mockRejectedValueOnce(new TypeError('net err 1')).mockResolvedValueOnce({
      request_id: 'req-handoff-1',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_retry_keep_key',
      handoff_state: 'pending_probe_confirmation',
      handoff_path: '.scratch/h.md',
      boot_generation: 'boot-2',
      state_version: 2,
    });

    await user.click(retryBtn);
    await waitFor(() => expect(retryContextHandoffMock).toHaveBeenCalledTimes(1));
    const retryKey1 = (retryContextHandoffMock.mock.calls[0]?.[0] as { idempotency_key?: string })?.idempotency_key;

    await user.click(retryBtn);
    await waitFor(() => expect(retryContextHandoffMock).toHaveBeenCalledTimes(2));
    const retryKey2 = (retryContextHandoffMock.mock.calls[1]?.[0] as { idempotency_key?: string })?.idempotency_key;
    expect(retryKey2).toBe(retryKey1);

    const skipBtn = await screen.findByTestId('conversation-context-reset-banner-conv-handoff-keys-skip-handoff');
    skipContextHandoffMock.mockRejectedValueOnce(new TypeError('skip err 1')).mockResolvedValueOnce({
      request_id: 'req-handoff-1',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_retry_keep_key',
      handoff_state: 'skipped',
      boot_generation: 'boot-2',
      state_version: 3,
    });

    await user.click(skipBtn);
    await waitFor(() => expect(skipContextHandoffMock).toHaveBeenCalledTimes(1));
    const skipKey1 = (skipContextHandoffMock.mock.calls[0]?.[0] as { idempotency_key?: string })?.idempotency_key;

    await user.click(skipBtn);
    await waitFor(() => expect(skipContextHandoffMock).toHaveBeenCalledTimes(2));
    const skipKey2 = (skipContextHandoffMock.mock.calls[1]?.[0] as { idempotency_key?: string })?.idempotency_key;
    expect(skipKey2).toBe(skipKey1);
  });

  it('guards against out-of-order reconnect queries (new gen v1 -> late old gen v9 -> new gen v2) and clears banner on null', async () => {
    getContextResetStatusMock.mockResolvedValueOnce(null); // mount

    render(
      <MemoryRouter>
        <ChatConversation conversation={makeConversation({ id: 'conv-reconnect-race' })} />
      </MemoryRouter>
    );
    await screen.findByTestId('conversation-context-reset-conv-reconnect-race');

    let resolveOlderReconnect: ((v: unknown) => void) | null = null;
    let resolveNewerReconnect: ((v: unknown) => void) | null = null;
    getContextResetStatusMock
      .mockImplementationOnce(
        () =>
          new Promise((r) => {
            resolveOlderReconnect = r;
          })
      )
      .mockImplementationOnce(
        () =>
          new Promise((r) => {
            resolveNewerReconnect = r;
          })
      );

    // Fire two overlapping reconnect queries
    act(() => {
      for (const handler of eventHandlers.reconnected ?? []) handler({});
      for (const handler of eventHandlers.reconnected ?? []) handler({});
    });

    // Newer reconnect resolves first with new generation v1
    await act(async () => {
      resolveNewerReconnect?.({
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_new_gen',
        handoff_state: 'dispatched',
        boot_generation: 'uuid-gen-new',
        state_version: 1,
      });
    });
    expect(
      await screen.findByTestId('conversation-context-reset-banner-conv-reconnect-race-handoff-dispatched')
    ).toBeInTheDocument();

    // Older reconnect arrives late with unseen old generation v9 -> MUST be ignored!
    await act(async () => {
      resolveOlderReconnect?.({
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_old_gen',
        handoff_state: 'failed_awaiting_retry',
        boot_generation: 'uuid-gen-old-unseen',
        state_version: 9,
      });
    });
    expect(
      screen.queryByTestId('conversation-context-reset-banner-conv-reconnect-race-handoff-failed')
    ).not.toBeInTheDocument();

    // Subsequent turnCompleted advances new generation to v2 cleanly
    getContextResetStatusMock.mockResolvedValueOnce({
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_new_gen',
      handoff_state: 'version_read',
      boot_generation: 'uuid-gen-new',
      state_version: 2,
    });
    await act(async () => {
      for (const handler of eventHandlers.turnCompleted ?? []) {
        handler({ session_id: 'conv-reconnect-race', turn_id: 't2', runtime: {} });
      }
    });
    expect(
      await screen.findByTestId('conversation-context-reset-banner-conv-reconnect-race-handoff-version-read')
    ).toBeInTheDocument();

    // Reconnect returning null clears stale banner completely
    getContextResetStatusMock.mockResolvedValueOnce(null);
    await act(async () => {
      for (const handler of eventHandlers.reconnected ?? []) handler({});
    });
    await waitFor(() => {
      expect(screen.queryByTestId('conversation-context-reset-banner-conv-reconnect-race')).not.toBeInTheDocument();
    });
  });

  it('isolates context-reset banners across conversation switches when an older conversation callback resolves late', async () => {
    const user = userEvent.setup();
    let resolveConvARetry: ((v: unknown) => void) | null = null;

    getContextResetStatusMock
      .mockResolvedValueOnce({
        request_id: 'req-conv-a',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_conv_a',
        handoff_state: 'failed_awaiting_retry',
        boot_generation: 'g-a',
        state_version: 1,
      })
      .mockResolvedValueOnce({
        request_id: 'req-conv-b',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_conv_b',
        handoff_state: 'failed_awaiting_retry',
        boot_generation: 'g-b',
        state_version: 1,
      });

    retryContextHandoffMock.mockImplementationOnce(
      () =>
        new Promise((r) => {
          resolveConvARetry = r;
        })
    );

    const { rerender } = render(
      <MemoryRouter>
        <ChatConversation conversation={makeConversation({ id: 'conv-switch-a' })} />
      </MemoryRouter>
    );

    await user.click(await screen.findByTestId('conversation-context-reset-banner-conv-switch-a-retry-handoff'));
    expect(retryContextHandoffMock).toHaveBeenCalledTimes(1);

    // Switch to conv-switch-b while conv-switch-a retry is still in flight
    rerender(
      <MemoryRouter>
        <ChatConversation conversation={makeConversation({ id: 'conv-switch-b' })} />
      </MemoryRouter>
    );
    expect(
      await screen.findByTestId('conversation-context-reset-banner-conv-switch-b-retry-handoff')
    ).toBeInTheDocument();

    // Late resolution for conv-switch-a MUST NOT wipe conv-switch-b's banner or buttons
    await act(async () => {
      resolveConvARetry?.({
        request_id: 'req-conv-a',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_conv_a',
        handoff_state: 'version_read',
        boot_generation: 'g-a',
        state_version: 2,
      });
    });
    expect(screen.getByTestId('conversation-context-reset-banner-conv-switch-b-retry-handoff')).toBeInTheDocument();
    expect(screen.getByTestId('conversation-context-reset-banner-conv-switch-b-binding-bound')).toHaveTextContent(
      'agent.contextReset.status.boundWithId:ses_conv_b'
    );
  });

  it('covers Round 3 edge cases: unhydrated/old-handoff key stability, reconnect+turnCompleted reverse arrival, conv switch-back, clearOnNull same-gen recovery, and 503/409 busy classification', async () => {
    const user = userEvent.setup();

    // --- Part A & D: Submit BEFORE mount GET finishes, fail with 503 UPSTREAM_BUSY & 409 IDEMPOTENCY_IN_FLIGHT_BUSY,
    //     hydrate pre-existing R0, advance R0 dispatched -> version_read -> key MUST remain identical! ---
    let resolveInitialMountStatus: ((v: unknown) => void) | null = null;
    getContextResetStatusMock.mockImplementationOnce(
      () =>
        new Promise((r) => {
          resolveInitialMountStatus = r;
        })
    );

    const { rerender } = render(
      <MemoryRouter>
        <ChatConversation conversation={makeConversation({ id: 'conv-r3-a' })} />
      </MemoryRouter>
    );

    resetContextMock
      .mockRejectedValueOnce(
        new BackendHttpError({
          method: 'POST',
          path: '/api/conversations/conv-r3-a/context/reset',
          status: 503,
          body: { code: 'UPSTREAM_BUSY', error: 'Upstream overloaded' },
        })
      )
      .mockRejectedValueOnce(
        new BackendHttpError({
          method: 'POST',
          path: '/api/conversations/conv-r3-a/context/reset',
          status: 409,
          body: { code: 'IDEMPOTENCY_IN_FLIGHT_BUSY', error: 'Request still running' },
        })
      )
      .mockResolvedValueOnce({
        request_id: 'req-r3-new',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_r3_new',
        handoff_state: 'failed_awaiting_retry',
        boot_generation: 'gen-r3-1',
        state_version: 3,
      });

    // Post-error refreshStatus returns pre-existing R0 (dispatched)
    getContextResetStatusMock.mockResolvedValueOnce({
      request_id: 'req-preexisting-0',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_preexisting_0',
      handoff_state: 'dispatched',
      boot_generation: 'gen-r3-1',
      state_version: 1,
    });

    await user.click(await screen.findByTestId('conversation-context-reset-conv-r3-a'));
    await user.click(await screen.findByRole('button', { name: 'agent.contextReset.confirmOk' }));

    await waitFor(() => expect(resetContextMock).toHaveBeenCalledTimes(1));
    const keyAttempt1 = (resetContextMock.mock.calls[0]?.[0] as { idempotency_key?: string })?.idempotency_key;
    expect(keyAttempt1).toMatch(/^ctxreset-/);
    expect(messageWarningMock).toHaveBeenCalledWith('agent.contextReset.outcomeUncertain');
    expect(messageErrorMock).not.toHaveBeenCalled();

    // Resolve delayed initial mount GET as well + advance R0 from dispatched -> version_read (same request_id!)
    await act(async () => {
      resolveInitialMountStatus?.({
        request_id: 'req-preexisting-0',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_preexisting_0',
        handoff_state: 'dispatched',
        boot_generation: 'gen-r3-1',
        state_version: 1,
      });
    });
    getContextResetStatusMock.mockResolvedValueOnce({
      request_id: 'req-preexisting-0',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_preexisting_0',
      handoff_state: 'version_read',
      boot_generation: 'gen-r3-1',
      state_version: 2,
    });
    await act(async () => {
      for (const handler of eventHandlers.turnCompleted ?? []) {
        handler({ session_id: 'conv-r3-a', turn_id: 't-r0', runtime: {} });
      }
    });
    expect(
      await screen.findByTestId('conversation-context-reset-banner-conv-r3-a-handoff-version-read')
    ).toBeInTheDocument();

    // Retry #2 (hits 409 IDEMPOTENCY_IN_FLIGHT_BUSY) -> MUST still send keyAttempt1 and NOT clear key!
    getContextResetStatusMock.mockResolvedValueOnce({
      request_id: 'req-preexisting-0',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_preexisting_0',
      handoff_state: 'version_read',
      boot_generation: 'gen-r3-1',
      state_version: 2,
    });
    Modal.destroyAll();
    await user.click(screen.getByTestId('conversation-context-reset-conv-r3-a'));
    await user.click(await screen.findByRole('button', { name: 'agent.contextReset.confirmOk' }));
    await waitFor(() => expect(resetContextMock).toHaveBeenCalledTimes(2));
    expect((resetContextMock.mock.calls[1]?.[0] as { idempotency_key?: string })?.idempotency_key).toBe(keyAttempt1);
    expect(messageErrorMock).not.toHaveBeenCalled();

    // Retry #3 succeeds -> STILL sends keyAttempt1!
    Modal.destroyAll();
    await user.click(screen.getByTestId('conversation-context-reset-conv-r3-a'));
    await user.click(await screen.findByRole('button', { name: 'agent.contextReset.confirmOk' }));
    await waitFor(() => expect(resetContextMock).toHaveBeenCalledTimes(3));
    expect((resetContextMock.mock.calls[2]?.[0] as { idempotency_key?: string })?.idempotency_key).toBe(keyAttempt1);

    // --- Part Y1: not_applied on single-chat retryContextHandoff preserves retry key ---
    retryContextHandoffMock
      .mockResolvedValueOnce({
        request_id: 'req-r3-new',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_r3_new',
        handoff_state: 'failed_awaiting_retry',
        reset_status: 'not_applied',
        boot_generation: 'gen-r3-1',
        state_version: 3,
      })
      .mockResolvedValueOnce({
        request_id: 'req-r3-new',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_r3_new',
        handoff_state: 'version_read',
        boot_generation: 'gen-r3-1',
        state_version: 4,
      });
    const r3RetryBtn = await screen.findByTestId('conversation-context-reset-banner-conv-r3-a-retry-handoff');
    await user.click(r3RetryBtn);
    await waitFor(() => expect(retryContextHandoffMock).toHaveBeenCalledTimes(1));
    const r3RetryKey1 = (retryContextHandoffMock.mock.calls[0]?.[0] as { idempotency_key?: string })?.idempotency_key;
    await user.click(r3RetryBtn);
    await waitFor(() => expect(retryContextHandoffMock).toHaveBeenCalledTimes(2));
    expect((retryContextHandoffMock.mock.calls[1]?.[0] as { idempotency_key?: string })?.idempotency_key).toBe(
      r3RetryKey1
    );

    // --- Part B & C: Reconnect + turnCompleted reverse arrival -> new gen v2; switch conv-r3-a -> conv-r3-b -> conv-r3-a;
    //     clearOnNull followed by fresh reset on same generation remains visible ---
    let resolveReconV1: ((v: unknown) => void) | null = null;
    let resolveTurnV2: ((v: unknown) => void) | null = null;
    getContextResetStatusMock
      .mockImplementationOnce(
        () =>
          new Promise((r) => {
            resolveReconV1 = r;
          })
      )
      .mockImplementationOnce(
        () =>
          new Promise((r) => {
            resolveTurnV2 = r;
          })
      );

    act(() => {
      for (const handler of eventHandlers.reconnected ?? []) handler({});
      for (const handler of eventHandlers.turnCompleted ?? []) {
        handler({ session_id: 'conv-r3-a', turn_id: 't-after-recon', runtime: {} });
      }
    });

    // turnCompleted (new-gen v2) resolves BEFORE reconnected (new-gen v1)!
    await act(async () => {
      resolveTurnV2?.({
        request_id: 'req-gen2',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_gen2',
        handoff_state: 'version_read',
        boot_generation: 'gen-r3-2',
        state_version: 2,
      });
    });
    await act(async () => {
      resolveReconV1?.({
        request_id: 'req-gen2',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_gen2',
        handoff_state: 'dispatched',
        boot_generation: 'gen-r3-2',
        state_version: 1,
      });
    });
    expect(await screen.findByTestId('conversation-context-reset-banner-conv-r3-a-binding-bound')).toHaveTextContent(
      'agent.contextReset.status.boundWithId:ses_gen2'
    );
    expect(screen.getByTestId('conversation-context-reset-banner-conv-r3-a-handoff-version-read')).toBeInTheDocument();

    // Switch conv-r3-a -> conv-r3-b -> back to conv-r3-a after backend restarts into gen-r3-3
    getContextResetStatusMock.mockResolvedValueOnce(null); // conv-r3-b mount
    rerender(
      <MemoryRouter>
        <ChatConversation conversation={makeConversation({ id: 'conv-r3-b' })} />
      </MemoryRouter>
    );
    await screen.findByTestId('conversation-context-reset-conv-r3-b');

    getContextResetStatusMock.mockResolvedValueOnce({
      request_id: 'req-gen3',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_gen3_after_return',
      handoff_state: 'dispatched',
      boot_generation: 'gen-r3-3',
      state_version: 1,
    });
    rerender(
      <MemoryRouter>
        <ChatConversation conversation={makeConversation({ id: 'conv-r3-a' })} />
      </MemoryRouter>
    );
    await waitFor(() => {
      expect(screen.getByTestId('conversation-context-reset-banner-conv-r3-a-binding-bound')).toHaveTextContent(
        'agent.contextReset.status.boundWithId:ses_gen3_after_return'
      );
    });

    // Clear banner on null, then trigger a new reset on the SAME generation 'gen-r3-3' -> banner MUST appear!
    getContextResetStatusMock.mockResolvedValueOnce(null);
    await act(async () => {
      for (const handler of eventHandlers.reconnected ?? []) handler({});
    });
    await waitFor(() => {
      expect(screen.queryByTestId('conversation-context-reset-banner-conv-r3-a')).not.toBeInTheDocument();
    });

    resetContextMock.mockResolvedValueOnce({
      request_id: 'req-gen3-fresh',
      binding_state: 'backend_bound',
      new_backend_session_id: 'ses_gen3_recovered',
      handoff_state: 'failed_awaiting_retry',
      boot_generation: 'gen-r3-3',
      state_version: 1,
    });
    Modal.destroyAll();
    await user.click(screen.getByTestId('conversation-context-reset-conv-r3-a'));
    await user.click(await screen.findByRole('button', { name: 'agent.contextReset.confirmOk' }));
    expect(await screen.findByTestId('conversation-context-reset-banner-conv-r3-a-binding-bound')).toHaveTextContent(
      'agent.contextReset.status.boundWithId:ses_gen3_recovered'
    );
    expect(screen.getByTestId('conversation-context-reset-banner-conv-r3-a-retry-handoff')).toBeInTheDocument();
  });
});
