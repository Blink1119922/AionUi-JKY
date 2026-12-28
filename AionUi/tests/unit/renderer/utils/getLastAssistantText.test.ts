/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { describe, it, expect, vi, beforeEach } from 'vitest';
import { getLastAssistantText, resolveLastAssistantTextForCopy } from '@/renderer/utils/chat/getLastAssistantText';
import { isAbortError } from '@/renderer/utils/chat/messagePagination';
import type { TMessage, IMessageText } from '@/common/chat/chatLib';

const getConversationMessagesMock = vi.hoisted(() => vi.fn());

vi.mock('@/common', () => ({
  ipcBridge: {
    database: {
      getConversationMessages: {
        invoke: (...args: unknown[]) => getConversationMessagesMock(...args),
      },
    },
  },
}));

vi.mock('@/renderer/utils/chat/thinkTagFilter', () => ({
  stripThinkTags: (content: string) => content.replace(/<think>.*?<\/think>/g, ''),
}));

const mockAssistantMessage = (content: string, overrides?: Partial<IMessageText>): IMessageText =>
  ({
    id: `msg-${Date.now()}`,
    type: 'text',
    position: 'left',
    hidden: false,
    content: { content },
    ...overrides,
  }) as IMessageText;

const mockUserMessage = (content: string): TMessage =>
  ({
    id: `msg-${Date.now()}`,
    type: 'text',
    position: 'right',
    content: { content },
  }) as TMessage;

const mockToolMessage = (id: string): TMessage =>
  ({
    id,
    type: 'tool_call',
    position: 'left',
    content: { callId: id, name: 'read_file', args: {}, status: 'success' },
  }) as unknown as TMessage;

describe('getLastAssistantText', () => {
  it('returns last assistant message content', () => {
    const messages = [
      mockAssistantMessage('First response'),
      mockUserMessage('User question'),
      mockAssistantMessage('Last response'),
    ];
    expect(getLastAssistantText(messages, false)).toBe('Last response');
  });

  it('returns null when loading', () => {
    const messages = [mockAssistantMessage('Response')];
    expect(getLastAssistantText(messages, true)).toBeNull();
  });

  it('returns null when no assistant messages', () => {
    const messages = [mockUserMessage('User question')];
    expect(getLastAssistantText(messages, false)).toBeNull();
  });

  it('skips hidden assistant messages', () => {
    const messages = [
      mockAssistantMessage('Visible response'),
      mockAssistantMessage('Hidden response', { hidden: true }),
    ];
    expect(getLastAssistantText(messages, false)).toBe('Visible response');
  });

  it('strips think tags from content', () => {
    const messages = [mockAssistantMessage('<think>thinking</think>Response')];
    expect(getLastAssistantText(messages, false)).toBe('Response');
  });

  it('strips SKILL_SUGGEST tags', () => {
    const messages = [mockAssistantMessage('Text[SKILL_SUGGEST]suggest[/SKILL_SUGGEST]more')];
    expect(getLastAssistantText(messages, false)).toBe('Textmore');
  });

  it('strips multiple SKILL_SUGGEST tags', () => {
    const messages = [mockAssistantMessage('[SKILL_SUGGEST]1[/SKILL_SUGGEST]Text[SKILL_SUGGEST]2[/SKILL_SUGGEST]')];
    expect(getLastAssistantText(messages, false)).toBe('Text');
  });

  it('handles case-insensitive SKILL_SUGGEST tags', () => {
    const messages = [mockAssistantMessage('[skill_suggest]content[/skill_suggest]Text')];
    expect(getLastAssistantText(messages, false)).toBe('Text');
  });

  it('collapses multiple newlines after stripping tags', () => {
    const messages = [mockAssistantMessage('Text\n\n\n\nMore')];
    expect(getLastAssistantText(messages, false)).toBe('Text\n\nMore');
  });

  it('returns null for empty content', () => {
    const messages = [mockAssistantMessage('')];
    expect(getLastAssistantText(messages, false)).toBeNull();
  });

  it('returns null for whitespace-only content', () => {
    const messages = [mockAssistantMessage('   \n   ')];
    expect(getLastAssistantText(messages, false)).toBeNull();
  });

  it('skips empty messages and returns previous valid message', () => {
    const messages = [mockAssistantMessage('Valid response'), mockAssistantMessage(''), mockAssistantMessage('   ')];
    expect(getLastAssistantText(messages, false)).toBe('Valid response');
  });

  it('handles empty message list', () => {
    expect(getLastAssistantText([], false)).toBeNull();
  });

  it('handles mixed message types', () => {
    const messages = [
      { type: 'image', position: 'left' } as TMessage,
      mockAssistantMessage('Text response'),
      { type: 'file', position: 'left' } as TMessage,
    ];
    expect(getLastAssistantText(messages, false)).toBe('Text response');
  });

  it('returns last valid assistant message in reverse order', () => {
    const messages = [mockAssistantMessage('First'), mockAssistantMessage('Second'), mockAssistantMessage('Third')];
    expect(getLastAssistantText(messages, false)).toBe('Third');
  });

  it('combines think tag stripping and SKILL_SUGGEST stripping', () => {
    const messages = [mockAssistantMessage('<think>thinking</think>Text[SKILL_SUGGEST]suggest[/SKILL_SUGGEST]')];
    expect(getLastAssistantText(messages, false)).toBe('Text');
  });
});

describe('resolveLastAssistantTextForCopy', () => {
  beforeEach(() => {
    getConversationMessagesMock.mockReset();
  });

  it('uses in-memory messageList without network fetches when already on the latest page', async () => {
    const result = await resolveLastAssistantTextForCopy({
      conversationId: 'conv-1',
      messageList: [mockAssistantMessage('Latest in memory')],
      hasMoreAfter: false,
      loading: false,
    });

    expect(result).toBe('Latest in memory');
    expect(getConversationMessagesMock).not.toHaveBeenCalled();
  });

  it('fetches only the latest page when detached on an older anchor window and a copyable reply is on the latest page', async () => {
    getConversationMessagesMock.mockResolvedValueOnce({
      items: [mockUserMessage('Latest Q'), mockAssistantMessage('True latest reply')],
      oldest_cursor: 'c50',
      newest_cursor: 'c100',
      has_more_before: true,
      has_more_after: false,
    });

    const result = await resolveLastAssistantTextForCopy({
      conversationId: 'conv-1',
      messageList: [mockAssistantMessage('Old anchor window reply')],
      hasMoreAfter: true,
      loading: false,
    });

    expect(result).toBe('True latest reply');
    expect(getConversationMessagesMock).toHaveBeenCalledTimes(1);
    expect(getConversationMessagesMock).toHaveBeenCalledWith({
      conversation_id: 'conv-1',
      limit: 50,
      content_mode: 'compact',
    });
  });

  it('scans backward across a latest page of 50 tool frames and stops immediately once a copyable reply is found', async () => {
    const fiftyToolFrames = Array.from({ length: 50 }, (_, index) => mockToolMessage(`tool-${index + 1}`));
    getConversationMessagesMock
      .mockResolvedValueOnce({
        items: fiftyToolFrames,
        oldest_cursor: 'cursor-page-1',
        newest_cursor: 'cursor-latest',
        has_more_before: true,
        has_more_after: false,
      })
      .mockResolvedValueOnce({
        items: [
          mockAssistantMessage('Earlier reply on page 2'),
          mockAssistantMessage('True latest reply on page 2'),
          mockToolMessage('tool-trailing'),
        ],
        oldest_cursor: 'cursor-page-2',
        newest_cursor: 'cursor-page-1-prev',
        has_more_before: true,
        has_more_after: true,
      })
      .mockResolvedValueOnce({
        items: [mockAssistantMessage('Should never be fetched on page 3')],
        oldest_cursor: 'cursor-page-3',
        newest_cursor: 'cursor-page-2-prev',
        has_more_before: false,
        has_more_after: true,
      });

    const result = await resolveLastAssistantTextForCopy({
      conversationId: 'conv-1',
      messageList: [mockAssistantMessage('Old anchor window reply')],
      hasMoreAfter: true,
      loading: false,
    });

    expect(result).toBe('True latest reply on page 2');
    expect(getConversationMessagesMock).toHaveBeenCalledTimes(2);
    expect(getConversationMessagesMock).toHaveBeenNthCalledWith(1, {
      conversation_id: 'conv-1',
      limit: 50,
      content_mode: 'compact',
    });
    expect(getConversationMessagesMock).toHaveBeenNthCalledWith(2, {
      conversation_id: 'conv-1',
      limit: 50,
      before: 'cursor-page-1',
      content_mode: 'compact',
    });
  });

  it('returns null when every page from latest to oldest has no copyable reply and never falls back to old window messageList', async () => {
    const fiftyToolFrames = Array.from({ length: 50 }, (_, index) => mockToolMessage(`tool-${index + 1}`));
    getConversationMessagesMock
      .mockResolvedValueOnce({
        items: fiftyToolFrames,
        oldest_cursor: 'cursor-1',
        newest_cursor: 'cursor-latest',
        has_more_before: true,
        has_more_after: false,
      })
      .mockResolvedValueOnce({
        items: [
          mockUserMessage('Only user question'),
          mockAssistantMessage('Hidden reply', { hidden: true }),
          mockAssistantMessage('   \n  '),
        ],
        oldest_cursor: 'cursor-0',
        newest_cursor: 'cursor-1-prev',
        has_more_before: false,
        has_more_after: true,
      });

    const result = await resolveLastAssistantTextForCopy({
      conversationId: 'conv-1',
      messageList: [mockAssistantMessage('Old anchor window reply that must not be copied')],
      hasMoreAfter: true,
      loading: false,
    });

    expect(result).toBeNull();
    expect(getConversationMessagesMock).toHaveBeenCalledTimes(2);
  });

  it('returns null without fetching while the conversation is loading', async () => {
    const result = await resolveLastAssistantTextForCopy({
      conversationId: 'conv-1',
      messageList: [mockAssistantMessage('Old reply')],
      hasMoreAfter: true,
      loading: true,
    });

    expect(result).toBeNull();
    expect(getConversationMessagesMock).not.toHaveBeenCalled();
  });

  it('propagates network errors and cursor stall errors instead of falling back to old window messageList', async () => {
    getConversationMessagesMock.mockRejectedValueOnce(new Error('network down'));

    await expect(
      resolveLastAssistantTextForCopy({
        conversationId: 'conv-1',
        messageList: [mockAssistantMessage('Old anchor window reply')],
        hasMoreAfter: true,
        loading: false,
      })
    ).rejects.toThrow('network down');

    getConversationMessagesMock.mockReset();
    getConversationMessagesMock
      .mockResolvedValueOnce({
        items: [mockToolMessage('tool-1')],
        oldest_cursor: 'cursor-stall',
        newest_cursor: 'cursor-stall',
        has_more_before: true,
        has_more_after: false,
      })
      .mockResolvedValueOnce({
        items: [mockToolMessage('tool-2')],
        oldest_cursor: 'cursor-stall',
        newest_cursor: 'cursor-stall',
        has_more_before: true,
        has_more_after: true,
      });

    await expect(
      resolveLastAssistantTextForCopy({
        conversationId: 'conv-1',
        messageList: [mockAssistantMessage('Old anchor window reply')],
        hasMoreAfter: true,
        loading: false,
      })
    ).rejects.toThrow(/cursor did not advance/i);
  });

  it('aborts in-flight backward pagination immediately when AbortSignal fires', async () => {
    const preAborted = new AbortController();
    preAborted.abort();

    await expect(
      resolveLastAssistantTextForCopy({
        conversationId: 'conv-1',
        messageList: [mockAssistantMessage('Old reply')],
        hasMoreAfter: true,
        loading: false,
        signal: preAborted.signal,
      })
    ).rejects.toSatisfy((error: unknown) => isAbortError(error));
    expect(getConversationMessagesMock).not.toHaveBeenCalled();

    const controller = new AbortController();
    getConversationMessagesMock
      .mockResolvedValueOnce({
        items: [mockToolMessage('tool-1')],
        oldest_cursor: 'cursor-1',
        newest_cursor: 'cursor-latest',
        has_more_before: true,
        has_more_after: false,
      })
      .mockImplementationOnce(() => {
        queueMicrotask(() => controller.abort());
        return new Promise(() => {});
      });

    await expect(
      resolveLastAssistantTextForCopy({
        conversationId: 'conv-1',
        messageList: [mockAssistantMessage('Old reply')],
        hasMoreAfter: true,
        loading: false,
        signal: controller.signal,
      })
    ).rejects.toSatisfy((error: unknown) => isAbortError(error));
    expect(getConversationMessagesMock).toHaveBeenCalledTimes(2);
  });

  it('supports loadLatestMessages and iterateMessagePages test injection without falling back to old window', async () => {
    const emptyInjection = await resolveLastAssistantTextForCopy({
      conversationId: 'conv-1',
      messageList: [mockAssistantMessage('Old reply')],
      hasMoreAfter: true,
      loading: false,
      loadLatestMessages: async () => [mockToolMessage('tool-only')],
    });
    expect(emptyInjection).toBeNull();

    let yieldedPages = 0;
    const pagedInjection = await resolveLastAssistantTextForCopy({
      conversationId: 'conv-1',
      messageList: [mockAssistantMessage('Old reply')],
      hasMoreAfter: true,
      loading: false,
      iterateMessagePages: async function* () {
        yieldedPages += 1;
        yield [mockToolMessage('tool-1')];
        yieldedPages += 1;
        yield [mockAssistantMessage('Injected page 2 reply')];
        yieldedPages += 1;
        yield [mockAssistantMessage('Should not reach page 3')];
      },
    });
    expect(pagedInjection).toBe('Injected page 2 reply');
    expect(yieldedPages).toBe(2);
  });
});
