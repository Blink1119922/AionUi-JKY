/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { BackendHttpError } from '@/common/adapter/httpBridge';
import type { ConversationTurnsResponse } from '@/common/adapter/ipcBridge';
import type { TMessage } from '@/common/chat/chatLib';
import { act, renderHook, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const loadConversationTurns = vi.fn();
const loadAllConversationMessagesPaged = vi.fn();

vi.mock('@/renderer/utils/chat/messagePagination', () => ({
  loadConversationTurns: (...args: unknown[]) => loadConversationTurns(...args),
  loadAllConversationMessagesPaged: (...args: unknown[]) => loadAllConversationMessagesPaged(...args),
}));

const { useConversationAnchors } =
  await import('@/renderer/pages/conversation/Messages/anchorRail/useConversationAnchors');

/** Builds one user/assistant turn pair. */
const turnMessages = (n: number, conversationId = 'c1', answer = `answer ${n}`): TMessage[] =>
  [
    {
      id: `u-${n}`,
      msg_id: `u-${n}`,
      conversation_id: conversationId,
      type: 'text',
      position: 'right',
      created_at: n * 2,
      content: { content: `question ${n}` },
    },
    ...(answer
      ? [
          {
            id: `a-${n}`,
            msg_id: `a-${n}`,
            conversation_id: conversationId,
            type: 'text',
            position: 'left',
            created_at: n * 2 + 1,
            content: { content: answer },
          },
        ]
      : []),
  ] as unknown as TMessage[];

const liveHistory = (count: number, conversationId = 'c1') =>
  Array.from({ length: count }, (_, i) => turnMessages(i + 1, conversationId)).flat();

const turnsResponse = (count: number, options?: { lastTurnAnswer?: string }): ConversationTurnsResponse => ({
  items: Array.from({ length: count }, (_, i) => {
    const n = i + 1;
    const isLast = n === count;
    return {
      index: n,
      message_id: `u-${n}`,
      msg_id: `u-${n}`,
      created_at: n * 2,
      question: `question ${n}`,
      answer: isLast && options?.lastTurnAnswer !== undefined ? options.lastTurnAnswer : `answer ${n}`,
    };
  }),
  total: count,
});

describe('useConversationAnchors', () => {
  beforeEach(() => {
    loadConversationTurns.mockReset();
    loadAllConversationMessagesPaged.mockReset();
  });

  it('covers the whole history via /turns even when the chat area has only paged in the tail', async () => {
    loadConversationTurns.mockResolvedValue(turnsResponse(40));
    const paged = liveHistory(40).slice(-4); // chat area holds the last 2 turns

    const { result } = renderHook(() => useConversationAnchors('c1', paged));

    await waitFor(() => expect(result.current).toHaveLength(40));
    expect(result.current[0]?.question).toContain('question 1');
    expect(result.current[39]?.question).toContain('question 40');
    expect(loadConversationTurns).toHaveBeenCalledTimes(1);
    expect(loadConversationTurns).toHaveBeenCalledWith('c1');
    expect(loadAllConversationMessagesPaged).not.toHaveBeenCalled();
  });

  it('merges newly sent live turns and refreshes the latest turn answer on top of long history', async () => {
    // 40 historical turns where turn 40 has no answer yet; memory holds only tail turns 39..40.
    loadConversationTurns.mockResolvedValue(turnsResponse(40, { lastTurnAnswer: '' }));
    const tailOnly = [...turnMessages(39), ...turnMessages(40, 'c1', '')];

    const { result, rerender } = renderHook(({ live }) => useConversationAnchors('c1', live), {
      initialProps: { live: tailOnly },
    });

    await waitFor(() => expect(result.current).toHaveLength(40));
    expect(result.current[39]?.answer).toBe('');

    // Reply arrives for turn 40, and user sends turn 41 (live length is 3 < history 40!).
    rerender({
      live: [...turnMessages(39), ...turnMessages(40, 'c1', 'fresh reply 40'), ...turnMessages(41, 'c1', 'reply 41')],
    });

    await waitFor(() => expect(result.current).toHaveLength(41));
    expect(result.current[39]?.answer).toBe('fresh reply 40');
    expect(result.current[40]).toMatchObject({
      index: 41,
      question: 'question 41',
      answer: 'reply 41',
      messageId: 'u-41',
    });
    expect(loadConversationTurns).toHaveBeenCalledTimes(1);
  });

  it('emits zero requests when disabled and fetches once when enabled', async () => {
    loadConversationTurns.mockResolvedValue(turnsResponse(12));

    const { result, rerender } = renderHook(({ enabled }) => useConversationAnchors('c1', [], { enabled }), {
      initialProps: { enabled: false },
    });

    expect(result.current).toEqual([]);
    expect(loadConversationTurns).not.toHaveBeenCalled();

    rerender({ enabled: true });
    await waitFor(() => expect(result.current).toHaveLength(12));
    expect(loadConversationTurns).toHaveBeenCalledTimes(1);

    // Narrowing and widening the same conversation does not trigger redundant requests.
    rerender({ enabled: false });
    rerender({ enabled: true });
    expect(loadConversationTurns).toHaveBeenCalledTimes(1);
  });

  it('reuses the in-flight /turns request when enabled toggles repeatedly before the first response settles', async () => {
    let resolvePending: ((response: ConversationTurnsResponse) => void) | undefined;
    loadConversationTurns.mockImplementation(
      () =>
        new Promise<ConversationTurnsResponse>((resolve) => {
          resolvePending = resolve;
        })
    );

    const { result, rerender } = renderHook(({ enabled }) => useConversationAnchors('c1', [], { enabled }), {
      initialProps: { enabled: false },
    });

    expect(loadConversationTurns).not.toHaveBeenCalled();

    // Narrow -> wide starts the first request (kept pending), then rapid narrow <-> wide toggles occur.
    rerender({ enabled: true });
    expect(loadConversationTurns).toHaveBeenCalledTimes(1);
    expect(loadConversationTurns).toHaveBeenCalledWith('c1');

    rerender({ enabled: false });
    rerender({ enabled: true });
    rerender({ enabled: false });
    rerender({ enabled: true });

    // Must still have issued only ONE request for `c1`.
    expect(loadConversationTurns).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolvePending?.(turnsResponse(9));
    });

    await waitFor(() => expect(result.current).toHaveLength(9));
    expect(loadConversationTurns).toHaveBeenCalledTimes(1);
  });

  it('caches the in-flight /turns response even if it settles while temporarily disabled', async () => {
    let resolvePending: ((response: ConversationTurnsResponse) => void) | undefined;
    loadConversationTurns.mockImplementation(
      () =>
        new Promise<ConversationTurnsResponse>((resolve) => {
          resolvePending = resolve;
        })
    );

    const { result, rerender } = renderHook(({ enabled }) => useConversationAnchors('c1', [], { enabled }), {
      initialProps: { enabled: true },
    });

    expect(loadConversationTurns).toHaveBeenCalledTimes(1);

    // Column becomes narrow before the first response returns.
    rerender({ enabled: false });
    await act(async () => {
      resolvePending?.(turnsResponse(7));
    });

    // Widening again displays the cached ticks without re-requesting `/turns`.
    rerender({ enabled: true });
    await waitFor(() => expect(result.current).toHaveLength(7));
    expect(loadConversationTurns).toHaveBeenCalledTimes(1);
  });

  it('drops the previous conversation ticks when switching', async () => {
    loadConversationTurns.mockImplementation((id: string) =>
      Promise.resolve(id === 'c1' ? turnsResponse(30) : turnsResponse(2))
    );

    const { result, rerender } = renderHook(({ id }) => useConversationAnchors(id, []), {
      initialProps: { id: 'c1' },
    });
    await waitFor(() => expect(result.current).toHaveLength(30));

    rerender({ id: 'c2' });
    await waitFor(() => expect(result.current).toHaveLength(2));
  });

  it('ignores a slow response that lands after the conversation changed', async () => {
    let resolveFirst: ((response: ConversationTurnsResponse) => void) | undefined;
    loadConversationTurns.mockImplementation((id: string) => {
      if (id === 'c1') return new Promise<ConversationTurnsResponse>((resolve) => (resolveFirst = resolve));
      return Promise.resolve(turnsResponse(3));
    });

    const { result, rerender } = renderHook(({ id }) => useConversationAnchors(id, []), {
      initialProps: { id: 'c1' },
    });
    rerender({ id: 'c2' });
    await waitFor(() => expect(result.current).toHaveLength(3));

    await act(async () => {
      resolveFirst?.(turnsResponse(30));
    });
    expect(result.current).toHaveLength(3);
  });

  it('silently degrades to in-memory liveAnchors on 404 without falling back to full paging', async () => {
    loadConversationTurns.mockRejectedValue(
      new BackendHttpError({ method: 'GET', path: '/api/conversations/c1/turns', status: 404, body: 'Not Found' })
    );

    const { result, rerender } = renderHook(
      ({ enabled }) => useConversationAnchors('c1', liveHistory(2), { enabled }),
      { initialProps: { enabled: true } }
    );

    await waitFor(() => expect(loadConversationTurns).toHaveBeenCalledTimes(1));
    expect(result.current).toHaveLength(2);
    expect(loadAllConversationMessagesPaged).not.toHaveBeenCalled();

    // Toggling enabled after 404 does not spam 404 requests.
    rerender({ enabled: false });
    rerender({ enabled: true });
    expect(loadConversationTurns).toHaveBeenCalledTimes(1);
  });

  it('falls back to the in-memory list when the turns read fails', async () => {
    loadConversationTurns.mockRejectedValue(new Error('offline'));

    const { result } = renderHook(() => useConversationAnchors('c1', liveHistory(2)));

    await waitFor(() => expect(result.current).toHaveLength(2));
    expect(loadAllConversationMessagesPaged).not.toHaveBeenCalled();
  });

  it('renders no ticks without a conversation', () => {
    const { result } = renderHook(() => useConversationAnchors(undefined, []));
    expect(result.current).toEqual([]);
    expect(loadConversationTurns).not.toHaveBeenCalled();
  });
});
