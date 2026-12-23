/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { act, renderHook, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { tokenUsageFromAcpUsage, useAcpMessage } from '@/renderer/pages/conversation/platforms/acp/useAcpMessage';
import { getConversationOrNull } from '@/renderer/pages/conversation/utils/conversationCache';
import { resetConversationTurnClockForTests } from '@/renderer/pages/conversation/utils/conversationTurnClock';
import { resetEnsureConversationRuntimeStateForTests } from '@/renderer/pages/conversation/utils/ensureConversationRuntime';
import type { IResponseMessage } from '@/common/adapter/ipcBridge';
import type { TMessage } from '@/common/chat/chatLib';

const {
  addOrUpdateMessageMock,
  ensureRuntimeInvokeMock,
  getSlashCommandsInvokeMock,
  getUsageInvokeMock,
  responseStreamOnMock,
  responseStreamHandlerRef,
  realtimeReconnectedOnMock,
  realtimeReconnectedHandlerRef,
} = vi.hoisted(() => ({
  addOrUpdateMessageMock: vi.fn(),
  ensureRuntimeInvokeMock: vi.fn(),
  getSlashCommandsInvokeMock: vi.fn(),
  getUsageInvokeMock: vi.fn(),
  responseStreamOnMock: vi.fn(),
  responseStreamHandlerRef: {
    current: undefined as ((message: IResponseMessage) => void) | undefined,
  },
  realtimeReconnectedOnMock: vi.fn(),
  realtimeReconnectedHandlerRef: {
    current: undefined as ((payload: { timestamp: number }) => void) | undefined,
  },
}));

vi.mock('@/renderer/pages/conversation/Messages/hooks', () => ({
  useAddOrUpdateMessage: () => addOrUpdateMessageMock,
  useMergeLiveMessage: () => addOrUpdateMessageMock,
}));

vi.mock('@/renderer/pages/conversation/utils/conversationCache', () => ({
  getConversationOrNull: vi.fn(),
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    realtime: {
      reconnected: {
        on: realtimeReconnectedOnMock.mockImplementation((handler: (payload: { timestamp: number }) => void) => {
          realtimeReconnectedHandlerRef.current = handler;
          return vi.fn();
        }),
      },
    },
    acpConversation: {
      responseStream: {
        on: responseStreamOnMock.mockImplementation((handler: (message: IResponseMessage) => void) => {
          responseStreamHandlerRef.current = handler;
          return vi.fn();
        }),
      },
    },
    conversation: {
      ensureRuntime: {
        invoke: ensureRuntimeInvokeMock,
      },
      getSlashCommands: {
        invoke: getSlashCommandsInvokeMock,
      },
      getUsage: {
        invoke: getUsageInvokeMock,
      },
    },
  },
}));

function deferred<T>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe('useAcpMessage', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    resetConversationTurnClockForTests();
    resetEnsureConversationRuntimeStateForTests();
    ensureRuntimeInvokeMock.mockResolvedValue({ recovered: false, config_options: [], runtime: null });
    getSlashCommandsInvokeMock.mockResolvedValue([]);
    getUsageInvokeMock.mockResolvedValue(null);
    responseStreamHandlerRef.current = undefined;
    realtimeReconnectedHandlerRef.current = undefined;
  });

  it('completes hydration when the conversation lookup fails', async () => {
    vi.mocked(getConversationOrNull).mockRejectedValue(new TypeError('Failed to fetch'));

    const { result } = renderHook(() => useAcpMessage('conv-1'));

    await waitFor(() => {
      expect(result.current.hasHydratedRunningState).toBe(true);
    });

    expect(result.current.running).toBe(false);
    expect(result.current.aiProcessing).toBe(false);
  });

  it('emits a synthetic thinking done update on finish when the stream never sends one', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);

    const now = Date.now();
    renderHook(() => useAcpMessage('conv-1'));

    expect(responseStreamHandlerRef.current).toBeTypeOf('function');

    responseStreamHandlerRef.current?.({
      type: 'request_trace',
      data: {
        timestamp: now - 4200,
        backend: 'claude',
        model_id: 'model-1',
      },
      msg_id: 'msg-1',
      conversation_id: 'conv-1',
    });

    responseStreamHandlerRef.current?.({
      type: 'thinking',
      data: {
        content: 'alpha',
        status: 'thinking',
      },
      msg_id: 'msg-1',
      conversation_id: 'conv-1',
    });

    responseStreamHandlerRef.current?.({
      type: 'finish',
      data: null,
      msg_id: 'msg-1',
      conversation_id: 'conv-1',
    });

    expect(addOrUpdateMessageMock).toHaveBeenCalledWith(
      expect.objectContaining({
        type: 'thinking',
        msg_id: 'msg-1',
        conversation_id: 'conv-1',
        content: expect.objectContaining({
          status: 'done',
          duration: expect.any(Number),
        }),
      })
    );
  });

  it('completes thinking as soon as the first non-thinking message arrives', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);

    renderHook(() => useAcpMessage('conv-1'));

    responseStreamHandlerRef.current?.({
      type: 'thinking',
      data: {
        content: 'alpha',
        status: 'thinking',
      },
      msg_id: 'msg-1',
      conversation_id: 'conv-1',
      created_at: 1_000,
    });

    responseStreamHandlerRef.current?.({
      type: 'text',
      data: 'beta',
      msg_id: 'msg-1',
      conversation_id: 'conv-1',
      created_at: 4_200,
    });

    expect(addOrUpdateMessageMock).toHaveBeenNthCalledWith(
      1,
      expect.objectContaining({
        type: 'thinking',
        msg_id: 'msg-1',
        content: expect.objectContaining({
          status: 'thinking',
        }),
      })
    );
    expect(addOrUpdateMessageMock).toHaveBeenNthCalledWith(
      2,
      expect.objectContaining({
        type: 'thinking',
        msg_id: 'msg-1',
        content: expect.objectContaining({
          status: 'done',
          duration: 3200,
        }),
      })
    );
    expect(addOrUpdateMessageMock).toHaveBeenNthCalledWith(
      3,
      expect.objectContaining({
        type: 'text',
        msg_id: 'msg-1',
      })
    );
  });

  it('preserves slash-command metadata from available_commands stream updates', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);

    const { result } = renderHook(() => useAcpMessage('conv-1'));

    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'available_commands',
        data: {
          commands: [
            {
              name: 'review',
              description: 'Review the current diff',
              input: {
                hint: '⌘R',
              },
              _meta: {
                completion_behavior: 'neutral_tip_on_empty',
                empty_turn_tip_code: 'acp.empty_turn.choose_command',
                empty_turn_tip_params: {
                  command_count: 1,
                },
              },
            },
          ],
        },
        msg_id: 'cmd-1',
        conversation_id: 'conv-1',
      });
    });

    await waitFor(() => {
      expect(result.current.slashCommands).toEqual([
        {
          name: 'review',
          description: 'Review the current diff',
          hint: '⌘R',
          kind: 'template',
          source: 'acp',
          selectionBehavior: 'insert',
          completionBehavior: 'neutral_tip_on_empty',
          emptyTurnTipCode: 'acp.empty_turn.choose_command',
          emptyTurnTipParams: {
            command_count: 1,
          },
        },
      ]);
    });
  });

  it('loads initial slash commands after runtime ensure without legacy warmup', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);
    getSlashCommandsInvokeMock.mockResolvedValue([
      {
        command: 'review',
        description: 'Review the current diff',
        completion_behavior: 'neutral_tip_on_empty',
      },
    ]);

    const { result } = renderHook(() => useAcpMessage('conv-1'));

    await waitFor(() => {
      expect(ensureRuntimeInvokeMock).toHaveBeenCalledWith({ conversation_id: 'conv-1' });
      expect(getSlashCommandsInvokeMock).toHaveBeenCalledWith({ conversation_id: 'conv-1' });
    });
    await waitFor(() => {
      expect(result.current.slashCommands).toEqual([
        {
          name: 'review',
          description: 'Review the current diff',
          kind: 'template',
          source: 'acp',
          selectionBehavior: 'insert',
          completionBehavior: 'neutral_tip_on_empty',
        },
      ]);
    });
  });

  it('uses injected runtime preparation for initial slash commands in team mode', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);
    const prepareRuntime = vi.fn().mockResolvedValue(undefined);
    getSlashCommandsInvokeMock.mockResolvedValue([
      {
        command: 'review',
        description: 'Review the current diff',
      },
    ]);

    const { result } = renderHook(() => useAcpMessage('conv-1', { prepareRuntime }));

    await waitFor(() => {
      expect(prepareRuntime).toHaveBeenCalled();
      expect(getSlashCommandsInvokeMock).toHaveBeenCalledWith({ conversation_id: 'conv-1' });
    });
    expect(ensureRuntimeInvokeMock).not.toHaveBeenCalled();

    act(() => {
      result.current.fetchSlashCommands();
    });

    await waitFor(() => {
      expect(prepareRuntime).toHaveBeenCalledTimes(2);
    });
    expect(ensureRuntimeInvokeMock).not.toHaveBeenCalled();
  });

  it('deduplicates slash command fetches while a request is in flight', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);
    const slashCommandsDeferred = deferred<
      Array<{
        command: string;
        description: string;
      }>
    >();
    getSlashCommandsInvokeMock.mockReturnValue(slashCommandsDeferred.promise);

    const { result } = renderHook(() => useAcpMessage('conv-1'));

    await waitFor(() => {
      expect(getSlashCommandsInvokeMock).toHaveBeenCalledTimes(1);
    });

    act(() => {
      result.current.fetchSlashCommands();
    });

    await waitFor(() => {
      expect(getSlashCommandsInvokeMock).toHaveBeenCalledTimes(1);
    });

    await act(async () => {
      slashCommandsDeferred.resolve([
        {
          command: 'review',
          description: 'Review the current diff',
        },
      ]);
      await slashCommandsDeferred.promise;
    });

    await waitFor(() => {
      expect(result.current.slashCommands).toEqual([
        {
          name: 'review',
          description: 'Review the current diff',
          kind: 'template',
          source: 'acp',
          selectionBehavior: 'insert',
        },
      ]);
    });
  });

  it('normalizes team teammate messages before inserting them into the message list', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);

    renderHook(() => useAcpMessage('leader-conversation-1'));

    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'teammate_message',
        data: {
          id: 'projected-message-1',
          type: 'text',
          msg_id: 'projected-message-1',
          conversation_id: 'leader-conversation-1',
          position: 'left',
          status: 'finish',
          content: {
            content: '[Codex Assistant] idle',
            teammate_message: true,
            sender_name: 'Codex Assistant',
            sender_backend: 'codex',
            sender_conversation_id: 'teammate-conversation-1',
          },
        },
        msg_id: 'projected-message-1',
        conversation_id: 'leader-conversation-1',
      } as unknown as IResponseMessage);
    });

    expect(addOrUpdateMessageMock).toHaveBeenCalledWith(
      expect.objectContaining({
        type: 'text',
        msg_id: 'projected-message-1',
        conversation_id: 'leader-conversation-1',
        content: {
          content: '[Codex Assistant] idle',
          teammateMessage: true,
          senderName: 'Codex Assistant',
          senderAgentType: 'codex',
          senderConversationId: 'teammate-conversation-1',
        },
      })
    );
  });

  it('renders an advisory tips notice without lighting the running timer', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);

    const { result } = renderHook(() => useAcpMessage('conv-1'));

    await waitFor(() => {
      expect(result.current.hasHydratedRunningState).toBe(true);
    });
    expect(result.current.running).toBe(false);

    // A backend Notice (a rejected mode/model/effort switch, or a codex out-of-turn
    // warning) arrives as a `tips` frame while the conversation is idle. It must merge
    // for display but must NOT set running — falling through to the `default` arm's
    // setRunning(true) would light a spurious timer bar with no terminal to clear it.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'tips',
        data: {
          content: 'set effort: rejected by agent',
          type: 'warning',
        },
        msg_id: 'msg-tip-1',
        conversation_id: 'conv-1',
      } as unknown as IResponseMessage);
    });

    expect(addOrUpdateMessageMock).toHaveBeenCalledWith(
      expect.objectContaining({
        type: 'tips',
        msg_id: 'msg-tip-1',
        conversation_id: 'conv-1',
        content: expect.objectContaining({
          content: 'set effort: rejected by agent',
          type: 'warning',
        }),
      })
    );
    expect(result.current.running).toBe(false);
  });

  it('hydrates the context-usage indicator from the backend snapshot after runtime ensure', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);
    getUsageInvokeMock.mockResolvedValue({ used: 52_000, size: 1_048_576 });

    const { result } = renderHook(() => useAcpMessage('conv-1'));

    await waitFor(() => {
      expect(result.current.tokenUsage).toEqual({ total_tokens: 52_000 });
    });
    expect(result.current.context_limit).toBe(1_048_576);
  });

  it('keeps the indicator hidden when the backend has no usage snapshot yet', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);
    getUsageInvokeMock.mockResolvedValue(null);

    const { result } = renderHook(() => useAcpMessage('conv-1'));

    await waitFor(() => {
      expect(getUsageInvokeMock).toHaveBeenCalledWith({ conversation_id: 'conv-1' });
    });
    expect(result.current.tokenUsage).toBeNull();
    expect(result.current.context_limit).toBe(0);
  });

  it('clears usage immediately on acp_context_usage reset frame and does not carry stale breakdown/cost across turns', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);
    const { result } = renderHook(() => useAcpMessage('conv-1'));

    await waitFor(() => {
      expect(result.current.hasHydratedRunningState).toBe(true);
    });

    // Turn 1: occupancy + cost + breakdown.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: {
          used: 16_871,
          size: 1_048_576,
          cost: { amount: 0.12, currency: 'USD' },
          _meta: { input_tokens: 16_854, output_tokens: 17, cached_read_tokens: 10_000 },
        },
        msg_id: 'u1',
        conversation_id: 'conv-1',
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({
      total_tokens: 16_871,
      cost: { amount: 0.12, currency: 'USD' },
      breakdown: { input_tokens: 16_854, output_tokens: 17, cached_read_tokens: 10_000 },
    });
    expect(result.current.context_limit).toBe(1_048_576);

    // Turn 2: new occupancy reading without breakdown/cost must NOT carry over Turn 1 details.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: { used: 22_000, size: 1_048_576 },
        msg_id: 'u2',
        conversation_id: 'conv-1',
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 22_000 });

    // Metadata-only frame (e.g. ACP result.usage after authoritative usage_update) merges
    // breakdown without overwriting used=22_000.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: {
          _meta: { input_tokens: 2_140, output_tokens: 17, cached_read_tokens: 14_805, thought_tokens: 15 },
        },
        msg_id: 'u2-meta',
        conversation_id: 'conv-1',
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({
      total_tokens: 22_000,
      breakdown: { input_tokens: 2_140, output_tokens: 17, cached_read_tokens: 14_805, thought_tokens: 15 },
    });

    // Context reset broadcast zeros out ring & denominator immediately.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: { used: 0, size: null, reset: true },
        msg_id: '',
        conversation_id: 'conv-1',
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toBeNull();
    expect(result.current.context_limit).toBe(0);
  });

  it('clears stale persisted extra.last_token_usage when authoritative getUsage returns null', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue({
      id: 'conv-1',
      type: 'antigravity',
      extra: {
        last_token_usage: { total_tokens: 900_000 },
        last_context_limit: 1_048_576,
      },
    } as never);
    getUsageInvokeMock.mockResolvedValue(null);

    const { result } = renderHook(() => useAcpMessage('conv-1'));

    await waitFor(() => {
      expect(getUsageInvokeMock).toHaveBeenCalledWith({ conversation_id: 'conv-1' });
      expect(result.current.tokenUsage).toBeNull();
      expect(result.current.context_limit).toBe(0);
    });
  });

  it('does not clobber live stream usage with a slower HTTP snapshot', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);
    const usageDeferred = deferred<{ used: number; size: number }>();
    getUsageInvokeMock.mockReturnValue(usageDeferred.promise);

    const { result } = renderHook(() => useAcpMessage('conv-1'));

    await waitFor(() => {
      expect(getUsageInvokeMock).toHaveBeenCalledTimes(1);
    });

    // A live acp_context_usage frame lands before the HTTP snapshot resolves.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: { used: 90_000, size: 0 },
        msg_id: 'usage-1',
        conversation_id: 'conv-1',
      } as unknown as IResponseMessage);
    });

    await act(async () => {
      usageDeferred.resolve({ used: 50, size: 200_000 });
      await usageDeferred.promise;
    });

    await waitFor(() => {
      // The stale snapshot must not overwrite the live counter, but it may
      // still fill in the context window the live frame did not carry.
      expect(result.current.context_limit).toBe(200_000);
    });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 90_000 });
  });

  it('rejects all cross-reset usage backfills from pre-reset getUsage and getConversation responses', async () => {
    const convDeferred = deferred<unknown>();
    const usageDeferred = deferred<{
      used?: number;
      size?: number | null;
      cost?: { amount: number; currency: string };
      _meta?: Record<string, unknown>;
    } | null>();
    vi.mocked(getConversationOrNull).mockReturnValue(convDeferred.promise as never);
    getUsageInvokeMock.mockReturnValue(usageDeferred.promise);

    const { result } = renderHook(() => useAcpMessage('conv-1'));

    await waitFor(() => {
      expect(getUsageInvokeMock).toHaveBeenCalledTimes(1);
    });

    // Reset arrives while both getConversation and getUsage are still in flight.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: { used: 0, size: null, reset: true },
        msg_id: '',
        conversation_id: 'conv-1',
      } as unknown as IResponseMessage);
    });

    // Next turn emits a new usage reading without a window size.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: { used: 1_200 },
        msg_id: 'usage-post-reset',
        conversation_id: 'conv-1',
      } as unknown as IResponseMessage);
    });

    // Late pre-reset getUsage and getConversation responses resolve afterwards:
    // neither may backfill the pre-reset window size, tokens, breakdown, or cost.
    await act(async () => {
      usageDeferred.resolve({
        used: 92_000,
        size: 1_048_576,
        cost: { amount: 0.42, currency: 'USD' },
        _meta: { cached_read_tokens: 80_000 },
      });
      convDeferred.resolve({
        id: 'conv-1',
        type: 'antigravity',
        extra: {
          last_token_usage: {
            total_tokens: 92_000,
            cost: { amount: 0.42, currency: 'USD' },
            breakdown: { cached_read_tokens: 80_000 },
          },
          last_context_limit: 1_048_576,
        },
      });
      await Promise.all([usageDeferred.promise, convDeferred.promise]);
    });

    expect(result.current.tokenUsage).toEqual({ total_tokens: 1_200 });
    expect(result.current.context_limit).toBe(0);
  });

  it('preserves metadata-only cost and breakdown on both GET and live WS frames omitting used without fabricating occupancy', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);
    getUsageInvokeMock.mockResolvedValue({
      size: 1_048_576,
      cost: { amount: 0.01, currency: 'USD' },
      _meta: { cached_read_tokens: 4_000 },
    });

    const { result } = renderHook(() => useAcpMessage('conv-1'));

    await waitFor(() => {
      expect(result.current.context_limit).toBe(1_048_576);
    });
    expect(result.current.tokenUsage).toEqual({
      total_tokens: 0,
      cost: { amount: 0.01, currency: 'USD' },
      breakdown: { cached_read_tokens: 4_000 },
    });

    // Live metadata-only result.usage after a reset (no prior positive occupancy) still retains cost/breakdown.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: { used: 0, size: null, reset: true },
        msg_id: '',
        conversation_id: 'conv-1',
      } as unknown as IResponseMessage);
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: {
          size: 1_048_576,
          cost: { amount: 0.025, currency: 'USD' },
          _meta: { input_tokens: 900, output_tokens: 50, thought_tokens: 20 },
        },
        msg_id: 'meta-live',
        conversation_id: 'conv-1',
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({
      total_tokens: 0,
      cost: { amount: 0.025, currency: 'USD' },
      breakdown: { input_tokens: 900, output_tokens: 50, thought_tokens: 20 },
    });
    expect(result.current.context_limit).toBe(1_048_576);
  });

  it('survives a failing usage snapshot request without touching indicator state', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);
    getUsageInvokeMock.mockRejectedValue(new Error('no active task'));

    const { result } = renderHook(() => useAcpMessage('conv-1'));

    await waitFor(() => {
      expect(result.current.hasHydratedRunningState).toBe(true);
    });
    expect(result.current.tokenUsage).toBeNull();
    expect(result.current.context_limit).toBe(0);
  });

  it('preserves the turn start timestamp when switching away and back to a running conversation', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);

    const { result, rerender } = renderHook(({ id }) => useAcpMessage(id), {
      initialProps: { id: 'conv-1' },
    });
    await waitFor(() => {
      expect(result.current.hasHydratedRunningState).toBe(true);
    });
    expect(result.current.turnStartedAtMs).toBeNull();

    // User sends a message at t=100s — the send box flips aiProcessing on.
    const nowSpy = vi.spyOn(Date, 'now').mockReturnValue(100_000);
    act(() => {
      result.current.setAiProcessing(true);
    });
    expect(result.current.turnStartedAtMs).toBe(100_000);

    // Switch to another conversation while the backend keeps processing conv-1.
    vi.mocked(getConversationOrNull).mockImplementation((id: string) =>
      Promise.resolve(id === 'conv-1' ? ({ runtime: { is_processing: true } } as never) : null)
    );
    nowSpy.mockReturnValue(200_000);
    rerender({ id: 'conv-2' });
    await waitFor(() => {
      expect(result.current.hasHydratedRunningState).toBe(true);
    });
    expect(result.current.turnStartedAtMs).toBeNull();

    // Switch back — hydration restores processing state with the ORIGINAL start
    // time, so the elapsed indicator does not restart from zero.
    rerender({ id: 'conv-1' });
    await waitFor(() => {
      expect(result.current.aiProcessing).toBe(true);
    });
    expect(result.current.turnStartedAtMs).toBe(100_000);
    nowSpy.mockRestore();
  });

  it('clears the turn start timestamp when the turn finishes', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);

    const { result } = renderHook(() => useAcpMessage('conv-1'));
    await waitFor(() => {
      expect(result.current.hasHydratedRunningState).toBe(true);
    });

    const nowSpy = vi.spyOn(Date, 'now').mockReturnValue(100_000);
    act(() => {
      result.current.setAiProcessing(true);
    });
    expect(result.current.turnStartedAtMs).toBe(100_000);

    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'finish',
        data: null,
        msg_id: 'msg-1',
        conversation_id: 'conv-1',
      });
    });
    expect(result.current.turnStartedAtMs).toBeNull();

    // The next turn gets a fresh origin instead of inheriting the stale one.
    nowSpy.mockReturnValue(300_000);
    act(() => {
      result.current.setAiProcessing(true);
    });
    expect(result.current.turnStartedAtMs).toBe(300_000);
    nowSpy.mockRestore();
  });

  it('drops a stale turn start timestamp when hydration reports the conversation idle', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);

    const { result, rerender } = renderHook(({ id }) => useAcpMessage(id), {
      initialProps: { id: 'conv-1' },
    });
    await waitFor(() => {
      expect(result.current.hasHydratedRunningState).toBe(true);
    });

    const nowSpy = vi.spyOn(Date, 'now').mockReturnValue(100_000);
    act(() => {
      result.current.setAiProcessing(true);
    });
    expect(result.current.turnStartedAtMs).toBe(100_000);
    nowSpy.mockRestore();

    // Turn ends while the user is on another conversation: switching back finds
    // the backend idle, so the recorded origin must be discarded.
    rerender({ id: 'conv-2' });
    await waitFor(() => {
      expect(result.current.hasHydratedRunningState).toBe(true);
    });
    rerender({ id: 'conv-1' });
    await waitFor(() => {
      expect(result.current.hasHydratedRunningState).toBe(true);
    });
    expect(result.current.aiProcessing).toBe(false);
    expect(result.current.turnStartedAtMs).toBeNull();

    // A later turn starts from its own send time, not the stale origin.
    const nowSpy2 = vi.spyOn(Date, 'now').mockReturnValue(500_000);
    act(() => {
      result.current.setAiProcessing(true);
    });
    expect(result.current.turnStartedAtMs).toBe(500_000);
    nowSpy2.mockRestore();
  });

  it('clears usage on contextResetEpoch or auto-idle reset signal and blocks stale epoch/session/turn/timestamp/HTTP backfills (028)', async () => {
    const convDeferred = deferred<unknown>();
    const usageDeferred = deferred<{
      used?: number;
      size?: number | null;
      _meta?: Record<string, unknown>;
    } | null>();
    vi.mocked(getConversationOrNull).mockReturnValue(convDeferred.promise as never);
    getUsageInvokeMock.mockReturnValue(usageDeferred.promise);

    const { result, rerender } = renderHook(
      ({ epoch, autoIdleAt }: { epoch?: number; autoIdleAt?: number | null }) =>
        useAcpMessage('conv-lead-1', {
          contextResetEpoch: epoch,
          lastAutoIdleResetAtMs: autoIdleAt,
        }),
      { initialProps: { epoch: 0, autoIdleAt: null as number | null } }
    );

    await waitFor(() => {
      expect(getUsageInvokeMock).toHaveBeenCalledTimes(1);
    });

    // Establish pre-reset usage with turn_id and session_id in epoch 0.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: {
          used: 84_000,
          size: 1_048_576,
          context_reset_epoch: 0,
          session_id: 'ses-old-0',
        },
        msg_id: 'u-old-1',
        turn_id: 'turn-old-1',
        created_at: 1_760_000_000_000,
        conversation_id: 'conv-lead-1',
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 84_000 });
    expect(result.current.context_limit).toBe(1_048_576);

    // Server performs auto-idle reset -> epoch bumps to 1 with reset timestamp.
    rerender({ epoch: 1, autoIdleAt: 1_760_000_100_000 });
    expect(result.current.tokenUsage).toBeNull();
    expect(result.current.context_limit).toBe(0);

    // Late pre-reset HTTP getUsage and getConversation snapshots must NOT backfill.
    await act(async () => {
      usageDeferred.resolve({ used: 84_000, size: 1_048_576 });
      convDeferred.resolve({
        id: 'conv-lead-1',
        type: 'antigravity',
        extra: {
          last_token_usage: { total_tokens: 84_000 },
          last_context_limit: 1_048_576,
        },
      });
      await Promise.all([usageDeferred.promise, convDeferred.promise]);
    });
    expect(result.current.tokenUsage).toBeNull();
    expect(result.current.context_limit).toBe(0);

    // Late WS frames from old epoch, old session_id, old turn_id, or pre-reset created_at must all be dropped.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: { used: 85_000, size: 1_048_576, context_reset_epoch: 0 },
        msg_id: 'late-epoch',
        conversation_id: 'conv-lead-1',
      } as unknown as IResponseMessage);
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: { used: 86_000, size: 1_048_576, session_id: 'ses-old-0' },
        msg_id: 'late-session',
        conversation_id: 'conv-lead-1',
      } as unknown as IResponseMessage);
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: { used: 87_000, size: 1_048_576 },
        msg_id: 'late-turn',
        turn_id: 'turn-old-1',
        conversation_id: 'conv-lead-1',
      } as unknown as IResponseMessage);
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: { used: 88_000, size: 1_048_576 },
        msg_id: 'late-timestamp',
        created_at: 1_760_000_050_000,
        conversation_id: 'conv-lead-1',
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toBeNull();
    expect(result.current.context_limit).toBe(0);

    // Fresh post-reset usage on the new epoch / session / turn is accepted cleanly.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: {
          used: 3_500,
          size: 1_048_576,
          context_reset_epoch: 1,
          session_id: 'ses-new-1',
        },
        msg_id: 'u-fresh-1',
        turn_id: 'turn-new-1',
        created_at: 1_760_000_200_000,
        conversation_id: 'conv-lead-1',
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 3_500 });
    expect(result.current.context_limit).toBe(1_048_576);
  });

  it.each([
    { label: '1 reconnect', reconnectCount: 1 },
    { label: '2 consecutive reconnects before delayed GET resolves', reconnectCount: 2 },
  ])(
    'does not blacklist a post-reset turn after $label when delayed GET snapshot arrives mid-turn (028)',
    async ({ reconnectCount }) => {
      vi.mocked(getConversationOrNull).mockResolvedValue(null);
      const initialUsageDeferred = deferred<{ used?: number; size?: number | null } | null>();
      const reconcileUsageDeferred = deferred<{ used?: number; size?: number | null } | null>();
      getUsageInvokeMock
        .mockReturnValueOnce(initialUsageDeferred.promise)
        .mockReturnValueOnce(reconcileUsageDeferred.promise);

      const conversationId = `conv-lead-reconnect-${reconnectCount}`;
      const { result, rerender } = renderHook(
        ({ epoch, autoIdleAt }: { epoch?: number; autoIdleAt?: number | null }) =>
          useAcpMessage(conversationId, {
            contextResetEpoch: epoch,
            lastAutoIdleResetAtMs: autoIdleAt,
          }),
        { initialProps: { epoch: 0, autoIdleAt: null as number | null } }
      );

      await waitFor(() => {
        expect(getUsageInvokeMock).toHaveBeenCalledTimes(1);
      });

      // Pre-disconnect turn using real AionCore stream_relay.rs:1048-1057 shape
      // (carries turn_id, omits created_at and context_reset_epoch).
      act(() => {
        responseStreamHandlerRef.current?.({
          conversation_id: conversationId,
          msg_id: 'msg-old-1',
          turn_id: 'turn_old_01',
          type: 'acp_context_usage',
          data: { used: 84_000, size: 200_000 },
          hidden: false,
        } as unknown as IResponseMessage);
      });
      expect(result.current.tokenUsage).toEqual({ total_tokens: 84_000 });

      // WS disconnects (server performs auto-idle reset to epoch=1 while offline), then WS reconnects (#1).
      // Reconnect GET /api/teams/{id} is still in flight, so props stay at epoch=0.
      act(() => {
        realtimeReconnectedHandlerRef.current?.({ timestamp: Date.now() });
      });

      // A brand-new post-reset turn starts and streams usage 1000 BEFORE the delayed reconnect GET resolves.
      act(() => {
        responseStreamHandlerRef.current?.({
          conversation_id: conversationId,
          msg_id: 'msg-new-1',
          turn_id: 'turn_post_reset_1',
          type: 'start',
          data: {},
          hidden: false,
        } as unknown as IResponseMessage);
        responseStreamHandlerRef.current?.({
          conversation_id: conversationId,
          msg_id: 'msg-new-1',
          turn_id: 'turn_post_reset_1',
          type: 'acp_context_usage',
          data: { used: 1_000, size: 200_000 },
          hidden: false,
        } as unknown as IResponseMessage);
      });
      expect(result.current.tokenUsage).toEqual({ total_tokens: 1_000 });
      expect(result.current.context_limit).toBe(200_000);

      // In the 2-reconnect case, the network drops and reconnects again BEFORE the delayed
      // GET /api/teams/{id} resolves; this must NOT advance the unconfirmed boundary and
      // misclassify `turn_post_reset_1` as pre-reset.
      for (let extraReconnect = 1; extraReconnect < reconnectCount; extraReconnect += 1) {
        act(() => {
          realtimeReconnectedHandlerRef.current?.({ timestamp: Date.now() + extraReconnect });
        });
      }

      // Delayed reconnect GET /api/teams/{id} resolves with epoch=1 + auto-idle receipt.
      rerender({ epoch: 1, autoIdleAt: 1_760_000_100_000 });

      // Pre-reset in-flight HTTP response MUST still be blocked from backfilling 84_000.
      await act(async () => {
        initialUsageDeferred.resolve({ used: 84_000, size: 200_000 });
        await initialUsageDeferred.promise;
      });
      expect(result.current.tokenUsage).not.toEqual({ total_tokens: 84_000 });
      expect(result.current.tokenUsage).toBeNull();

      // Late frame from the pre-disconnect turn MUST still be blocked.
      act(() => {
        responseStreamHandlerRef.current?.({
          conversation_id: conversationId,
          msg_id: 'msg-old-1',
          turn_id: 'turn_old_01',
          type: 'acp_context_usage',
          data: { used: 85_000, size: 200_000 },
          hidden: false,
        } as unknown as IResponseMessage);
      });
      expect(result.current.tokenUsage).toBeNull();

      // Ambiguous post-reconnect boundary triggered an authoritative /usage reconciliation.
      expect(getUsageInvokeMock).toHaveBeenCalledTimes(2);
      await act(async () => {
        reconcileUsageDeferred.resolve({ used: 1_000, size: 200_000 });
        await reconcileUsageDeferred.promise;
      });
      expect(result.current.tokenUsage).toEqual({ total_tokens: 1_000 });
      expect(result.current.context_limit).toBe(200_000);

      // Subsequent frame (2000) of the SAME live turn `turn_post_reset_1` MUST NOT be blacklisted!
      act(() => {
        responseStreamHandlerRef.current?.({
          conversation_id: conversationId,
          msg_id: 'msg-new-1',
          turn_id: 'turn_post_reset_1',
          type: 'acp_context_usage',
          data: { used: 2_000, size: 200_000 },
          hidden: false,
        } as unknown as IResponseMessage);
      });
      expect(result.current.tokenUsage).toEqual({ total_tokens: 2_000 });
      expect(result.current.context_limit).toBe(200_000);
    }
  );

  it.each([
    {
      label: '1 reconnect after prior normal blip (initial teamSnapshotSeq=1)',
      initialSnapshotSeq: 1 as number | undefined,
      blipSnapshotSeq: 2,
      resetSnapshotSeq: 3,
      reconnectCount: 1,
    },
    {
      label: '2 consecutive reconnects after prior normal blip (initial teamSnapshotSeq=1)',
      initialSnapshotSeq: 1 as number | undefined,
      blipSnapshotSeq: 2,
      resetSnapshotSeq: 3,
      reconnectCount: 2,
    },
    {
      label: '1 reconnect after prior normal blip when teamSnapshotSeq starts omitted',
      initialSnapshotSeq: undefined as number | undefined,
      blipSnapshotSeq: 1,
      resetSnapshotSeq: 2,
      reconnectCount: 1,
    },
  ])(
    'clears pending reconnect boundary on same-epoch teamSnapshotSeq advance so later offline reset blocks old turn 85000 and old HTTP 84000 while keeping post-reset turn 2000 ($label) (028)',
    async ({ initialSnapshotSeq, blipSnapshotSeq, resetSnapshotSeq, reconnectCount }) => {
      vi.mocked(getConversationOrNull).mockResolvedValue(null);
      const preResetHttpUsageDeferred = deferred<{ used?: number; size?: number | null } | null>();
      const reconcileUsageDeferred = deferred<{ used?: number; size?: number | null } | null>();
      getUsageInvokeMock
        .mockReturnValueOnce(preResetHttpUsageDeferred.promise)
        .mockReturnValueOnce(reconcileUsageDeferred.promise);

      const conversationId = `conv-lead-blip-reset-${initialSnapshotSeq ?? 'none'}-${reconnectCount}`;
      const { result, rerender } = renderHook(
        ({ epoch, autoIdleAt, snapshotSeq }: { epoch?: number; autoIdleAt?: number | null; snapshotSeq?: number }) =>
          useAcpMessage(conversationId, {
            contextResetEpoch: epoch,
            lastAutoIdleResetAtMs: autoIdleAt,
            teamSnapshotSeq: snapshotSeq,
          }),
        {
          initialProps: {
            epoch: 0,
            autoIdleAt: null as number | null,
            snapshotSeq: initialSnapshotSeq,
          },
        }
      );

      await waitFor(() => {
        expect(getUsageInvokeMock).toHaveBeenCalledTimes(1);
      });

      // 1. Prior normal network blip: WS reconnects (#1), then GET /api/teams/{id} succeeds with
      //    the SAME epoch=0 and increments teamSnapshotSeq. This MUST clear the pending reconnect boundary.
      act(() => {
        realtimeReconnectedHandlerRef.current?.({ timestamp: Date.now() });
      });
      rerender({ epoch: 0, autoIdleAt: null, snapshotSeq: blipSnapshotSeq });

      // 2. Normal post-blip turn starts and streams 84_000 tokens (real stream_relay.rs shape: no epoch/created_at).
      act(() => {
        responseStreamHandlerRef.current?.({
          conversation_id: conversationId,
          msg_id: 'msg-old-after-blip',
          turn_id: 'turn_old_after_blip',
          type: 'acp_context_usage',
          data: { used: 84_000, size: 200_000 },
          hidden: false,
        } as unknown as IResponseMessage);
      });
      expect(result.current.tokenUsage).toEqual({ total_tokens: 84_000 });

      // 3. Real offline auto-idle reset occurs while disconnected, then WS reconnects (#2).
      //    Delayed GET /api/teams/{id} has NOT resolved yet, so props stay at epoch=0 / blipSnapshotSeq.
      act(() => {
        realtimeReconnectedHandlerRef.current?.({ timestamp: Date.now() + 10 });
      });

      // Post-reset turn starts and streams 1_000 BEFORE delayed team snapshot resolves.
      act(() => {
        responseStreamHandlerRef.current?.({
          conversation_id: conversationId,
          msg_id: 'msg-new-1',
          turn_id: 'turn_post_reset_1',
          type: 'start',
          data: {},
          hidden: false,
        } as unknown as IResponseMessage);
        responseStreamHandlerRef.current?.({
          conversation_id: conversationId,
          msg_id: 'msg-new-1',
          turn_id: 'turn_post_reset_1',
          type: 'acp_context_usage',
          data: { used: 1_000, size: 200_000 },
          hidden: false,
        } as unknown as IResponseMessage);
      });
      expect(result.current.tokenUsage).toEqual({ total_tokens: 1_000 });

      // Unrelated parent re-render with unchanged teamSnapshotSeq MUST NOT clear the pending boundary.
      rerender({ epoch: 0, autoIdleAt: null, snapshotSeq: blipSnapshotSeq });

      // In the 2-reconnect variant, another reconnect happens before the delayed GET settles;
      // the unconfirmed boundary must stay pinned to the first post-offline reconnect (#2).
      for (let extraReconnect = 1; extraReconnect < reconnectCount; extraReconnect += 1) {
        act(() => {
          realtimeReconnectedHandlerRef.current?.({ timestamp: Date.now() + 10 + extraReconnect });
        });
      }

      // 4. Delayed team snapshot finally resolves with epoch=1 + auto-idle receipt + next teamSnapshotSeq.
      rerender({ epoch: 1, autoIdleAt: 1_760_000_100_000, snapshotSeq: resetSnapshotSeq });

      // Pre-reset in-flight HTTP /usage (84_000) MUST be rejected.
      await act(async () => {
        preResetHttpUsageDeferred.resolve({ used: 84_000, size: 200_000 });
        await preResetHttpUsageDeferred.promise;
      });
      expect(result.current.tokenUsage).toBeNull();

      // Late WS frame from pre-offline old turn (85_000) MUST be blocked (not leak past 1 < 1).
      act(() => {
        responseStreamHandlerRef.current?.({
          conversation_id: conversationId,
          msg_id: 'msg-old-late-1',
          turn_id: 'turn_old_after_blip',
          type: 'acp_context_usage',
          data: { used: 85_000, size: 200_000 },
          hidden: false,
        } as unknown as IResponseMessage);
      });
      expect(result.current.tokenUsage).toBeNull();

      // Reconciliation /usage restores post-reset 1_000.
      expect(getUsageInvokeMock).toHaveBeenCalledTimes(2);
      await act(async () => {
        reconcileUsageDeferred.resolve({ used: 1_000, size: 200_000 });
        await reconcileUsageDeferred.promise;
      });
      expect(result.current.tokenUsage).toEqual({ total_tokens: 1_000 });
      expect(result.current.context_limit).toBe(200_000);

      // Even after /usage reconciles to 1_000, another late frame (85_000) from the old turn MUST NOT overwrite 1_000.
      act(() => {
        responseStreamHandlerRef.current?.({
          conversation_id: conversationId,
          msg_id: 'msg-old-late-2',
          turn_id: 'turn_old_after_blip',
          type: 'acp_context_usage',
          data: { used: 85_000, size: 200_000 },
          hidden: false,
        } as unknown as IResponseMessage);
      });
      expect(result.current.tokenUsage).toEqual({ total_tokens: 1_000 });

      // Subsequent frame (2_000) from the active post-reset turn MUST still be accepted.
      act(() => {
        responseStreamHandlerRef.current?.({
          conversation_id: conversationId,
          msg_id: 'msg-new-2',
          turn_id: 'turn_post_reset_1',
          type: 'acp_context_usage',
          data: { used: 2_000, size: 200_000 },
          hidden: false,
        } as unknown as IResponseMessage);
      });
      expect(result.current.tokenUsage).toEqual({ total_tokens: 2_000 });
      expect(result.current.context_limit).toBe(200_000);
    }
  );

  it('clears the unconfirmed reconnect boundary once a reset is confirmed so a later offline reset still blocks prior turns (028)', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);
    getUsageInvokeMock
      .mockResolvedValueOnce(null)
      .mockResolvedValueOnce({ used: 1_000, size: 200_000 })
      .mockResolvedValueOnce({ used: 500, size: 200_000 });

    const { result, rerender } = renderHook(
      ({ epoch, autoIdleAt }: { epoch?: number; autoIdleAt?: number | null }) =>
        useAcpMessage('conv-lead-reconnect-cycle2', {
          contextResetEpoch: epoch,
          lastAutoIdleResetAtMs: autoIdleAt,
        }),
      { initialProps: { epoch: 0, autoIdleAt: null as number | null } }
    );

    await waitFor(() => {
      expect(getUsageInvokeMock).toHaveBeenCalledTimes(1);
    });

    // Cycle 1: 2 consecutive reconnects before GET confirms epoch=1 -> turn_epoch1 survives.
    act(() => {
      realtimeReconnectedHandlerRef.current?.({ timestamp: Date.now() });
      responseStreamHandlerRef.current?.({
        conversation_id: 'conv-lead-reconnect-cycle2',
        msg_id: 'msg-e1',
        turn_id: 'turn_epoch1',
        type: 'acp_context_usage',
        data: { used: 1_000, size: 200_000 },
        hidden: false,
      } as unknown as IResponseMessage);
      realtimeReconnectedHandlerRef.current?.({ timestamp: Date.now() + 1 });
    });
    rerender({ epoch: 1, autoIdleAt: 1_760_000_100_000 });
    await waitFor(() => {
      expect(result.current.tokenUsage).toEqual({ total_tokens: 1_000 });
    });

    // Cycle 2: a subsequent offline reset (epoch=2) happens after another reconnect.
    // Because Cycle 1 consumed its unconfirmed boundary, reconnect #3 starts a fresh boundary
    // that blocks late frames from `turn_epoch1` while keeping `turn_epoch2` alive.
    act(() => {
      realtimeReconnectedHandlerRef.current?.({ timestamp: Date.now() + 2 });
      responseStreamHandlerRef.current?.({
        conversation_id: 'conv-lead-reconnect-cycle2',
        msg_id: 'msg-e2',
        turn_id: 'turn_epoch2',
        type: 'acp_context_usage',
        data: { used: 500, size: 200_000 },
        hidden: false,
      } as unknown as IResponseMessage);
    });
    rerender({ epoch: 2, autoIdleAt: 1_760_000_200_000 });

    act(() => {
      responseStreamHandlerRef.current?.({
        conversation_id: 'conv-lead-reconnect-cycle2',
        msg_id: 'msg-e1-late',
        turn_id: 'turn_epoch1',
        type: 'acp_context_usage',
        data: { used: 99_000, size: 200_000 },
        hidden: false,
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toBeNull();

    act(() => {
      responseStreamHandlerRef.current?.({
        conversation_id: 'conv-lead-reconnect-cycle2',
        msg_id: 'msg-e2',
        turn_id: 'turn_epoch2',
        type: 'acp_context_usage',
        data: { used: 900, size: 200_000 },
        hidden: false,
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 900 });
  });

  it('keeps live turn frame 2000 intact when it lands before reconciliation getUsage settles and even without realtime.reconnected (028)', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);
    const reconcileDeferred = deferred<{ used?: number; size?: number | null } | null>();
    getUsageInvokeMock.mockResolvedValueOnce(null).mockReturnValueOnce(reconcileDeferred.promise);

    const { result, rerender } = renderHook(
      ({ epoch, autoIdleAt }: { epoch?: number; autoIdleAt?: number | null }) =>
        useAcpMessage('conv-lead-reconnect-fast', {
          contextResetEpoch: epoch,
          lastAutoIdleResetAtMs: autoIdleAt,
        }),
      { initialProps: { epoch: 0, autoIdleAt: null as number | null } }
    );

    await waitFor(() => {
      expect(getUsageInvokeMock).toHaveBeenCalledTimes(1);
    });

    // Post-reset turn frame 1000 arrives before delayed GET /teams/{id} settles (no realtime.reconnected emitted).
    act(() => {
      responseStreamHandlerRef.current?.({
        conversation_id: 'conv-lead-reconnect-fast',
        msg_id: 'msg-fast-1',
        turn_id: 'turn_fast_1',
        type: 'acp_context_usage',
        data: { used: 1_000, size: 200_000 },
        hidden: false,
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 1_000 });

    // Delayed GET resolves with epoch=1 + auto-idle receipt; turn_fast_1 is ambiguous so it is NOT blacklisted
    // and triggers reconciliation getUsage.
    rerender({ epoch: 1, autoIdleAt: 1_760_000_100_000 });
    expect(getUsageInvokeMock).toHaveBeenCalledTimes(2);

    // Frame 2000 of the same turn lands BEFORE reconciliation getUsage resolves.
    act(() => {
      responseStreamHandlerRef.current?.({
        conversation_id: 'conv-lead-reconnect-fast',
        msg_id: 'msg-fast-1',
        turn_id: 'turn_fast_1',
        type: 'acp_context_usage',
        data: { used: 2_000, size: 200_000 },
        hidden: false,
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 2_000 });
    expect(result.current.context_limit).toBe(200_000);

    // Slower reconciliation snapshot (1000) resolves afterwards and MUST NOT clobber fresher 2000.
    await act(async () => {
      reconcileDeferred.resolve({ used: 1_000, size: 200_000 });
      await reconcileDeferred.promise;
    });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 2_000 });
    expect(result.current.context_limit).toBe(200_000);
  });

  it('deduplicates multi-channel signals for the same reset so an already-started post-reset turn is never wiped (028)', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);
    const { result, rerender } = renderHook(
      ({ epoch, autoIdleAt }: { epoch?: number; autoIdleAt?: number | null }) =>
        useAcpMessage('conv-lead-dedupe', {
          contextResetEpoch: epoch,
          lastAutoIdleResetAtMs: autoIdleAt,
        }),
      { initialProps: { epoch: 0, autoIdleAt: null as number | null } }
    );

    await waitFor(() => {
      expect(result.current.hasHydratedRunningState).toBe(true);
    });

    // Establish pre-reset usage then receive live in-band `acp_context_usage { reset: true }`
    // (real AionCore context_reset.rs:239-251 shape: no epoch, no created_at).
    act(() => {
      responseStreamHandlerRef.current?.({
        conversation_id: 'conv-lead-dedupe',
        msg_id: 'u-old',
        turn_id: 'turn_before_reset',
        type: 'acp_context_usage',
        data: { used: 55_000, size: 200_000 },
        hidden: false,
      } as unknown as IResponseMessage);
      responseStreamHandlerRef.current?.({
        conversation_id: 'conv-lead-dedupe',
        msg_id: '',
        turn_id: '',
        type: 'acp_context_usage',
        data: { used: 0, size: null, reset: true },
        hidden: false,
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toBeNull();

    // New turn immediately starts after the live reset frame and reports 1000 tokens.
    act(() => {
      responseStreamHandlerRef.current?.({
        conversation_id: 'conv-lead-dedupe',
        msg_id: 'u-new',
        turn_id: 'turn_after_reset',
        type: 'acp_context_usage',
        data: { used: 1_000, size: 200_000 },
        hidden: false,
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 1_000 });

    // Trailing team_system text notice and governance props for THAT SAME reset arrive later:
    // neither may wipe the active post-reset turn or blacklist its turn_id.
    act(() => {
      responseStreamHandlerRef.current?.({
        conversation_id: 'conv-lead-dedupe',
        msg_id: 'sys-dedupe-1',
        type: 'text',
        data: {
          content: JSON.stringify({
            kind: 'context_reset',
            member_name: 'AGY Leader',
            runtime_status: 'dormant',
            last_auto_idle_reset: {
              reset_at_ms: 1_760_000_500_000,
              idle_hours: 12,
              reason: 'idle_timeout',
            },
          }),
          teammate_message: true,
          sender_name: 'team_system',
          sender_backend: null,
          sender_conversation_id: null,
        },
        position: 'left',
        status: 'finish',
        hidden: false,
        replace: true,
      } as unknown as IResponseMessage);
    });
    rerender({ epoch: 1, autoIdleAt: 1_760_000_500_000 });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 1_000 });
    expect(result.current.running).toBe(false);

    // Same turn updates to 2000 cleanly; old pre-reset turn remains blocked.
    act(() => {
      responseStreamHandlerRef.current?.({
        conversation_id: 'conv-lead-dedupe',
        msg_id: 'u-old',
        turn_id: 'turn_before_reset',
        type: 'acp_context_usage',
        data: { used: 56_000, size: 200_000 },
        hidden: false,
      } as unknown as IResponseMessage);
      responseStreamHandlerRef.current?.({
        conversation_id: 'conv-lead-dedupe',
        msg_id: 'u-new',
        turn_id: 'turn_after_reset',
        type: 'acp_context_usage',
        data: { used: 2_000, size: 200_000 },
        hidden: false,
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 2_000 });
  });

  it('clears usage on real AionCore type="text" team_system auto-idle notice while keeping running=false, blocks spoofing, and ignores duplicates (028)', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);
    const { result } = renderHook(() => useAcpMessage('conv-lead-2'));

    await waitFor(() => {
      expect(result.current.hasHydratedRunningState).toBe(true);
    });
    expect(result.current.running).toBe(false);

    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: { used: 42_000, size: 200_000 },
        msg_id: 'u-1',
        created_at: 1_760_000_000_000,
        conversation_id: 'conv-lead-2',
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 42_000 });

    const autoIdleNoticeJson = JSON.stringify({
      kind: 'context_reset',
      member_name: 'AGY Leader',
      runtime_status: 'dormant',
      last_auto_idle_reset: {
        reset_at_ms: 1_760_000_500_000,
        idle_hours: 12,
        reason: 'idle_timeout',
      },
    });

    // 1. Spoofed ordinary teammate named "team_system" carrying sender_backend / sender_conversation_id
    //    must NEVER clear the ring or flip running=true.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'text',
        data: {
          content: autoIdleNoticeJson,
          teammate_message: true,
          sender_name: 'team_system',
          sender_backend: 'codex',
          sender_conversation_id: 'conv-worker-spoof',
        },
        position: 'left',
        status: 'finish',
        hidden: false,
        replace: true,
        msg_id: 'spoof-text-1',
        conversation_id: 'conv-lead-2',
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 42_000 });
    expect(result.current.context_limit).toBe(200_000);
    expect(result.current.running).toBe(false);

    // 2. Real AionCore `insert_raw_message` + `team_system_visible` flat `type="text"` payload
    //    clears the ring, merges the normalized chatLib message, and keeps running=false.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'text',
        data: {
          content: autoIdleNoticeJson,
          teammate_message: true,
          sender_name: 'team_system',
          sender_backend: null,
          sender_conversation_id: null,
        },
        position: 'left',
        status: 'finish',
        hidden: false,
        replace: true,
        msg_id: 'sys-idle-text-1',
        conversation_id: 'conv-lead-2',
      } as unknown as IResponseMessage);
    });

    expect(result.current.tokenUsage).toBeNull();
    expect(result.current.context_limit).toBe(0);
    expect(result.current.running).toBe(false);
    expect(addOrUpdateMessageMock).toHaveBeenLastCalledWith(
      expect.objectContaining({
        type: 'text',
        msg_id: 'sys-idle-text-1',
        position: 'left',
        status: 'finish',
        content: expect.objectContaining({
          content: autoIdleNoticeJson,
          teammateMessage: true,
          senderName: 'team_system',
          replace: true,
        }),
      })
    );

    // 3. A new active turn starts and reports 3_200 tokens. A duplicate system notice with the
    //    same reset_at_ms must NOT wipe the live turn or flip running.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: { used: 3_200, size: 200_000 },
        msg_id: 'u-live-post',
        turn_id: 'turn_post_notice',
        conversation_id: 'conv-lead-2',
      } as unknown as IResponseMessage);
      responseStreamHandlerRef.current?.({
        type: 'text',
        data: {
          content: autoIdleNoticeJson,
          teammate_message: true,
          sender_name: 'team_system',
          sender_backend: null,
          sender_conversation_id: null,
        },
        position: 'left',
        status: 'finish',
        hidden: false,
        replace: true,
        msg_id: 'sys-idle-text-dup',
        conversation_id: 'conv-lead-2',
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 3_200 });
    expect(result.current.context_limit).toBe(200_000);
    expect(result.current.running).toBe(false);
  });

  it('clears usage when an authoritative team_system auto-idle notice arrives over legacy teammate_message and blocks spoofed teammate_message (028)', async () => {
    vi.mocked(getConversationOrNull).mockResolvedValue(null);
    const { result } = renderHook(() => useAcpMessage('conv-lead-legacy'));

    await waitFor(() => {
      expect(result.current.hasHydratedRunningState).toBe(true);
    });

    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'acp_context_usage',
        data: { used: 42_000, size: 200_000 },
        msg_id: 'u-1',
        created_at: 1_760_000_000_000,
        conversation_id: 'conv-lead-legacy',
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 42_000 });

    const payloadContent = JSON.stringify({
      kind: 'context_reset',
      member_name: 'AGY Leader',
      runtime_status: 'dormant',
      last_auto_idle_reset: {
        reset_at_ms: 1_760_000_500_000,
        idle_hours: 12,
        reason: 'idle_timeout',
      },
    });

    // Spoofed teammate_message with sender_conversation_id must be ignored for reset.
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'teammate_message',
        data: {
          id: 'spoof-tm-1',
          type: 'text',
          msg_id: 'spoof-tm-1',
          conversation_id: 'conv-lead-legacy',
          position: 'left',
          status: 'finish',
          content: {
            content: payloadContent,
            teammate_message: true,
            sender_name: 'team_system',
            sender_conversation_id: 'conv-spoof-member',
          },
        },
        msg_id: 'spoof-tm-1',
        conversation_id: 'conv-lead-legacy',
      } as unknown as IResponseMessage);
    });
    expect(result.current.tokenUsage).toEqual({ total_tokens: 42_000 });

    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'teammate_message',
        data: {
          id: 'sys-idle-1',
          type: 'text',
          msg_id: 'sys-idle-1',
          conversation_id: 'conv-lead-legacy',
          position: 'left',
          status: 'finish',
          content: {
            content: payloadContent,
            teammate_message: true,
            sender_name: 'team_system',
          },
        },
        msg_id: 'sys-idle-1',
        conversation_id: 'conv-lead-legacy',
      } as unknown as IResponseMessage);
    });

    expect(result.current.tokenUsage).toBeNull();
    expect(result.current.context_limit).toBe(0);
    expect(result.current.running).toBe(false);
  });

  it('forwards authoritative started_at/completed_at/duration on thinking done and empty-delta content close frames without reviving running (029)', async () => {
    const { result } = renderHook(() => useAcpMessage('conv-timing-1'));
    await waitFor(() => {
      expect(responseStreamHandlerRef.current).toBeDefined();
    });

    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'start',
        data: null,
        msg_id: 'turn-1',
        conversation_id: 'conv-timing-1',
        created_at: 10_000,
      });
      responseStreamHandlerRef.current?.({
        type: 'thinking',
        data: { content: 'planning...', status: 'thinking', started_at: 10_000 },
        msg_id: 'think-1',
        conversation_id: 'conv-timing-1',
        created_at: 10_000,
      });
      responseStreamHandlerRef.current?.({
        type: 'thinking',
        data: {
          content: '',
          status: 'done',
          duration: 2_400,
          duration_ms: 2_400,
          started_at: 10_000,
          completed_at: 12_400,
        },
        msg_id: 'think-1',
        conversation_id: 'conv-timing-1',
        created_at: 10_000,
      });
    });

    const thinkingDoneCall = addOrUpdateMessageMock.mock.calls.find(
      ([msg]) => msg?.type === 'thinking' && msg?.content?.status === 'done'
    )?.[0];
    expect(thinkingDoneCall).toMatchObject({
      type: 'thinking',
      msg_id: 'think-1',
      created_at: 10_000,
      content: {
        status: 'done',
        duration: 2_400,
        started_at: 10_000,
        completed_at: 12_400,
      },
    });

    // Empty-delta content close frame carries started_at/completed_at and finish status
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'finish',
        data: null,
        msg_id: 'turn-1',
        conversation_id: 'conv-timing-1',
        created_at: 15_000,
      });
      responseStreamHandlerRef.current?.({
        type: 'content',
        data: { content: '', started_at: 13_000, completed_at: 15_000 },
        msg_id: 'seg-1',
        status: 'finish',
        conversation_id: 'conv-timing-1',
        created_at: 13_000,
      });
    });

    const closeCall = addOrUpdateMessageMock.mock.calls.find(
      ([msg]) => msg?.type === 'text' && msg?.msg_id === 'seg-1'
    )?.[0];
    expect(closeCall).toMatchObject({
      type: 'text',
      msg_id: 'seg-1',
      status: 'finish',
      created_at: 13_000,
      content: {
        content: '',
        started_at: 13_000,
        completed_at: 15_000,
      },
    });
    expect(result.current.running).toBe(false);
  });

  it('does not prematurely freeze active thinking on side-channel plan updates so live duration matches reload (029 B2)', async () => {
    const { buildMessageIndex, composeMessageWithIndex } = await vi.importActual<
      typeof import('@/renderer/pages/conversation/Messages/hooks')
    >('@/renderer/pages/conversation/Messages/hooks');
    const { getThinkingMessageTiming } = await import('@/renderer/utils/chat/messageTime');

    renderHook(() => useAcpMessage('conv-b2-plan'));
    await waitFor(() => {
      expect(responseStreamHandlerRef.current).toBeDefined();
    });

    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'thinking',
        data: { content: 'analyzing...', status: 'thinking', started_at: 10_000 },
        msg_id: 'think-b2',
        conversation_id: 'conv-b2-plan',
        created_at: 10_000,
      });
      responseStreamHandlerRef.current?.({
        type: 'plan',
        data: { session_id: 's1', entries: [{ content: 'Plan step', status: 'in_progress' }] },
        msg_id: 'turn-b2',
        turn_id: 'turn-b2',
        conversation_id: 'conv-b2-plan',
        created_at: 12_000,
      });
    });

    // Plan must NOT emit a synthetic thinking done frame
    const doneAfterPlan = addOrUpdateMessageMock.mock.calls.filter(
      ([msg]) => msg?.type === 'thinking' && msg?.content?.status === 'done'
    );
    expect(doneAfterPlan).toHaveLength(0);

    // Server emits authoritative done at 18_000 (8s total)
    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'thinking',
        data: {
          content: '',
          status: 'done',
          duration: 8_000,
          duration_ms: 8_000,
          started_at: 10_000,
          completed_at: 18_000,
        },
        msg_id: 'think-b2',
        conversation_id: 'conv-b2-plan',
        created_at: 10_000,
      });
    });

    let liveList: TMessage[] = [];
    const index = buildMessageIndex(liveList);
    for (const [emitted] of addOrUpdateMessageMock.mock.calls) {
      liveList = composeMessageWithIndex(emitted, liveList, index);
    }

    const liveThinking = liveList.find((m) => m.type === 'thinking') as Extract<TMessage, { type: 'thinking' }>;
    expect(liveThinking).toBeDefined();
    const liveTiming = getThinkingMessageTiming(liveThinking);
    expect(liveTiming).toEqual({
      startedAt: 10_000,
      completedAt: 18_000,
      durationMs: 8_000,
      isRunning: false,
    });

    // Reloaded persisted row matches live result (8s)
    const reloadedTiming = getThinkingMessageTiming({
      id: 'think-b2',
      msg_id: 'think-b2',
      conversation_id: 'conv-b2-plan',
      type: 'thinking',
      position: 'left',
      created_at: 10_000,
      content: {
        content: 'analyzing...',
        status: 'done',
        duration: 8_000,
        started_at: 10_000,
        completed_at: 18_000,
      },
    });
    expect(liveTiming).toEqual(reloadedTiming);
  });

  it('still closes active thinking on finish fallback when server omits thinking done after plan (029 B2)', async () => {
    renderHook(() => useAcpMessage('conv-b2-fallback'));
    await waitFor(() => {
      expect(responseStreamHandlerRef.current).toBeDefined();
    });

    act(() => {
      responseStreamHandlerRef.current?.({
        type: 'thinking',
        data: { content: 'reasoning...', status: 'thinking', started_at: 10_000 },
        msg_id: 'think-fallback',
        conversation_id: 'conv-b2-fallback',
        created_at: 10_000,
      });
      responseStreamHandlerRef.current?.({
        type: 'plan',
        data: { session_id: 's1', entries: [{ content: 'Plan step', status: 'in_progress' }] },
        msg_id: 'turn-b2-fallback',
        turn_id: 'turn-b2-fallback',
        conversation_id: 'conv-b2-fallback',
        created_at: 12_000,
      });
      responseStreamHandlerRef.current?.({
        type: 'finish',
        data: null,
        msg_id: 'turn-b2-fallback',
        conversation_id: 'conv-b2-fallback',
        created_at: 18_000,
      });
    });

    const doneCalls = addOrUpdateMessageMock.mock.calls.filter(
      ([msg]) => msg?.type === 'thinking' && msg?.content?.status === 'done'
    );
    expect(doneCalls).toHaveLength(1);
    expect(doneCalls[0]?.[0]).toMatchObject({
      type: 'thinking',
      msg_id: 'think-fallback',
      created_at: 10_000,
      content: {
        status: 'done',
        duration: 8_000,
        started_at: 10_000,
        completed_at: 18_000,
      },
    });
  });
});

describe('tokenUsageFromAcpUsage', () => {
  it('maps used, cost, and _meta breakdown from a UsageUpdate payload', () => {
    const usage = tokenUsageFromAcpUsage({
      used: 14_118,
      cost: { amount: 0.42, currency: 'USD' },
      _meta: {
        input_tokens: 14_088,
        output_tokens: 30,
        cached_read_tokens: 14_080,
        not_a_counter: 'ignore-me',
      },
    });

    expect(usage.total_tokens).toBe(14_118);
    expect(usage.cost).toEqual({ amount: 0.42, currency: 'USD' });
    expect(usage.breakdown).toEqual({
      input_tokens: 14_088,
      output_tokens: 30,
      cached_read_tokens: 14_080,
    });
  });

  it('omits cost and breakdown when the payload carries neither', () => {
    const usage = tokenUsageFromAcpUsage({ used: 12_600 });
    expect(usage).toEqual({ total_tokens: 12_600 });
  });

  it('drops a zero-amount cost as unreported', () => {
    const usage = tokenUsageFromAcpUsage({ used: 10, cost: { amount: 0, currency: 'USD' } });
    expect(usage.cost).toBeUndefined();
  });
});
