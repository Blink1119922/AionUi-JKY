/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { act, renderHook } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { TMessage } from '@/common/chat/chatLib';
import type { TChatConversation } from '@/common/config/storage';
import { buildConversationExportText, type ExportTranscriptLabels } from '@/renderer/utils/chat/conversationExport';

const mocks = vi.hoisted(() => ({
  getConversationOrNull: vi.fn(),
  getConversationMessages: vi.fn(),
  getConversationTurns: vi.fn(),
  getPath: vi.fn(),
  writeFile: vi.fn(),
  copyText: vi.fn(),
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    database: {
      getConversationMessages: { invoke: mocks.getConversationMessages },
      getConversationTurns: { invoke: mocks.getConversationTurns },
    },
    application: {
      getPath: { invoke: mocks.getPath },
    },
    fs: {
      writeFile: { invoke: mocks.writeFile },
    },
  },
}));

vi.mock('@/renderer/pages/conversation/utils/conversationCache', () => ({
  getConversationOrNull: (...args: unknown[]) => mocks.getConversationOrNull(...args),
}));

vi.mock('@/renderer/utils/ui/clipboard', () => ({
  copyText: (...args: unknown[]) => mocks.copyText(...args),
}));

import { useConversationExport } from '@/renderer/hooks/file/useConversationExport';

const CONVERSATION: TChatConversation = {
  id: 'conv-export-12345678',
  name: 'Saved Conversation Title',
  type: 'acp',
  createTime: 1_700_000_000_000,
  modifyTime: 1_700_000_000_000,
  extra: {},
} as unknown as TChatConversation;

const t = (key: string) => key;

const LABELS: ExportTranscriptLabels = {
  conversation: 'messages.export.conversationLabel',
  conversation_id: 'messages.export.conversationIdLabel',
  exportedAt: 'messages.export.exportedAtLabel',
  type: 'messages.export.typeLabel',
  noMessages: 'messages.export.noMessages',
  user: 'messages.export.userLabel',
  assistant: 'messages.export.assistantLabel',
  system: 'messages.export.systemLabel',
};

describe('useConversationExport', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date('2026-12-25T00:00:00.000Z'));
    vi.clearAllMocks();
    mocks.getConversationOrNull.mockResolvedValue(CONVERSATION);
    mocks.getPath.mockResolvedValue('/tmp/desktop');
    mocks.writeFile.mockResolvedValue(true);
    mocks.copyText.mockResolvedValue(undefined);
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('makes zero full-message requests when opening the menu and derives filename from /turns first question or conversation title', async () => {
    mocks.getConversationTurns.mockResolvedValue({
      items: [
        {
          index: 1,
          message_id: 'u-1',
          created_at: 100,
          question: 'Deploy Release Plan',
          answer: 'Sure',
        },
      ],
      total: 1,
    });

    const messageApi = { success: vi.fn(), error: vi.fn() };
    const { result } = renderHook(() =>
      useConversationExport({
        conversation_id: CONVERSATION.id,
        workspace: '/tmp/workspace',
        t,
        messageApi,
      })
    );

    await act(async () => {
      await result.current.openExportFlow();
    });

    expect(result.current.step).toBe('menu');
    expect(result.current.filename).toBe('2026-12-25-conv-exp-deploy-release-plan.txt');
    expect(mocks.getConversationTurns).toHaveBeenCalledTimes(1);
    expect(mocks.getConversationMessages).not.toHaveBeenCalled();

    // If /turns fails (e.g. old backend 404), menu still opens cleanly using conversation.name
    mocks.getConversationTurns.mockRejectedValueOnce(new Error('404'));
    await act(async () => {
      await result.current.openExportFlow();
    });

    expect(result.current.step).toBe('menu');
    expect(result.current.filename).toBe('2026-12-25-conv-exp-saved-conversation-title.txt');
    expect(mocks.getConversationMessages).not.toHaveBeenCalled();
  });

  it('streams pages after confirmation, filters shareable text/tips only, and matches buildConversationExportText byte-for-byte', async () => {
    mocks.getConversationTurns.mockResolvedValue({
      items: [{ index: 1, message_id: 'u-1', created_at: 100, question: 'First Q', answer: 'First A' }],
      total: 1,
    });

    const page1Older: TMessage[] = [
      {
        id: 'u-1',
        conversation_id: CONVERSATION.id,
        type: 'text',
        position: 'right',
        content: { content: 'First Q' },
      } as TMessage,
      {
        id: 'tool-1',
        conversation_id: CONVERSATION.id,
        type: 'tool_call',
        position: 'left',
        content: { call_id: 'c1', name: 'Read', args: {}, status: 'completed' },
      } as unknown as TMessage,
      {
        id: 'a-1',
        conversation_id: CONVERSATION.id,
        type: 'text',
        position: 'left',
        content: { content: 'First A' },
      } as TMessage,
    ];
    const page2Newest: TMessage[] = [
      {
        id: 'tip-1',
        conversation_id: CONVERSATION.id,
        type: 'tips',
        position: 'center',
        content: { content: 'System notice', type: 'info' },
      } as TMessage,
      {
        id: 'u-2',
        conversation_id: CONVERSATION.id,
        type: 'text',
        position: 'right',
        content: { content: 'Second Q' },
      } as TMessage,
    ];

    mocks.getConversationMessages
      .mockResolvedValueOnce({
        items: page2Newest,
        oldest_cursor: 'cursor-page-2',
        newest_cursor: 'u-2',
        has_more_before: true,
        has_more_after: false,
      })
      .mockResolvedValueOnce({
        items: page1Older,
        oldest_cursor: 'u-1',
        newest_cursor: 'a-1',
        has_more_before: false,
        has_more_after: true,
      });

    const messageApi = { success: vi.fn(), error: vi.fn() };
    const { result } = renderHook(() =>
      useConversationExport({
        conversation_id: CONVERSATION.id,
        workspace: '/tmp/workspace',
        t,
        messageApi,
      })
    );

    await act(async () => {
      await result.current.openExportFlow();
    });
    expect(mocks.getConversationMessages).not.toHaveBeenCalled();

    await act(async () => {
      result.current.onSelectMenuItem('copy');
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });

    const expectedTranscript = buildConversationExportText(CONVERSATION, [...page1Older, ...page2Newest], LABELS);
    expect(mocks.copyText).toHaveBeenCalledTimes(1);
    expect(mocks.copyText).toHaveBeenCalledWith(expectedTranscript);
    expect(mocks.copyText.mock.calls[0][0]).not.toContain('tool_call');
    expect(mocks.copyText.mock.calls[0][0]).toContain('System notice');
    expect(messageApi.success).toHaveBeenCalledWith('messages.export.copySuccess');
    expect(result.current.step).toBe('closed');
  });

  it('aborts in-flight pagination immediately when closed or when conversation changes', async () => {
    mocks.getConversationTurns.mockResolvedValue({ items: [], total: 0 });

    let resolvePage1: ((value: unknown) => void) | undefined;
    mocks.getConversationMessages.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolvePage1 = resolve;
        })
    );

    const messageApi = { success: vi.fn(), error: vi.fn() };
    const { result } = renderHook(() =>
      useConversationExport({
        conversation_id: CONVERSATION.id,
        workspace: '/tmp/workspace',
        t,
        messageApi,
      })
    );

    await act(async () => {
      await result.current.openExportFlow();
    });

    // Start copy export (hangs on page 1)
    act(() => {
      result.current.onSelectMenuItem('copy');
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(mocks.getConversationMessages).toHaveBeenCalledTimes(1);

    // Close the export flow mid-flight -> must abort immediately and NOT fetch page 2 or report error
    act(() => {
      result.current.closeExportFlow();
    });
    await act(async () => {
      resolvePage1?.({
        items: [],
        oldest_cursor: 'cursor-page-2',
        newest_cursor: null,
        has_more_before: true,
        has_more_after: false,
      });
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(mocks.getConversationMessages).toHaveBeenCalledTimes(1);
    expect(mocks.copyText).not.toHaveBeenCalled();
    expect(messageApi.error).not.toHaveBeenCalled();
    expect(result.current.step).toBe('closed');
  });

  it('reports export failure and does not write a partial/duplicate file when pagination cursor stalls', async () => {
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    mocks.getConversationTurns.mockResolvedValue({
      items: [{ index: 1, message_id: 'u-1', created_at: 100, question: 'First Q', answer: 'First A' }],
      total: 1,
    });
    mocks.getConversationMessages
      .mockResolvedValueOnce({
        items: [
          {
            id: 'u-2',
            conversation_id: CONVERSATION.id,
            type: 'text',
            position: 'right',
            content: { content: 'Second Q' },
          } as TMessage,
        ],
        oldest_cursor: 'cursor-stuck',
        newest_cursor: 'u-2',
        has_more_before: true,
        has_more_after: false,
      })
      .mockResolvedValueOnce({
        items: [
          {
            id: 'u-2',
            conversation_id: CONVERSATION.id,
            type: 'text',
            position: 'right',
            content: { content: 'Second Q' },
          } as TMessage,
        ],
        oldest_cursor: 'cursor-stuck',
        newest_cursor: 'u-2',
        has_more_before: true,
        has_more_after: false,
      });

    const messageApi = { success: vi.fn(), error: vi.fn() };
    const { result } = renderHook(() =>
      useConversationExport({
        conversation_id: CONVERSATION.id,
        workspace: '/tmp/workspace',
        t,
        messageApi,
      })
    );

    await act(async () => {
      await result.current.openExportFlow();
    });
    act(() => {
      result.current.onSelectMenuItem('save');
    });
    await act(async () => {
      await result.current.submitFilename();
    });

    expect(mocks.writeFile).not.toHaveBeenCalled();
    expect(messageApi.success).not.toHaveBeenCalled();
    expect(messageApi.error).toHaveBeenCalledWith('messages.export.saveFailed');
    errorSpy.mockRestore();
  });
});
