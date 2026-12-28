/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type { ConversationTurnItem } from '@/common/adapter/ipcBridge';
import type { TMessage } from '@/common/chat/chatLib';
import {
  isTextMessage,
  normalizeText,
  truncate,
} from '@/renderer/pages/conversation/components/ConversationTitleMinimap/minimapUtils';

/** One user message rendered as a tick on the anchor rail. */
export type MessageAnchorItem = {
  /** 1-based turn number, shown in the preview card. */
  index: number;
  /** Truncated user question for the preview card. */
  question: string;
  /** Truncated first AI reply of the turn; empty when the turn has no reply yet. */
  answer: string;
  /** Message id used to scroll the chat area to this turn. */
  messageId: string;
  msgId?: string;
  createdAt?: number;
};

const PREVIEW_MAX_LEN = 120;

export const turnItemToMessageAnchor = (item: ConversationTurnItem): MessageAnchorItem => ({
  index: item.index,
  question: item.question,
  answer: item.answer,
  messageId: item.message_id,
  msgId: item.msg_id,
  createdAt: item.created_at,
});

/**
 * Collects the user messages of a conversation into rail anchors.
 *
 * Only user (right-positioned) text messages become ticks — mirroring the
 * conversation search panel's turn model — and each anchor carries the first AI
 * reply of its turn so the hover card can show a two-line preview.
 */
export const buildMessageAnchors = (messages: TMessage[]): MessageAnchorItem[] => {
  const anchors: MessageAnchorItem[] = [];
  let current: MessageAnchorItem | null = null;

  for (const message of messages) {
    if (message.hidden) continue;
    if (!isTextMessage(message)) continue;

    const text = normalizeText(message.content.content || '');
    if (!text) continue;

    if (message.position === 'right') {
      if (current) anchors.push(current);
      current = {
        index: anchors.length + 1,
        question: truncate(text, PREVIEW_MAX_LEN),
        answer: '',
        messageId: message.id,
        msgId: message.msg_id,
        createdAt: message.created_at,
      };
      continue;
    }

    if (message.position === 'left' && current && !current.answer) {
      current.answer = truncate(text, PREVIEW_MAX_LEN);
    }
  }

  if (current) anchors.push(current);

  return anchors;
};

/**
 * Merges the full historical turn index with turns currently held in memory.
 *
 * Keeps every historical anchor, refreshes the latest turn's reply (or any
 * previously unanswered turn) from live memory, and appends newly created
 * in-memory turns that were not yet present when `/turns` was fetched.
 */
export const mergeConversationAnchors = (
  historyAnchors: MessageAnchorItem[],
  liveAnchors: MessageAnchorItem[]
): MessageAnchorItem[] => {
  if (historyAnchors.length === 0) {
    return liveAnchors;
  }
  if (liveAnchors.length === 0) {
    return historyAnchors;
  }

  const merged = historyAnchors.map((anchor) => ({ ...anchor }));
  const indexByMessageId = new Map<string, number>();
  const indexByMsgId = new Map<string, number>();

  for (let i = 0; i < merged.length; i += 1) {
    const item = merged[i];
    indexByMessageId.set(item.messageId, i);
    if (item.msgId) {
      indexByMsgId.set(item.msgId, i);
    }
  }

  const lastHistoryIdx = merged.length - 1;
  const lastHistoryCreatedAt = merged[lastHistoryIdx]?.createdAt;
  const appendedIds = new Set<string>();
  const appendedMsgIds = new Set<string>();
  let seenLastHistoryTurn = false;

  for (const live of liveAnchors) {
    const matchedIdx = indexByMessageId.get(live.messageId) ?? (live.msgId ? indexByMsgId.get(live.msgId) : undefined);

    if (matchedIdx !== undefined) {
      if (matchedIdx === lastHistoryIdx) {
        seenLastHistoryTurn = true;
      }
      const target = merged[matchedIdx];
      if (live.answer && (!target.answer || matchedIdx === lastHistoryIdx)) {
        target.answer = live.answer;
      }
      continue;
    }

    if (appendedIds.has(live.messageId) || (live.msgId && appendedMsgIds.has(live.msgId))) {
      continue;
    }

    const hasTimestampComparison =
      typeof live.createdAt === 'number' &&
      Number.isFinite(live.createdAt) &&
      typeof lastHistoryCreatedAt === 'number' &&
      Number.isFinite(lastHistoryCreatedAt);

    const isNewerTurn = hasTimestampComparison ? live.createdAt! >= lastHistoryCreatedAt! || seenLastHistoryTurn : true;

    if (!isNewerTurn) {
      continue;
    }

    const nextIndex = (merged[merged.length - 1]?.index ?? 0) + 1;
    merged.push({
      ...live,
      index: nextIndex,
    });
    appendedIds.add(live.messageId);
    if (live.msgId) {
      appendedMsgIds.add(live.msgId);
    }
  }

  return merged;
};
