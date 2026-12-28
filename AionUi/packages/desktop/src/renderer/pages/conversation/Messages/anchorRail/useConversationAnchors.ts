/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { isBackendHttpError } from '@/common/adapter/httpBridge';
import type { TMessage } from '@/common/chat/chatLib';
import { loadConversationTurns } from '@/renderer/utils/chat/messagePagination';
import { useEffect, useMemo, useRef, useState } from 'react';
import {
  buildMessageAnchors,
  mergeConversationAnchors,
  turnItemToMessageAnchor,
  type MessageAnchorItem,
} from './anchors';

export type UseConversationAnchorsOptions = {
  /** Gates the `/turns` request until the rail is actually wide enough to be visible. */
  enabled?: boolean;
};

/**
 * Anchors for a conversation's *whole* history, not just the pages currently held
 * in memory.
 *
 * Fetches the lightweight `/api/conversations/{id}/turns` index once when the rail
 * is visible, then merges in-memory turns on top so newly sent turns and incoming
 * replies appear immediately without re-querying history. When connected to an
 * older backend without `/turns` (HTTP 404), silently degrades to in-memory turns
 * without ever falling back to full-history pagination.
 */
export const useConversationAnchors = (
  conversationId: string | undefined,
  liveMessages: TMessage[],
  options: UseConversationAnchorsOptions = {}
): MessageAnchorItem[] => {
  const enabled = options.enabled ?? true;
  const [historyAnchors, setHistoryAnchors] = useState<MessageAnchorItem[]>([]);
  const activeConversationIdRef = useRef<string | undefined>(conversationId);
  const loadedConversationIdRef = useRef<string | undefined>(undefined);
  const inFlightConversationIdRef = useRef<string | undefined>(undefined);
  const mountedRef = useRef(true);
  const requestSeqRef = useRef(0);

  // Invalidate any in-flight response only when the hook unmounts (not when
  // `enabled` toggles while the container is resized narrow <-> wide).
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      inFlightConversationIdRef.current = undefined;
      requestSeqRef.current += 1;
    };
  }, []);

  // Drop the previous conversation's ticks immediately so the rail never shows
  // one conversation's anchors while another is open.
  useEffect(() => {
    activeConversationIdRef.current = conversationId;
    loadedConversationIdRef.current = undefined;
    inFlightConversationIdRef.current = undefined;
    requestSeqRef.current += 1;
    setHistoryAnchors([]);
  }, [conversationId]);

  useEffect(() => {
    if (!conversationId || !enabled) {
      return;
    }
    if (loadedConversationIdRef.current === conversationId || inFlightConversationIdRef.current === conversationId) {
      return;
    }

    const targetConversationId = conversationId;
    const seq = ++requestSeqRef.current;
    inFlightConversationIdRef.current = targetConversationId;

    void loadConversationTurns(targetConversationId)
      .then((response) => {
        if (
          !mountedRef.current ||
          requestSeqRef.current !== seq ||
          activeConversationIdRef.current !== targetConversationId
        ) {
          return;
        }
        inFlightConversationIdRef.current = undefined;
        loadedConversationIdRef.current = targetConversationId;
        setHistoryAnchors(response.items.map(turnItemToMessageAnchor));
      })
      .catch((error) => {
        if (
          !mountedRef.current ||
          requestSeqRef.current !== seq ||
          activeConversationIdRef.current !== targetConversationId
        ) {
          return;
        }
        inFlightConversationIdRef.current = undefined;
        // Older backends without `/turns` return 404: degrade silently to in-memory
        // live anchors and mark settled for this conversation so resizing does not
        // spam 404s. Never fall back to full-history message pagination.
        if (isBackendHttpError(error) && error.status === 404) {
          loadedConversationIdRef.current = targetConversationId;
        }
        setHistoryAnchors([]);
      });
  }, [conversationId, enabled]);

  const liveAnchors = useMemo(() => {
    if (!conversationId) return [];
    const scoped = liveMessages.filter(
      (message) => !message.conversation_id || message.conversation_id === conversationId
    );
    return buildMessageAnchors(scoped);
  }, [conversationId, liveMessages]);

  return useMemo(() => mergeConversationAnchors(historyAnchors, liveAnchors), [historyAnchors, liveAnchors]);
};
