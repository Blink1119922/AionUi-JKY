/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React from 'react';
import { act, cleanup, fireEvent, render, renderHook, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { BackendHttpError } from '@/common/adapter/httpBridge';
import type { ConversationTurnsResponse } from '@/common/adapter/ipcBridge';
import type { TMessage } from '@/common/chat/chatLib';

const paginationMocks = vi.hoisted(() => ({
  loadConversationTurns: vi.fn(),
  loadAllConversationMessagesPaged: vi.fn(),
}));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: { count?: number; defaultValue?: string }) =>
      options?.count !== undefined ? `${key}:${options.count}` : (options?.defaultValue ?? key),
  }),
}));

vi.mock('@/renderer/utils/chat/messagePagination', () => ({
  loadConversationTurns: (...args: unknown[]) => paginationMocks.loadConversationTurns(...args),
  loadAllConversationMessagesPaged: (...args: unknown[]) => paginationMocks.loadAllConversationMessagesPaged(...args),
}));

import ConversationTitleMinimap from '@/renderer/pages/conversation/components/ConversationTitleMinimap';
import { buildTurnPreview } from '@/renderer/pages/conversation/components/ConversationTitleMinimap/minimapUtils';
import {
  MINIMAP_SEARCH_DEBOUNCE_MS,
  useMinimapPanel,
} from '@/renderer/pages/conversation/components/ConversationTitleMinimap/useMinimapPanel';
import { CHAT_MESSAGE_JUMP_EVENT, type ChatMessageJumpDetail } from '@/renderer/utils/chat/chatMinimapEvents';

const makeTurns = (count: number): ConversationTurnsResponse => ({
  items: Array.from({ length: count }, (_, idx) => {
    const n = idx + 1;
    return {
      index: n,
      message_id: `u-${n}`,
      msg_id: `u-${n}`,
      created_at: n * 100,
      question: `Question ${n}`,
      answer: `Answer ${n}`,
    };
  }),
  total: count,
});

const flushMicrotasks = async () => {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
};

describe('useMinimapPanel & ConversationTitleMinimap (/turns)', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    paginationMocks.loadConversationTurns.mockReset();
    paginationMocks.loadAllConversationMessagesPaged.mockReset();
  });

  afterEach(() => {
    cleanup();
    vi.clearAllTimers();
    vi.useRealTimers();
    document.body.innerHTML = '';
  });

  it('loads turns once on open, debounces keyword search, and merges frontend index matches sorted by index', async () => {
    paginationMocks.loadConversationTurns.mockImplementation((_id: string, q?: string) => {
      if (!q) {
        return Promise.resolve(makeTurns(5));
      }
      if (q === '3') {
        // Backend finds keyword "3" inside turns #1 and #5 (with centered snippets)
        return Promise.resolve({
          items: [
            {
              index: 1,
              message_id: 'u-1',
              msg_id: 'u-1',
              created_at: 100,
              question: 'Question 1',
              answer: '…contains digit 3 deep inside…',
            },
            {
              index: 5,
              message_id: 'u-5',
              msg_id: 'u-5',
              created_at: 500,
              question: 'Question 5',
              answer: '…step 3 summary…',
            },
          ],
          total: 5,
        });
      }
      if (q === '第三') {
        return Promise.resolve({ items: [], total: 5 });
      }
      return Promise.resolve({ items: [], total: 5 });
    });

    const { result } = renderHook(() => useMinimapPanel('conv-1'));

    act(() => {
      result.current.openSearchPanel();
    });
    await flushMicrotasks();

    expect(paginationMocks.loadConversationTurns).toHaveBeenCalledTimes(1);
    expect(paginationMocks.loadConversationTurns).toHaveBeenCalledWith('conv-1');
    expect(result.current.totalCount).toBe(5);
    expect(result.current.filteredItems.map((item) => item.index)).toEqual([1, 2, 3, 4, 5]);
    expect(paginationMocks.loadAllConversationMessagesPaged).not.toHaveBeenCalled();

    // Type "3": debounced ~200ms before calling /turns?q=3
    act(() => {
      result.current.setSearchKeyword('3');
    });
    expect(paginationMocks.loadConversationTurns).toHaveBeenCalledTimes(1);

    await act(async () => {
      vi.advanceTimersByTime(MINIMAP_SEARCH_DEBOUNCE_MS);
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(paginationMocks.loadConversationTurns).toHaveBeenCalledTimes(2);
    expect(paginationMocks.loadConversationTurns).toHaveBeenLastCalledWith('conv-1', '3');
    // Merged result: #1 (backend), #3 (frontend isIndexMatch), #5 (backend) sorted ascending
    expect(result.current.filteredItems.map((item) => item.index)).toEqual([1, 3, 5]);
    expect(result.current.filteredItems[0].answer).toBe('…contains digit 3 deep inside…');

    // Chinese numeral index match ("第三") still matches turn #3 even when backend returns empty
    act(() => {
      result.current.setSearchKeyword('第三');
    });
    await act(async () => {
      vi.advanceTimersByTime(MINIMAP_SEARCH_DEBOUNCE_MS);
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(paginationMocks.loadConversationTurns).toHaveBeenLastCalledWith('conv-1', '第三');
    expect(result.current.filteredItems.map((item) => item.index)).toEqual([3]);
  });

  it('guards against stale responses on conversation switch, panel close, and superseded search queries', async () => {
    let resolveConv1: ((res: ConversationTurnsResponse) => void) | undefined;
    let resolveQueryA: ((res: ConversationTurnsResponse) => void) | undefined;

    paginationMocks.loadConversationTurns.mockImplementation((id: string, q?: string) => {
      if (id === 'conv-1' && !q) {
        return new Promise<ConversationTurnsResponse>((resolve) => {
          resolveConv1 = resolve;
        });
      }
      if (id === 'conv-2' && !q) {
        return Promise.resolve(makeTurns(2));
      }
      if (id === 'conv-2' && q === 'alpha') {
        return new Promise<ConversationTurnsResponse>((resolve) => {
          resolveQueryA = resolve;
        });
      }
      if (id === 'conv-2' && q === 'beta') {
        return Promise.resolve({
          items: [
            {
              index: 2,
              message_id: 'u-2',
              msg_id: 'u-2',
              created_at: 200,
              question: 'beta question',
              answer: 'beta answer',
            },
          ],
          total: 2,
        });
      }
      return Promise.resolve({ items: [], total: 0 });
    });

    const { result, rerender } = renderHook(({ id }) => useMinimapPanel(id), {
      initialProps: { id: 'conv-1' },
    });

    act(() => {
      result.current.openSearchPanel();
    });

    // Switch conversation before conv-1 resolves
    rerender({ id: 'conv-2' });
    act(() => {
      result.current.openSearchPanel();
    });
    await flushMicrotasks();

    // Late conv-1 response must not overwrite conv-2
    await act(async () => {
      resolveConv1?.(makeTurns(99));
      await Promise.resolve();
    });
    expect(result.current.totalCount).toBe(2);
    expect(result.current.filteredItems).toHaveLength(2);

    // Fire slow query "alpha", then supersede with faster query "beta"
    act(() => {
      result.current.setSearchKeyword('alpha');
    });
    await act(async () => {
      vi.advanceTimersByTime(MINIMAP_SEARCH_DEBOUNCE_MS);
    });

    act(() => {
      result.current.setSearchKeyword('beta');
    });
    await act(async () => {
      vi.advanceTimersByTime(MINIMAP_SEARCH_DEBOUNCE_MS);
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(result.current.filteredItems.map((item) => item.question)).toEqual(['beta question']);

    // Stale "alpha" response lands later — must be ignored
    await act(async () => {
      resolveQueryA?.(makeTurns(50));
      await Promise.resolve();
    });
    expect(result.current.filteredItems.map((item) => item.question)).toEqual(['beta question']);
    expect(result.current.totalCount).toBe(2);
  });

  it('shows the unsupported backend version hint on HTTP 404 without falling back to full paging', async () => {
    paginationMocks.loadConversationTurns.mockRejectedValue(
      new BackendHttpError({ method: 'GET', path: '/api/conversations/conv-old/turns', status: 404, body: 'Not Found' })
    );

    render(<ConversationTitleMinimap conversation_id='conv-old' />);

    const trigger = screen.getByRole('button', { name: 'Search conversation' });
    fireEvent.click(trigger);
    await flushMicrotasks();

    expect(screen.getByText('conversation.minimap.unsupportedBackend')).toBeInTheDocument();
    expect(paginationMocks.loadAllConversationMessagesPaged).not.toHaveBeenCalled();
  });

  it('skips hidden messages in buildTurnPreview to stay consistent with the anchor rail', () => {
    const messages = [
      {
        id: 'hidden-u',
        conversation_id: 'c1',
        type: 'text',
        position: 'right',
        hidden: true,
        content: { content: 'secret prompt' },
      },
      {
        id: 'visible-u',
        conversation_id: 'c1',
        type: 'text',
        position: 'right',
        content: { content: 'visible question' },
      },
      {
        id: 'hidden-a',
        conversation_id: 'c1',
        type: 'text',
        position: 'left',
        hidden: true,
        content: { content: 'hidden reply' },
      },
      {
        id: 'visible-a',
        conversation_id: 'c1',
        type: 'text',
        position: 'left',
        content: { content: 'visible reply' },
      },
    ] as unknown as TMessage[];

    const previews = buildTurnPreview(messages);
    expect(previews).toHaveLength(1);
    expect(previews[0]).toMatchObject({
      index: 1,
      question: 'visible question',
      answer: 'visible reply',
      messageId: 'visible-u',
    });
  });

  it('clears stale results on keyword change and blocks Enter navigation during debounce (<200ms) and while the new search is in flight', async () => {
    let resolveBanana: ((res: ConversationTurnsResponse) => void) | undefined;
    paginationMocks.loadConversationTurns.mockImplementation((_id: string, q?: string) => {
      if (!q) {
        return Promise.resolve(makeTurns(3));
      }
      if (q === 'apple') {
        return Promise.resolve({
          items: [
            {
              index: 1,
              message_id: 'u-old',
              msg_id: 'u-old',
              created_at: 100,
              question: 'apple question',
              answer: 'apple answer',
            },
          ],
          total: 3,
        });
      }
      if (q === 'banana') {
        return new Promise<ConversationTurnsResponse>((resolve) => {
          resolveBanana = resolve;
        });
      }
      return Promise.resolve({ items: [], total: 3 });
    });

    const jumps: ChatMessageJumpDetail[] = [];
    const onJump = (event: Event) => {
      jumps.push((event as CustomEvent<ChatMessageJumpDetail>).detail);
    };
    window.addEventListener(CHAT_MESSAGE_JUMP_EVENT, onJump);

    try {
      render(<ConversationTitleMinimap conversation_id='conv-1' />);

      // Open search panel and enter search mode (re-query input after allowClear mounts)
      fireEvent.click(screen.getByRole('button', { name: 'Search conversation' }));
      await flushMicrotasks();

      fireEvent.click(screen.getByRole('textbox', { name: 'conversation.minimap.searchAria' }));
      const searchInput = screen.getByRole('textbox', { name: 'conversation.minimap.searchAria' });

      // Search "apple" and wait for results to arrive
      fireEvent.change(searchInput, { target: { value: 'apple' } });
      await act(async () => {
        vi.advanceTimersByTime(MINIMAP_SEARCH_DEBOUNCE_MS);
        await Promise.resolve();
        await Promise.resolve();
      });

      expect(document.body.textContent).toContain('apple question');

      // Switch keyword to "banana" and immediately press Enter within the 200ms debounce window
      fireEvent.change(searchInput, { target: { value: 'banana' } });
      expect(document.body.textContent).not.toContain('apple question');
      fireEvent.keyDown(document, { key: 'Enter' });

      expect(jumps).toEqual([]);
      expect(screen.getByRole('textbox', { name: 'conversation.minimap.searchAria' })).toBeInTheDocument();
      expect(paginationMocks.loadConversationTurns).toHaveBeenCalledTimes(2); // initial + apple only

      // Advance debounce so /turns?q=banana is now in flight; pressing Enter must still NOT jump to "u-old"
      await act(async () => {
        vi.advanceTimersByTime(MINIMAP_SEARCH_DEBOUNCE_MS);
        await Promise.resolve();
      });
      expect(paginationMocks.loadConversationTurns).toHaveBeenCalledWith('conv-1', 'banana');

      fireEvent.keyDown(document, { key: 'Enter' });
      expect(jumps).toEqual([]);
      expect(screen.getByRole('textbox', { name: 'conversation.minimap.searchAria' })).toBeInTheDocument();

      // Once "banana" resolves, pressing Enter jumps to the new result and closes the panel
      await act(async () => {
        resolveBanana?.({
          items: [
            {
              index: 2,
              message_id: 'u-banana',
              msg_id: 'u-banana',
              created_at: 200,
              question: 'banana question',
              answer: 'banana answer',
            },
          ],
          total: 3,
        });
        await Promise.resolve();
        await Promise.resolve();
      });

      expect(document.body.textContent).toContain('banana question');
      fireEvent.keyDown(document, { key: 'Enter' });

      expect(jumps).toHaveLength(1);
      expect(jumps[0]).toMatchObject({ conversation_id: 'conv-1', messageId: 'u-banana' });
    } finally {
      window.removeEventListener(CHAT_MESSAGE_JUMP_EVENT, onJump);
    }
  });
});
