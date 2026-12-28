/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { beforeEach, describe, expect, it, vi } from 'vitest';
import * as fs from 'node:fs';
import * as path from 'node:path';
import { ipcBridge } from '@/common';
import type { TMessage } from '@/common/chat/chatLib';
import {
  isAbortError,
  iterateConversationMessagePages,
  loadAllConversationMessagesPaged,
  loadConversationAnchorWindow,
  loadConversationTurns,
  loadLatestConversationMessages,
} from '@/renderer/utils/chat/messagePagination';

vi.mock('@/common', () => ({
  ipcBridge: {
    database: {
      getConversationMessages: {
        invoke: vi.fn(),
      },
      getConversationTurns: {
        invoke: vi.fn(),
      },
    },
  },
}));

const invoke = vi.mocked(ipcBridge.database.getConversationMessages.invoke);
const invokeTurns = vi.mocked(ipcBridge.database.getConversationTurns.invoke);

describe('message pagination helpers', () => {
  beforeEach(() => {
    invoke.mockReset();
    invokeTurns.mockReset();
  });

  it('loads lightweight conversation turns with optional trimmed search query', async () => {
    invokeTurns.mockResolvedValue({
      items: [
        {
          index: 1,
          message_id: 'u-1',
          msg_id: 'u-1',
          created_at: 1000,
          question: 'hello',
          answer: 'world',
        },
      ],
      total: 1,
    });

    const result = await loadConversationTurns('conversation-1');
    expect(result.total).toBe(1);
    expect(invokeTurns).toHaveBeenCalledWith({ conversation_id: 'conversation-1' });

    await loadConversationTurns('conversation-1', '   ');
    expect(invokeTurns).toHaveBeenLastCalledWith({ conversation_id: 'conversation-1' });

    await loadConversationTurns('conversation-1', '  deploy  ');
    expect(invokeTurns).toHaveBeenLastCalledWith({ conversation_id: 'conversation-1', q: 'deploy' });
  });

  it('loads the latest compact page with cursor params', async () => {
    invoke.mockResolvedValue({
      items: [],
      oldest_cursor: null,
      newest_cursor: null,
      has_more_before: false,
      has_more_after: false,
    });

    await loadLatestConversationMessages('conversation-1', { limit: 25, contentMode: 'compact' });

    expect(invoke).toHaveBeenCalledWith({
      conversation_id: 'conversation-1',
      limit: 25,
      content_mode: 'compact',
    });
  });

  it('walks older pages and returns all messages in display order', async () => {
    invoke
      .mockResolvedValueOnce({
        items: [{ id: 'm3' }, { id: 'm4' }] as TMessage[],
        oldest_cursor: 'c3',
        newest_cursor: 'c4',
        has_more_before: true,
        has_more_after: false,
      })
      .mockResolvedValueOnce({
        items: [{ id: 'm1' }, { id: 'm2' }] as TMessage[],
        oldest_cursor: 'c1',
        newest_cursor: 'c2',
        has_more_before: false,
        has_more_after: true,
      });

    const messages = await loadAllConversationMessagesPaged('conversation-1', { limit: 2 });

    expect(messages.map((message) => message.id)).toEqual(['m1', 'm2', 'm3', 'm4']);
    expect(invoke).toHaveBeenNthCalledWith(1, {
      conversation_id: 'conversation-1',
      limit: 2,
      content_mode: 'full',
    });
    expect(invoke).toHaveBeenNthCalledWith(2, {
      conversation_id: 'conversation-1',
      limit: 2,
      before: 'c3',
      content_mode: 'full',
    });
  });

  it('aborts immediately without issuing requests when signal is already aborted', async () => {
    const controller = new AbortController();
    controller.abort();

    await expect(loadAllConversationMessagesPaged('conversation-1', { signal: controller.signal })).rejects.toSatisfy(
      (error: unknown) => isAbortError(error)
    );
    expect(invoke).not.toHaveBeenCalled();
  });

  it('stops iterating pages when AbortSignal fires between or during page requests', async () => {
    const controller = new AbortController();
    invoke.mockResolvedValueOnce({
      items: [{ id: 'm3' }, { id: 'm4' }] as TMessage[],
      oldest_cursor: 'c3',
      newest_cursor: 'c4',
      has_more_before: true,
      has_more_after: false,
    });
    invoke.mockImplementationOnce(() => new Promise(() => {}));

    const yielded: string[][] = [];
    const run = (async () => {
      for await (const page of iterateConversationMessagePages('conversation-1', {
        limit: 2,
        signal: controller.signal,
      })) {
        yielded.push(page.map((m) => m.id));
        if (yielded.length === 1) {
          queueMicrotask(() => controller.abort());
        }
      }
    })();

    await expect(run).rejects.toSatisfy((error: unknown) => isAbortError(error));
    expect(yielded).toEqual([['m3', 'm4']]);
    expect(invoke).toHaveBeenCalledTimes(2);
  });

  it('throws before yielding duplicate data when oldest_cursor fails to advance, cycles, or is missing with has_more_before', async () => {
    // Self-repeating cursor
    invoke
      .mockResolvedValueOnce({
        items: [{ id: 'm3' }] as TMessage[],
        oldest_cursor: 'c3',
        newest_cursor: 'c3',
        has_more_before: true,
        has_more_after: false,
      })
      .mockResolvedValueOnce({
        items: [{ id: 'm3-dup' }] as TMessage[],
        oldest_cursor: 'c3',
        newest_cursor: 'c3',
        has_more_before: true,
        has_more_after: false,
      });

    const selfLoopYielded: string[][] = [];
    await expect(
      (async () => {
        for await (const page of iterateConversationMessagePages('conversation-loop', { limit: 1 })) {
          selfLoopYielded.push(page.map((m) => m.id));
        }
      })()
    ).rejects.toThrow(/cursor did not advance/i);
    expect(selfLoopYielded).toEqual([['m3']]);
    expect(invoke).toHaveBeenCalledTimes(2);

    // 2-step cursor cycle (c3 -> c2 -> c3)
    invoke.mockReset();
    invoke
      .mockResolvedValueOnce({
        items: [{ id: 'm3' }] as TMessage[],
        oldest_cursor: 'c3',
        newest_cursor: 'c3',
        has_more_before: true,
        has_more_after: false,
      })
      .mockResolvedValueOnce({
        items: [{ id: 'm2' }] as TMessage[],
        oldest_cursor: 'c2',
        newest_cursor: 'c2',
        has_more_before: true,
        has_more_after: false,
      })
      .mockResolvedValueOnce({
        items: [{ id: 'm3-cycle' }] as TMessage[],
        oldest_cursor: 'c3',
        newest_cursor: 'c3',
        has_more_before: true,
        has_more_after: false,
      });

    const cycleYielded: string[][] = [];
    await expect(
      (async () => {
        for await (const page of iterateConversationMessagePages('conversation-cycle', { limit: 1 })) {
          cycleYielded.push(page.map((m) => m.id));
        }
      })()
    ).rejects.toThrow(/cursor did not advance/i);
    expect(cycleYielded).toEqual([['m3'], ['m2']]);
    expect(invoke).toHaveBeenCalledTimes(3);

    // has_more_before=true with null oldest_cursor
    invoke.mockReset();
    invoke.mockResolvedValueOnce({
      items: [{ id: 'm1' }] as TMessage[],
      oldest_cursor: null,
      newest_cursor: 'c1',
      has_more_before: true,
      has_more_after: false,
    });

    await expect(loadAllConversationMessagesPaged('conversation-missing-cursor', { limit: 1 })).rejects.toThrow(
      /cursor missing/i
    );
  });

  it('loads an anchor window by message id', async () => {
    invoke.mockResolvedValue({
      items: [{ id: 'target' }] as TMessage[],
      oldest_cursor: 'c1',
      newest_cursor: 'c1',
      has_more_before: true,
      has_more_after: true,
    });

    const page = await loadConversationAnchorWindow('conversation-1', 'target', { limit: 31 });

    expect(page.items).toEqual([{ id: 'target' }]);
    expect(invoke).toHaveBeenCalledWith({
      conversation_id: 'conversation-1',
      limit: 31,
      anchor_message_id: 'target',
      content_mode: 'compact',
    });
  });

  it('restricts production references to multi-page message pagination strictly to messagePagination, export, and explicit /copy scan', () => {
    const srcRoot = path.resolve(process.cwd(), 'packages/desktop/src');
    const allowedPagedCallers = new Set(['renderer/utils/chat/messagePagination.ts']);
    const allowedIteratorCallers = new Set([
      'renderer/utils/chat/messagePagination.ts',
      'renderer/hooks/file/useConversationExport.tsx',
      // Explicit user-triggered `/copy` when detached on an old anchor window (early-stop backward scan).
      'renderer/utils/chat/getLastAssistantText.ts',
    ]);

    const pagedOffenders: string[] = [];
    const iteratorOffenders: string[] = [];

    const walk = (dir: string): void => {
      for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        const fullPath = path.join(dir, entry.name);
        if (entry.isDirectory()) {
          walk(fullPath);
          continue;
        }
        if (!entry.isFile() || (!entry.name.endsWith('.ts') && !entry.name.endsWith('.tsx'))) {
          continue;
        }
        const relPath = path.relative(srcRoot, fullPath).split(path.sep).join('/');
        const content = fs.readFileSync(fullPath, 'utf8');
        if (content.includes('loadAllConversationMessagesPaged') && !allowedPagedCallers.has(relPath)) {
          pagedOffenders.push(relPath);
        }
        if (content.includes('iterateConversationMessagePages') && !allowedIteratorCallers.has(relPath)) {
          iteratorOffenders.push(relPath);
        }
      }
    };

    walk(srcRoot);

    expect(pagedOffenders).toEqual([]);
    expect(iteratorOffenders).toEqual([]);
  });
});
