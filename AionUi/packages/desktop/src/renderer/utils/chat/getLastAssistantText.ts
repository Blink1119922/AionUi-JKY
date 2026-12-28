import type { IMessageText, TMessage } from '@/common/chat/chatLib';
import { normalizeTextMessageContent } from '@/common/chat/chatLib';
import { DEFAULT_MESSAGE_PAGE_LIMIT, iterateConversationMessagePages } from '@/renderer/utils/chat/messagePagination';
import { stripThinkTags } from '@/renderer/utils/chat/thinkTagFilter';

const isCopyableAssistantText = (message: TMessage): message is IMessageText => {
  return message.type === 'text' && message.position === 'left' && !message.hidden;
};

const stripSkillSuggestPreserveWhitespace = (content: string): string => {
  return content.replace(/\[SKILL_SUGGEST\][\s\S]*?\[\/SKILL_SUGGEST\]/gi, '').replace(/\n{3,}/g, '\n\n');
};

const sanitizeAssistantText = (content: string): string => {
  return stripSkillSuggestPreserveWhitespace(stripThinkTags(content));
};

const normalizeTextForCopy = (message: TMessage): TMessage => {
  if (message.type !== 'text') {
    return message;
  }
  return {
    ...message,
    content: normalizeTextMessageContent((message as IMessageText).content),
  };
};

export const getLastAssistantText = (messageList: TMessage[], loading: boolean): string | null => {
  if (loading) {
    return null;
  }

  for (let index = messageList.length - 1; index >= 0; index -= 1) {
    const message = messageList[index];
    if (!isCopyableAssistantText(message)) {
      continue;
    }

    const sanitizedContent = sanitizeAssistantText(message.content.content);
    if (sanitizedContent.trim()) {
      return sanitizedContent;
    }
  }

  return null;
};

const createAbortError = (signal: AbortSignal): Error => {
  if (signal.reason instanceof Error) {
    return signal.reason;
  }
  const error = new Error(typeof signal.reason === 'string' ? signal.reason : 'The operation was aborted.');
  error.name = 'AbortError';
  return error;
};

export type IterateMessagePagesForCopy = (
  conversationId: string,
  options: {
    limit: number;
    contentMode: 'compact';
    signal?: AbortSignal;
  }
) => AsyncIterable<TMessage[]>;

export type ResolveLastAssistantTextForCopyOptions = {
  conversationId?: string;
  messageList: TMessage[];
  hasMoreAfter: boolean;
  loading: boolean;
  signal?: AbortSignal;
  loadLatestMessages?: (conversationId: string, signal?: AbortSignal) => Promise<TMessage[]>;
  iterateMessagePages?: IterateMessagePagesForCopy;
};

/**
 * Resolves the newest copyable assistant reply for `/copy`.
 *
 * When the visible message window is detached on an older anchor jump
 * (`hasMoreAfter === true`), scans pages backward from the latest page on
 * demand via `iterateConversationMessagePages` without accumulating history in
 * memory, stopping as soon as the first copyable assistant reply is found.
 * Never falls back to copying from the stale visible window `messageList`.
 */
export const resolveLastAssistantTextForCopy = async ({
  conversationId,
  messageList,
  hasMoreAfter,
  loading,
  signal,
  loadLatestMessages,
  iterateMessagePages,
}: ResolveLastAssistantTextForCopyOptions): Promise<string | null> => {
  if (loading) {
    return null;
  }

  if (!hasMoreAfter) {
    return getLastAssistantText(messageList, false);
  }

  if (!conversationId) {
    return null;
  }

  if (loadLatestMessages) {
    if (signal?.aborted) {
      throw createAbortError(signal);
    }
    const latestMessages = await loadLatestMessages(conversationId, signal);
    if (signal?.aborted) {
      throw createAbortError(signal);
    }
    return getLastAssistantText(latestMessages.map(normalizeTextForCopy), false);
  }

  const pages = (iterateMessagePages ?? iterateConversationMessagePages)(conversationId, {
    limit: DEFAULT_MESSAGE_PAGE_LIMIT,
    contentMode: 'compact',
    signal,
  });

  for await (const pageItems of pages) {
    if (signal?.aborted) {
      throw createAbortError(signal);
    }
    const candidate = getLastAssistantText(pageItems.map(normalizeTextForCopy), false);
    if (candidate) {
      return candidate;
    }
  }

  return null;
};
