/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { useEffect, type PropsWithChildren } from 'react';
import { act, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { BackendHttpError } from '@/common/adapter/httpBridge';
import type { ConversationTurnsResponse } from '@/common/adapter/ipcBridge';
import type { IMessageText, TMessage } from '@/common/chat/chatLib';
import {
  MessageListLoadingProvider,
  MessageListProvider,
  MessagePaginationProvider,
  useUpdateMessageList,
} from '@/renderer/pages/conversation/Messages/hooks';
import MessageList from '@/renderer/pages/conversation/Messages/MessageList';

const paginationMocks = vi.hoisted(() => ({
  loadConversationTurns: vi.fn(),
  loadAllConversationMessagesPaged: vi.fn(),
}));

let mockConversationId = 'conv-1';

vi.mock('@/common', () => ({
  ipcBridge: {
    conversation: {
      responseStream: { on: vi.fn(() => () => {}) },
      turnCompleted: { on: vi.fn(() => () => {}) },
      userCreated: { on: vi.fn(() => () => {}) },
      statusChanged: { on: vi.fn(() => () => {}) },
      confirmation: {
        list: { invoke: vi.fn().mockResolvedValue([]) },
        add: { on: vi.fn(() => () => {}) },
        update: { on: vi.fn(() => () => {}) },
        remove: { on: vi.fn(() => () => {}) },
      },
    },
    acpConversation: {
      responseStream: { on: vi.fn(() => () => {}) },
    },
    database: {
      getConversationMessages: { invoke: vi.fn() },
      getConversationTurns: { invoke: vi.fn() },
    },
  },
}));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string) => key,
  }),
}));

vi.mock('react-router-dom', () => ({
  useLocation: () => ({ key: 'loc-1', state: {} }),
}));

vi.mock('@arco-design/web-react', async () => {
  const actual = await vi.importActual<typeof import('@arco-design/web-react')>('@arco-design/web-react');
  return {
    ...actual,
    Image: {
      PreviewGroup: ({ children }: PropsWithChildren) => <>{children}</>,
    },
    Spin: () => <span>spin</span>,
  };
});

vi.mock('@/renderer/hooks/context/ConversationContext', () => ({
  useConversationContextSafe: () => ({ conversation_id: mockConversationId, type: 'aionrs' }),
}));

vi.mock('@/renderer/pages/team/hooks/TeamPermissionContext', () => ({
  useTeamPermission: () => undefined,
}));

vi.mock('@/renderer/pages/conversation/runtime/useConversationRuntimeView', () => ({
  useConversationRuntimeView: () => ({ isProcessing: false }),
}));

vi.mock('@/renderer/pages/conversation/Messages/artifacts', () => ({
  useConversationArtifacts: () => [],
}));

vi.mock('@/renderer/pages/conversation/Messages/useAutoScroll', () => ({
  useAutoScroll: () => ({
    handleScrollerRef: () => {},
    handleContentRef: () => {},
    handleScroll: () => {},
    handleWheel: () => {},
    handlePointerDown: () => {},
    showScrollButton: false,
    scrollToBottom: () => {},
    scrollElementIntoView: () => {},
    hideScrollButton: () => {},
  }),
}));

vi.mock('@/renderer/pages/conversation/Messages/components/MessageText', () => ({
  default: ({ message }: { message: IMessageText }) => (
    <div data-testid={`msg-${message.id}`}>{message.content.content}</div>
  ),
}));

vi.mock('@/renderer/pages/conversation/Messages/components/MessageTips', () => ({
  default: () => <div>tips</div>,
}));

vi.mock('@/renderer/pages/conversation/Messages/components/MessageToolCall', () => ({
  default: () => <div>tool_call</div>,
}));

vi.mock('@/renderer/pages/conversation/Messages/components/MessageToolGroup', () => ({
  default: () => <div>tool_group</div>,
}));

vi.mock('@/renderer/pages/conversation/Messages/components/MessageAgentStatus', () => ({
  default: () => <div>agent_status</div>,
}));

vi.mock('@/renderer/pages/conversation/Messages/components/MessagePermission', () => ({
  default: () => <div>permission</div>,
}));

vi.mock('@/renderer/pages/conversation/Messages/acp/MessageAcpPermission', () => ({
  default: () => <div>acp_permission</div>,
}));

vi.mock('@/renderer/pages/conversation/Messages/acp/MessageAcpToolCall', () => ({
  default: () => <div>acp_tool_call</div>,
}));

vi.mock('@/renderer/pages/conversation/Messages/components/MessagePlan', () => ({
  default: () => <div>plan</div>,
}));

vi.mock('@/renderer/pages/conversation/Messages/components/MessageThinking', () => ({
  default: () => <div>thinking</div>,
}));

vi.mock('@/renderer/pages/conversation/Messages/components/MessageCronTrigger', () => ({
  default: () => <div>cron_trigger</div>,
}));

vi.mock('@/renderer/pages/conversation/Messages/components/MessageSkillSuggest', () => ({
  default: () => <div>skill_suggest</div>,
}));

vi.mock('@/renderer/pages/conversation/Messages/components/MessageToolGroupSummary', () => ({
  default: () => <div>tool_summary</div>,
}));

vi.mock('@/renderer/pages/conversation/Messages/MessageFileChanges', () => ({
  __esModule: true,
  default: () => <div>file_changes</div>,
  parseDiff: vi.fn(),
}));

vi.mock('@/renderer/pages/conversation/Messages/components/SelectionReplyButton', () => ({
  default: () => null,
}));

vi.mock('@icon-park/react', () => ({
  Down: () => <span>down</span>,
  Checklist: () => <span>checklist</span>,
  Right: () => <span>right</span>,
}));

vi.mock('@/renderer/utils/chat/messagePagination', async () => {
  const actual = await vi.importActual<typeof import('@/renderer/utils/chat/messagePagination')>(
    '@/renderer/utils/chat/messagePagination'
  );
  return {
    ...actual,
    loadConversationTurns: (...args: unknown[]) => paginationMocks.loadConversationTurns(...args),
    loadAllConversationMessagesPaged: (...args: unknown[]) => paginationMocks.loadAllConversationMessagesPaged(...args),
  };
});

type ObservedEntry = {
  target: Element;
  callback: ResizeObserverCallback;
};

let observedEntries: ObservedEntry[] = [];
let initialHostRect = { width: 0, height: 0 };

class FakeResizeObserver implements ResizeObserver {
  private readonly callback: ResizeObserverCallback;

  constructor(callback: ResizeObserverCallback) {
    this.callback = callback;
  }

  observe(target: Element): void {
    observedEntries.push({ target, callback: this.callback });
  }

  unobserve(target: Element): void {
    observedEntries = observedEntries.filter((entry) => entry.target !== target);
  }

  disconnect(): void {
    observedEntries = observedEntries.filter((entry) => entry.callback !== this.callback);
  }
}

const triggerHostResize = (width: number, height = 640) => {
  initialHostRect = { width, height };
  const host = screen.getByTestId('message-anchor-rail-host');
  const matching = observedEntries.filter((entry) => entry.target === host);
  act(() => {
    for (const entry of matching) {
      entry.callback(
        [
          {
            target: host,
            contentRect: {
              width,
              height,
              x: 0,
              y: 0,
              top: 0,
              left: 0,
              right: width,
              bottom: height,
              toJSON: () => ({}),
            } as DOMRectReadOnly,
          } as ResizeObserverEntry,
        ],
        {} as ResizeObserver
      );
    }
  });
};

const makeTurnMessages = (n: number, conversationId = 'conv-1', answer = `answer ${n}`): TMessage[] =>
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

const makeTurnsResponse = (count: number): ConversationTurnsResponse => ({
  items: Array.from({ length: count }, (_, idx) => {
    const n = idx + 1;
    return {
      index: n,
      message_id: `u-${n}`,
      msg_id: `u-${n}`,
      created_at: n * 2,
      question: `question ${n}`,
      answer: `answer ${n}`,
    };
  }),
  total: count,
});

const MessageListSync: React.FC<{ messages: TMessage[] }> = ({ messages }) => {
  const updateList = useUpdateMessageList();
  useEffect(() => {
    updateList(() => messages);
  }, [messages, updateList]);
  return null;
};

const renderMessageList = (messages: TMessage[]) =>
  render(
    <MessageListLoadingProvider value={false}>
      <MessagePaginationProvider
        value={{ hasMoreBefore: false, hasMoreAfter: false, isLoadingBefore: false, isLoadingAnchor: false }}
      >
        <MessageListProvider value={messages}>
          <MessageListSync messages={messages} />
          <MessageList />
        </MessageListProvider>
      </MessagePaginationProvider>
    </MessageListLoadingProvider>
  );

describe('MessageList -> MessageAnchorRail -> /turns integration', () => {
  const originalGetBoundingClientRect = HTMLElement.prototype.getBoundingClientRect;

  beforeEach(() => {
    mockConversationId = 'conv-1';
    observedEntries = [];
    initialHostRect = { width: 0, height: 0 };
    paginationMocks.loadConversationTurns.mockReset();
    paginationMocks.loadAllConversationMessagesPaged.mockReset();

    vi.stubGlobal('ResizeObserver', FakeResizeObserver);
    HTMLElement.prototype.getBoundingClientRect = function () {
      if (this.getAttribute('data-testid') === 'message-anchor-rail-host') {
        return {
          width: initialHostRect.width,
          height: initialHostRect.height,
          x: 0,
          y: 0,
          top: 0,
          left: 0,
          right: initialHostRect.width,
          bottom: initialHostRect.height,
          toJSON: () => ({}),
        } as DOMRect;
      }
      return originalGetBoundingClientRect.call(this);
    };
  });

  afterEach(() => {
    HTMLElement.prototype.getBoundingClientRect = originalGetBoundingClientRect;
    vi.unstubAllGlobals();
  });

  it('emits 0 /turns requests when column is narrower than 720px, then fetches once when widened', async () => {
    initialHostRect = { width: 520, height: 640 };
    paginationMocks.loadConversationTurns.mockResolvedValue(makeTurnsResponse(5));

    renderMessageList([...makeTurnMessages(1), ...makeTurnMessages(2)]);

    expect(screen.getByTestId('message-anchor-rail-host')).toBeInTheDocument();
    expect(screen.queryByTestId('message-anchor-rail')).toBeNull();
    expect(paginationMocks.loadConversationTurns).not.toHaveBeenCalled();
    expect(paginationMocks.loadAllConversationMessagesPaged).not.toHaveBeenCalled();

    // Widen past the 720px breakpoint
    triggerHostResize(760, 640);

    await waitFor(() => expect(screen.getAllByTestId('message-anchor-tick')).toHaveLength(5));
    expect(paginationMocks.loadConversationTurns).toHaveBeenCalledTimes(1);
    expect(paginationMocks.loadConversationTurns).toHaveBeenCalledWith('conv-1');
    expect(paginationMocks.loadAllConversationMessagesPaged).not.toHaveBeenCalled();

    // Narrowing and re-widening the same conversation does not trigger duplicate requests
    triggerHostResize(600, 640);
    expect(screen.queryByTestId('message-anchor-rail')).toBeNull();
    triggerHostResize(840, 640);
    await waitFor(() => expect(screen.getAllByTestId('message-anchor-tick')).toHaveLength(5));
    expect(paginationMocks.loadConversationTurns).toHaveBeenCalledTimes(1);
  });

  it('does not issue duplicate /turns requests when resized narrow <-> wide while the first request is still pending', async () => {
    initialHostRect = { width: 520, height: 640 };
    let resolveTurns: ((res: ConversationTurnsResponse) => void) | undefined;
    paginationMocks.loadConversationTurns.mockImplementation(
      () =>
        new Promise<ConversationTurnsResponse>((resolve) => {
          resolveTurns = resolve;
        })
    );

    renderMessageList(makeTurnMessages(1));
    expect(paginationMocks.loadConversationTurns).not.toHaveBeenCalled();

    // Widen -> starts request #1 (pending), then oscillate narrow <-> wide before it settles.
    triggerHostResize(760, 640);
    expect(paginationMocks.loadConversationTurns).toHaveBeenCalledTimes(1);

    triggerHostResize(560, 640);
    expect(screen.queryByTestId('message-anchor-rail')).toBeNull();

    triggerHostResize(820, 640);
    expect(paginationMocks.loadConversationTurns).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveTurns?.(makeTurnsResponse(6));
    });

    await waitFor(() => expect(screen.getAllByTestId('message-anchor-tick')).toHaveLength(6));
    expect(paginationMocks.loadConversationTurns).toHaveBeenCalledTimes(1);
    expect(paginationMocks.loadAllConversationMessagesPaged).not.toHaveBeenCalled();
  });

  it('ignores stale /turns responses after switching conversations and extends long history with new live turns', async () => {
    initialHostRect = { width: 820, height: 640 };
    let resolveConv1: ((res: ConversationTurnsResponse) => void) | undefined;
    paginationMocks.loadConversationTurns.mockImplementation((id: string) => {
      if (id === 'conv-1') {
        return new Promise<ConversationTurnsResponse>((resolve) => {
          resolveConv1 = resolve;
        });
      }
      return Promise.resolve(makeTurnsResponse(10));
    });

    const { rerender } = renderMessageList(makeTurnMessages(1, 'conv-1'));
    expect(paginationMocks.loadConversationTurns).toHaveBeenCalledWith('conv-1');

    // Switch to conv-2 before conv-1 settles
    mockConversationId = 'conv-2';
    const conv2Initial = makeTurnMessages(10, 'conv-2');
    rerender(
      <MessageListLoadingProvider value={false}>
        <MessagePaginationProvider
          value={{ hasMoreBefore: false, hasMoreAfter: false, isLoadingBefore: false, isLoadingAnchor: false }}
        >
          <MessageListProvider value={conv2Initial}>
            <MessageListSync messages={conv2Initial} />
            <MessageList />
          </MessageListProvider>
        </MessagePaginationProvider>
      </MessageListLoadingProvider>
    );

    await waitFor(() => expect(screen.getAllByTestId('message-anchor-tick')).toHaveLength(10));

    // Late conv-1 response arrives — must be ignored
    await act(async () => {
      resolveConv1?.(makeTurnsResponse(40));
    });
    expect(screen.getAllByTestId('message-anchor-tick')).toHaveLength(10);

    // New turn 11 arrives in memory (while memory only holds turns 10..11 < history 10)
    const conv2Updated = [...makeTurnMessages(10, 'conv-2'), ...makeTurnMessages(11, 'conv-2')];
    rerender(
      <MessageListLoadingProvider value={false}>
        <MessagePaginationProvider
          value={{ hasMoreBefore: false, hasMoreAfter: false, isLoadingBefore: false, isLoadingAnchor: false }}
        >
          <MessageListProvider value={conv2Updated}>
            <MessageListSync messages={conv2Updated} />
            <MessageList />
          </MessageListProvider>
        </MessagePaginationProvider>
      </MessageListLoadingProvider>
    );

    await waitFor(() => expect(screen.getAllByTestId('message-anchor-tick')).toHaveLength(11));
    expect(paginationMocks.loadAllConversationMessagesPaged).not.toHaveBeenCalled();
  });

  it('degrades silently to live in-memory ticks on HTTP 404 without falling back to full message paging', async () => {
    initialHostRect = { width: 820, height: 640 };
    paginationMocks.loadConversationTurns.mockRejectedValue(
      new BackendHttpError({ method: 'GET', path: '/api/conversations/conv-1/turns', status: 404, body: 'Not Found' })
    );

    renderMessageList([...makeTurnMessages(1), ...makeTurnMessages(2), ...makeTurnMessages(3)]);

    await waitFor(() => expect(paginationMocks.loadConversationTurns).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(screen.getAllByTestId('message-anchor-tick')).toHaveLength(3));
    expect(paginationMocks.loadAllConversationMessagesPaged).not.toHaveBeenCalled();
  });
});
