/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { ipcBridge } from '@/common';
import type { ConversationTurnItem, ConversationTurnsResponse, MessageCursorPage } from '@/common/adapter/ipcBridge';
import type { TMessage } from '@/common/chat/chatLib';

export type { ConversationTurnItem, ConversationTurnsResponse };

export type MessageContentMode = 'compact' | 'full';

export type LoadConversationMessagePageOptions = {
  limit?: number;
  before?: string;
  after?: string;
  anchorMessageId?: string;
  contentMode?: MessageContentMode;
};

export type IterateConversationMessagePagesOptions = Pick<
  LoadConversationMessagePageOptions,
  'limit' | 'contentMode'
> & {
  signal?: AbortSignal;
};

export const DEFAULT_MESSAGE_PAGE_LIMIT = 50;
export const MAX_MESSAGE_PAGE_LIMIT = 200;

function createAbortError(signal: AbortSignal): Error {
  if (signal.reason instanceof Error) {
    return signal.reason;
  }
  const error = new Error(typeof signal.reason === 'string' ? signal.reason : 'The operation was aborted.');
  error.name = 'AbortError';
  return error;
}

export function isAbortError(error: unknown): boolean {
  return error instanceof Error && error.name === 'AbortError';
}

function throwIfAborted(signal?: AbortSignal): void {
  if (signal?.aborted) {
    throw createAbortError(signal);
  }
}

function awaitWithAbort<T>(promise: Promise<T>, signal?: AbortSignal): Promise<T> {
  throwIfAborted(signal);
  if (!signal) {
    return promise;
  }

  return new Promise<T>((resolve, reject) => {
    const cleanup = () => {
      signal.removeEventListener('abort', onAbort);
    };
    const onAbort = () => {
      cleanup();
      reject(createAbortError(signal));
    };

    signal.addEventListener('abort', onAbort, { once: true });
    promise.then(
      (value) => {
        cleanup();
        if (signal.aborted) {
          reject(createAbortError(signal));
        } else {
          resolve(value);
        }
      },
      (error) => {
        cleanup();
        reject(signal.aborted ? createAbortError(signal) : error);
      }
    );
  });
}

export async function loadConversationTurns(
  conversationId: string,
  query?: string
): Promise<ConversationTurnsResponse> {
  const trimmed = query?.trim();
  return ipcBridge.database.getConversationTurns.invoke({
    conversation_id: conversationId,
    ...(trimmed ? { q: trimmed } : {}),
  });
}

export async function loadConversationMessagePage(
  conversationId: string,
  options: LoadConversationMessagePageOptions = {}
): Promise<MessageCursorPage<TMessage>> {
  return ipcBridge.database.getConversationMessages.invoke({
    conversation_id: conversationId,
    limit: options.limit ?? DEFAULT_MESSAGE_PAGE_LIMIT,
    ...(options.before ? { before: options.before } : {}),
    ...(options.after ? { after: options.after } : {}),
    ...(options.anchorMessageId ? { anchor_message_id: options.anchorMessageId } : {}),
    content_mode: options.contentMode ?? 'compact',
  });
}

export function loadLatestConversationMessages(
  conversationId: string,
  options: Pick<LoadConversationMessagePageOptions, 'limit' | 'contentMode'> = {}
): Promise<MessageCursorPage<TMessage>> {
  return loadConversationMessagePage(conversationId, options);
}

export function loadConversationAnchorWindow(
  conversationId: string,
  messageId: string,
  options: Pick<LoadConversationMessagePageOptions, 'limit' | 'contentMode'> = {}
): Promise<MessageCursorPage<TMessage>> {
  return loadConversationMessagePage(conversationId, {
    ...options,
    anchorMessageId: messageId,
  });
}

export async function* iterateConversationMessagePages(
  conversationId: string,
  options: IterateConversationMessagePagesOptions = {}
): AsyncGenerator<TMessage[], void, void> {
  const limit = options.limit ?? MAX_MESSAGE_PAGE_LIMIT;
  const contentMode = options.contentMode ?? 'full';
  const { signal } = options;

  throwIfAborted(signal);
  const latest = await awaitWithAbort(loadConversationMessagePage(conversationId, { limit, contentMode }), signal);
  const seenCursors = new Set<string>();
  let before = latest.oldest_cursor ?? undefined;
  let hasMoreBefore = latest.has_more_before;

  if (hasMoreBefore && !before) {
    throw new Error(
      `[messagePagination] Pagination cursor missing while has_more_before is true for conversation ${conversationId}`
    );
  }

  yield latest.items;

  while (hasMoreBefore) {
    if (!before || seenCursors.has(before)) {
      throw new Error(
        `[messagePagination] Pagination cursor did not advance for conversation ${conversationId} (cursor=${before ?? 'missing'})`
      );
    }
    seenCursors.add(before);
    throwIfAborted(signal);

    const page = await awaitWithAbort(
      loadConversationMessagePage(conversationId, {
        limit,
        before,
        contentMode,
      }),
      signal
    );

    const nextBefore = page.oldest_cursor ?? undefined;
    if (page.has_more_before) {
      if (!nextBefore || nextBefore === before || seenCursors.has(nextBefore)) {
        throw new Error(
          `[messagePagination] Pagination cursor did not advance for conversation ${conversationId} (cursor=${nextBefore ?? 'missing'})`
        );
      }
    } else if (nextBefore && (nextBefore === before || seenCursors.has(nextBefore))) {
      throw new Error(
        `[messagePagination] Pagination cursor repeated for conversation ${conversationId} (cursor=${nextBefore})`
      );
    }

    yield page.items;
    before = nextBefore;
    hasMoreBefore = page.has_more_before;
  }
}

export async function loadAllConversationMessagesPaged(
  conversationId: string,
  options: IterateConversationMessagePagesOptions = {}
): Promise<TMessage[]> {
  const pages: TMessage[][] = [];
  for await (const items of iterateConversationMessagePages(conversationId, options)) {
    pages.unshift(items);
  }
  return pages.flat();
}
