/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { type PropsWithChildren } from 'react';
import { act, fireEvent, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { ipcBridge } from '@/common';
import type { IConversationTurnCompletedEvent, IResponseMessage } from '@/common/adapter/ipcBridge';
import type {
  IMessageAcpToolCall,
  IMessagePermission,
  IMessageText,
  IMessageToolGroup,
  TMessage,
} from '@/common/chat/chatLib';
import type { MessageFileChangesProps } from '@/renderer/pages/conversation/Messages/MessageFileChanges';
import {
  MessageListLoadingProvider,
  MessageListProvider,
  MessagePaginationProvider,
  useUpdateMessageList,
} from '@/renderer/pages/conversation/Messages/hooks';
import MessageList from '@/renderer/pages/conversation/Messages/MessageList';
import { CHAT_MESSAGE_JUMP_EVENT } from '@/renderer/utils/chat/chatMinimapEvents';
import { resetTurnStepsStateForTests } from '@/renderer/utils/chat/turnStepsGrouping';

const { parseDiffMock, useTeamPermissionMock, mockTranslationOverrides } = vi.hoisted(() => ({
  parseDiffMock: vi.fn(),
  useTeamPermissionMock: vi.fn(),
  mockTranslationOverrides: {} as Record<string, string>,
}));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: { defaultValue?: string }) =>
      mockTranslationOverrides[key] ?? options?.defaultValue ?? key,
  }),
}));

vi.mock('react-router-dom', () => ({
  useLocation: () => ({
    key: 'location-key',
    state: {},
  }),
}));

vi.mock('@arco-design/web-react', async () => {
  const actual = await vi.importActual<typeof import('@arco-design/web-react')>('@arco-design/web-react');
  return {
    ...actual,
    Image: {
      PreviewGroup: ({ children }: PropsWithChildren) => <>{children}</>,
    },
    Spin: () => <span data-testid='arco-spin'>spin</span>,
  };
});

let mockConversationId = 'conversation-1';
vi.mock('@/renderer/hooks/context/ConversationContext', () => ({
  useConversationContextSafe: () => ({ conversation_id: mockConversationId, type: 'aionrs' }),
}));

vi.mock('@/renderer/pages/team/hooks/TeamPermissionContext', () => ({
  useTeamPermission: useTeamPermissionMock,
}));

let mockIsProcessing = false;
vi.mock('@/renderer/pages/conversation/runtime/useConversationRuntimeView', () => ({
  useConversationRuntimeView: () => ({ isProcessing: mockIsProcessing }),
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
  default: ({
    message,
    showCopyRow,
    isStepItem,
  }: {
    message: IMessageText;
    showCopyRow?: boolean;
    isStepItem?: boolean;
  }) => (
    <div
      data-testid={`msgtext-${message.id}`}
      data-copy-row={String(showCopyRow ?? true)}
      data-step-item={String(Boolean(isStepItem))}
    >
      {message.content.content}
    </div>
  ),
}));

vi.mock('@/renderer/pages/conversation/Messages/components/MessageTips', () => ({
  default: () => <div>tips</div>,
}));

vi.mock('@/renderer/pages/conversation/Messages/components/MessageToolCall', () => ({
  default: () => <div>tool_call</div>,
}));

vi.mock('@/renderer/pages/conversation/Messages/components/MessageToolGroup', () => ({
  default: ({ message }: { message: IMessageToolGroup }) => (
    <div data-testid='tool-group' data-message-id={message.id}>
      tool_group
    </div>
  ),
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
  default: ({ message }: { message: IMessageAcpToolCall }) => (
    <div
      data-testid='acp-tool-call'
      data-message-id={message.id}
      data-diff-count={message.content.update.content?.filter((item) => item.type === 'diff').length ?? 0}
    >
      acp_tool_call
    </div>
  ),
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
  default: ({
    messages,
    expanded,
    onToggle,
  }: {
    messages: Array<IMessageToolGroup | IMessageAcpToolCall>;
    expanded?: boolean;
    onToggle?: () => void;
  }) => (
    <div
      data-testid='tool-summary'
      data-expanded={expanded === undefined ? undefined : String(expanded)}
      onClick={onToggle}
    >
      {messages.map((message) => message.id).join(',')}
    </div>
  ),
}));

vi.mock('@/renderer/pages/conversation/Messages/MessageFileChanges', () => ({
  __esModule: true,
  default: ({ diffsChanges, startedAt, completedAt, durationMs }: MessageFileChangesProps) => (
    <div
      data-testid='file-changes'
      data-file-count={diffsChanges?.length ?? 0}
      data-started-at={startedAt === undefined ? '' : String(startedAt)}
      data-completed-at={completedAt === undefined ? '' : String(completedAt)}
      data-duration-ms={durationMs === undefined ? '' : String(durationMs)}
    >
      file_changes
    </div>
  ),
  parseDiff: parseDiffMock,
}));

vi.mock('@/renderer/pages/conversation/Messages/components/SelectionReplyButton', () => ({
  default: () => null,
}));

vi.mock('@icon-park/react', () => ({
  Down: () => <span>down</span>,
  Checklist: () => <span>checklist</span>,
  Right: () => <span>right</span>,
}));

function createTextMessage(): IMessageText {
  return {
    id: 'message-1',
    msg_id: 'msg-1',
    conversation_id: 'conversation-1',
    type: 'text',
    position: 'left',
    content: {
      content: 'streaming reply',
    },
    created_at: 1,
  };
}

type AcpToolCallOptions = {
  id?: string;
  status?: IMessageAcpToolCall['content']['update']['status'];
  content?: IMessageAcpToolCall['content']['update']['content'];
  truncated?: boolean;
};

function createAcpToolCall({
  id = 'acp-edit-1',
  status = 'completed',
  content,
  truncated = false,
}: AcpToolCallOptions = {}): IMessageAcpToolCall {
  return {
    id,
    msg_id: id,
    conversation_id: 'conversation-1',
    type: 'acp_tool_call',
    position: 'left',
    content: {
      session_id: 'session-1',
      ...(truncated
        ? {
            _compact: {
              truncated: true,
              original_size: 90000,
              preview_chars: 4096,
            },
          }
        : {}),
      update: {
        sessionUpdate: 'tool_call_update',
        tool_call_id: id,
        status,
        title: 'Edit file',
        kind: 'edit',
        content,
      },
    },
    created_at: 2,
  } as IMessageAcpToolCall;
}

function createToolGroup(content: IMessageToolGroup['content'], id = 'tool-group-1'): IMessageToolGroup {
  return {
    id,
    msg_id: id,
    conversation_id: 'conversation-1',
    type: 'tool_group',
    position: 'left',
    content,
    created_at: 2,
  };
}

function Wrapper({
  children,
  messages = [createTextMessage()],
  loading = false,
}: PropsWithChildren<{ messages?: TMessage[]; loading?: boolean }>): JSX.Element {
  return (
    <MessageListLoadingProvider value={loading}>
      <MessagePaginationProvider
        value={{ hasMoreBefore: false, hasMoreAfter: false, isLoadingBefore: false, isLoadingAnchor: false }}
      >
        <MessageListProvider value={messages}>{children}</MessageListProvider>
      </MessagePaginationProvider>
    </MessageListLoadingProvider>
  );
}

function ReplaceMessagesButton({ messages }: { messages: TMessage[] }): JSX.Element {
  const updateMessages = useUpdateMessageList();
  return <button onClick={() => updateMessages(messages)}>replace messages</button>;
}

describe('MessageList', () => {
  let responseStreamListeners: Set<(msg: IResponseMessage) => void>;
  let turnCompletedListeners: Set<(evt: IConversationTurnCompletedEvent) => void>;

  beforeEach(() => {
    mockConversationId = 'conversation-1';
    mockIsProcessing = false;
    for (const key of Object.keys(mockTranslationOverrides)) {
      delete mockTranslationOverrides[key];
    }
    resetTurnStepsStateForTests();
    responseStreamListeners = new Set();
    turnCompletedListeners = new Set();
    vi.spyOn(ipcBridge.conversation.responseStream, 'on').mockImplementation((cb) => {
      responseStreamListeners.add(cb);
      return () => {
        responseStreamListeners.delete(cb);
      };
    });
    vi.spyOn(ipcBridge.conversation.turnCompleted, 'on').mockImplementation((cb) => {
      turnCompletedListeners.add(cb);
      return () => {
        turnCompletedListeners.delete(cb);
      };
    });
    vi.spyOn(ipcBridge.conversation.listChanged, 'on').mockImplementation(() => () => {});
    parseDiffMock.mockReset();
    parseDiffMock.mockReturnValue({
      file_name: 'file.ts',
      fullPath: '/workspace/file.ts',
      insertions: 1,
      deletions: 1,
      diff: 'diff',
    });
    useTeamPermissionMock.mockReturnValue(null);
  });

  it('never renders a plan as a stream row (it belongs to ConversationPlanBar)', () => {
    // A plan is a replaceable snapshot pinned above the send box, not a message.
    // Filtered rather than rendered as null: a null row still occupies a slot.
    render(
      <>
        <MessageList />
        <ReplaceMessagesButton
          messages={[
            {
              id: 'text-before',
              msg_id: 'turn-a',
              conversation_id: 'conversation-1',
              type: 'text',
              position: 'left',
              created_at: 1,
              content: { content: 'before the plan' },
            } as TMessage,
            {
              id: 'plan:turn-a',
              msg_id: 'turn-a',
              conversation_id: 'conversation-1',
              type: 'plan',
              position: 'left',
              created_at: 2,
              content: { entries: [{ content: 'PLAN_ENTRY_MARKER', status: 'pending' }] },
            } as TMessage,
            {
              id: 'text-after',
              msg_id: 'turn-b',
              conversation_id: 'conversation-1',
              type: 'text',
              position: 'left',
              created_at: 3,
              content: { content: 'after the plan' },
            } as TMessage,
          ]}
        />
      </>,
      { wrapper: ({ children }) => <Wrapper>{children}</Wrapper> }
    );

    fireEvent.click(screen.getByText('replace messages'));

    // Assert on the ROW, not on rendered entry text: this file stubs the message
    // components, so entry text would be absent either way and the test would
    // pass against the unfixed code.
    const content = screen.getByTestId('message-list-content');
    expect(content.querySelectorAll('[data-message-type="plan"]')).toHaveLength(0);
    expect(content.querySelectorAll('[data-message-type="text"]')).toHaveLength(2);
    expect(screen.getByText('before the plan')).toBeInTheDocument();
    expect(screen.getByText('after the plan')).toBeInTheDocument();
  });

  it('renders message rows with external margin spacing in the plain scroll list', () => {
    render(<MessageList />, {
      wrapper: ({ children }) => <Wrapper>{children}</Wrapper>,
    });

    expect(screen.getByTestId('message-list-scroller')).toBeInTheDocument();
    expect(screen.getByTestId('message-list-content')).toBeInTheDocument();

    const messageRow = screen.getByTestId('message-text-left');
    expect(messageRow.className).toContain('m-t-10px');
    expect(messageRow.className).not.toContain('pt-10px');
  });

  it('uses container-responsive fluid width for standalone message rows', () => {
    render(<MessageList />, {
      wrapper: ({ children }) => <Wrapper>{children}</Wrapper>,
    });

    const messageRow = screen.getByTestId('message-text-left');
    expect(messageRow.className).toContain('chat-surface-fluid');
    expect(messageRow.className).not.toContain('w-[calc(100%-24px)]');
    expect(messageRow.className).not.toContain('md:w-[calc(100%-clamp(80px,10vw,240px))]');
    expect(messageRow.className).not.toContain('max-w-780px');
  });

  it('uses the same container-responsive width in team mode', () => {
    // Team and standalone rows share one class. Width is decided by the column the
    // rows are given, not by the mode: `.chat-surface-fluid` is full-width until
    // its container passes the gutter threshold. A team parallel column (~400px)
    // therefore still renders full width, while team single view — which fills the
    // chat area — gets the same gutters as a standalone conversation, leaving room
    // for the anchor rail instead of crowding the text.
    useTeamPermissionMock.mockReturnValue({
      isTeamMode: true,
      isLeaderAgent: true,
      leaderConversationId: 'conversation-1',
      allConversationIds: ['conversation-1'],
      propagateMode: vi.fn(),
      warmupSession: vi.fn().mockResolvedValue(undefined),
    });

    render(<MessageList />, {
      wrapper: ({ children }) => <Wrapper>{children}</Wrapper>,
    });

    const messageRow = screen.getByTestId('message-text-left');
    expect(messageRow.className).toContain('chat-surface-fluid');
    // No hardcoded viewport-based widths: the container query owns the breakpoint.
    expect(messageRow.className).not.toContain('w-[calc(100%-24px)]');
    expect(messageRow.className).not.toContain('md:w-[calc(100%-clamp(80px,10vw,240px))]');
  });

  it('shows the copy row only on the last AI text of each turn', () => {
    // Turn 1: thinking + text(a) + tool + text(b) -> row only on text(b).
    // A user message ends the turn. Turn 2: text(c) -> row on text(c).
    const messages = [
      { id: 'think-1', type: 'thinking', position: 'left', content: { content: 'thinking' }, created_at: 1 },
      { id: 'text-a', type: 'text', position: 'left', content: { content: 'a' }, created_at: 2 },
      { id: 'tool-1', type: 'tool_call', position: 'left', content: { content: 't' }, created_at: 3 },
      { id: 'text-b', type: 'text', position: 'left', content: { content: 'b' }, created_at: 4 },
      { id: 'user-1', type: 'text', position: 'right', content: { content: 'q' }, created_at: 5 },
      { id: 'text-c', type: 'text', position: 'left', content: { content: 'c' }, created_at: 6 },
    ] as unknown as IMessageText[];

    render(<MessageList />, {
      wrapper: ({ children }) => <Wrapper messages={messages}>{children}</Wrapper>,
    });

    // Last AI text of turn 1, user message, and turn 2's text keep their copy rows.
    expect(screen.getByTestId('msgtext-text-b').getAttribute('data-copy-row')).toBe('true');
    expect(screen.getByTestId('msgtext-user-1').getAttribute('data-copy-row')).toBe('true');
    expect(screen.getByTestId('msgtext-text-c').getAttribute('data-copy-row')).toBe('true');

    // Expand turn 1's collapsed steps if present to verify intermediate AI text hides the row.
    const toggle = screen.queryByTestId('turn-steps-toggle');
    if (toggle) {
      fireEvent.click(toggle);
    }
    expect(screen.getByTestId('msgtext-text-a').getAttribute('data-copy-row')).toBe('false');
  });

  it('withholds the streaming turn copy row but keeps earlier finished turns', () => {
    mockIsProcessing = true;
    // Turn 1 finished (text-a), then a user message, then turn 2 still streaming (text-b).
    const messages = [
      { id: 'text-a', type: 'text', position: 'left', content: { content: 'a' }, created_at: 1 },
      { id: 'user-1', type: 'text', position: 'right', content: { content: 'q' }, created_at: 2 },
      { id: 'text-b', type: 'text', position: 'left', content: { content: 'b' }, created_at: 3 },
    ] as unknown as IMessageText[];

    render(<MessageList />, {
      wrapper: ({ children }) => <Wrapper messages={messages}>{children}</Wrapper>,
    });

    // Earlier finished turn keeps its row even while a later turn streams.
    expect(screen.getByTestId('msgtext-text-a').getAttribute('data-copy-row')).toBe('true');
    // The in-progress final turn withholds its row until streaming ends.
    expect(screen.getByTestId('msgtext-text-b').getAttribute('data-copy-row')).toBe('false');
  });

  it('renders the empty slot when there are no messages', () => {
    render(<MessageList emptySlot={<div>empty state</div>} />, {
      wrapper: ({ children }) => <Wrapper messages={[]}>{children}</Wrapper>,
    });

    expect(screen.getByText('empty state')).toBeInTheDocument();
  });

  it('renders a skeleton while the initial message batch is loading', () => {
    render(<MessageList emptySlot={<div>empty state</div>} />, {
      wrapper: ({ children }) => (
        <Wrapper messages={[]} loading>
          {children}
        </Wrapper>
      ),
    });

    expect(screen.getByTestId('message-list-skeleton')).toBeInTheDocument();
    expect(screen.queryByText('empty state')).not.toBeInTheDocument();
  });

  it('renders complete ACP diffs through the specialized file-change message', () => {
    const message = createAcpToolCall({
      content: [
        { type: 'content', content: { type: 'text', text: 'updated both files' } },
        { type: 'diff', path: '/workspace/a.ts', old_text: 'old a', new_text: 'new a' },
        { type: 'diff', path: '/workspace/b.ts', old_text: 'old b', new_text: 'new b' },
      ],
    });

    render(<MessageList />, {
      wrapper: ({ children }) => <Wrapper messages={[message]}>{children}</Wrapper>,
    });

    expect(screen.getByTestId('acp-tool-call')).toHaveAttribute('data-diff-count', '2');
    expect(screen.queryByTestId('tool-summary')).not.toBeInTheDocument();
  });

  it('renders a newly created file when only new text is present', () => {
    const message = createAcpToolCall({
      content: [{ type: 'diff', path: '/workspace/new-file.ts', new_text: 'export const created = true;' }],
    });

    render(<MessageList />, {
      wrapper: ({ children }) => <Wrapper messages={[message]}>{children}</Wrapper>,
    });

    expect(screen.getByTestId('acp-tool-call')).toHaveAttribute('data-diff-count', '1');
    expect(screen.queryByTestId('tool-summary')).not.toBeInTheDocument();
  });

  it('keeps ACP calls without diffs in View Steps', () => {
    const message = createAcpToolCall({
      id: 'acp-read-1',
      content: [{ type: 'content', content: { type: 'text', text: 'file contents' } }],
    });

    render(<MessageList />, {
      wrapper: ({ children }) => <Wrapper messages={[message]}>{children}</Wrapper>,
    });

    expect(screen.getByTestId('tool-summary')).toHaveTextContent('acp-read-1');
    expect(screen.queryByTestId('acp-tool-call')).not.toBeInTheDocument();
  });

  it('keeps malformed ACP diffs in View Steps instead of showing misleading stats', () => {
    const message = createAcpToolCall({
      content: [
        { type: 'diff', path: '/workspace/valid.ts', old_text: 'old', new_text: 'new' },
        null,
        { type: 'diff', new_text: 'missing path' },
      ] as unknown as IMessageAcpToolCall['content']['update']['content'],
    });

    render(<MessageList />, {
      wrapper: ({ children }) => <Wrapper messages={[message]}>{children}</Wrapper>,
    });

    expect(screen.getByTestId('tool-summary')).toHaveTextContent(message.id);
    expect(screen.queryByTestId('acp-tool-call')).not.toBeInTheDocument();
  });

  it('keeps an ACP message without an update in View Steps', () => {
    const message = {
      ...createAcpToolCall({ id: 'acp-missing-update' }),
      content: { session_id: 'session-1' },
    } as unknown as IMessageAcpToolCall;

    render(<MessageList />, {
      wrapper: ({ children }) => <Wrapper messages={[message]}>{children}</Wrapper>,
    });

    expect(screen.getByTestId('tool-summary')).toHaveTextContent(message.id);
    expect(screen.queryByTestId('acp-tool-call')).not.toBeInTheDocument();
  });

  it('keeps truncated ACP diffs in View Steps instead of calculating stats from the preview', () => {
    const message = createAcpToolCall({
      truncated: true,
      content: [{ type: 'diff', path: '/workspace/file.ts', old_text: 'partial old', new_text: 'partial new' }],
    });

    render(<MessageList />, {
      wrapper: ({ children }) => <Wrapper messages={[message]}>{children}</Wrapper>,
    });

    expect(screen.getByTestId('tool-summary')).toHaveTextContent(message.id);
    expect(screen.queryByTestId('acp-tool-call')).not.toBeInTheDocument();
  });

  it('switches a running tool from View Steps when its completed update adds a diff', () => {
    const runningMessage = createAcpToolCall({ status: 'in_progress' });
    const completedMessage = createAcpToolCall({
      content: [{ type: 'diff', path: '/workspace/file.ts', old_text: 'old', new_text: 'new' }],
    });
    render(
      <Wrapper messages={[runningMessage]}>
        <MessageList />
        <ReplaceMessagesButton messages={[completedMessage]} />
      </Wrapper>
    );

    expect(screen.getByTestId('tool-summary')).toHaveTextContent(runningMessage.id);

    fireEvent.click(screen.getByText('replace messages'));

    expect(screen.getByTestId('acp-tool-call')).toHaveAttribute('data-message-id', completedMessage.id);
    expect(screen.queryByTestId('tool-summary')).not.toBeInTheDocument();
  });

  it('preserves surrounding tool summaries when an ACP edit contains multiple diffs', () => {
    const readMessage = createAcpToolCall({ id: 'acp-read-1' });
    const editMessage = createAcpToolCall({
      id: 'acp-edit-1',
      content: [
        { type: 'diff', path: '/workspace/a.ts', old_text: 'old a', new_text: 'new a' },
        { type: 'diff', path: '/workspace/b.ts', old_text: 'old b', new_text: 'new b' },
      ],
    });
    const executeMessage = createAcpToolCall({ id: 'acp-execute-1' });

    render(<MessageList />, {
      wrapper: ({ children }) => <Wrapper messages={[readMessage, editMessage, executeMessage]}>{children}</Wrapper>,
    });

    expect(screen.getByTestId('acp-tool-call')).toHaveAttribute('data-diff-count', '2');
    expect(screen.getAllByTestId('tool-summary')).toHaveLength(2);
    expect(screen.getAllByTestId('tool-summary').map((item) => item.textContent)).toEqual([
      'acp-read-1',
      'acp-execute-1',
    ]);
  });

  it('preserves the legacy single WriteFile summary path', () => {
    const message = createToolGroup([
      {
        call_id: 'write-1',
        description: 'Write file',
        name: 'WriteFile',
        render_output_as_markdown: false,
        result_display: {
          file_diff: 'diff --git a/file.ts b/file.ts\n-old\n+new',
          file_name: '/workspace/file.ts',
        },
        status: 'Success',
      },
    ]);

    render(<MessageList />, {
      wrapper: ({ children }) => <Wrapper messages={[message]}>{children}</Wrapper>,
    });

    expect(screen.getByTestId('file-changes')).toHaveAttribute('data-file-count', '1');
    expect(parseDiffMock).toHaveBeenCalledWith('diff --git a/file.ts b/file.ts\n-old\n+new', '/workspace/file.ts');
    expect(screen.queryByTestId('tool-summary')).not.toBeInTheDocument();
  });

  it('aggregates legacy groups containing only structured WriteFile results', () => {
    const message = createToolGroup([
      {
        call_id: 'write-1',
        description: 'Write file',
        name: 'WriteFile',
        render_output_as_markdown: false,
        result_display: {
          file_diff: 'diff --git a/file.ts b/file.ts\n-old\n+new',
          file_name: '/workspace/file.ts',
        },
        status: 'Success',
      },
      {
        call_id: 'write-2',
        description: 'Write second file',
        name: 'WriteFile',
        render_output_as_markdown: false,
        result_display: {
          file_diff: 'diff --git a/second.ts b/second.ts\n-old\n+new',
          file_name: '/workspace/second.ts',
        },
        status: 'Success',
      },
    ]);

    render(<MessageList />, {
      wrapper: ({ children }) => <Wrapper messages={[message]}>{children}</Wrapper>,
    });

    expect(screen.getByTestId('file-changes')).toHaveAttribute('data-file-count', '2');
    expect(parseDiffMock).toHaveBeenCalledTimes(2);
    expect(screen.queryByTestId('tool-summary')).not.toBeInTheDocument();
  });

  it('keeps mixed legacy tool groups in View Steps without dropping non-file tools', () => {
    const message = createToolGroup([
      {
        call_id: 'write-1',
        description: 'Write file',
        name: 'WriteFile',
        render_output_as_markdown: false,
        result_display: {
          file_diff: 'diff --git a/file.ts b/file.ts\n-old\n+new',
          file_name: '/workspace/file.ts',
        },
        status: 'Success',
      },
      {
        call_id: 'read-1',
        description: 'Read file',
        name: 'ReadFile',
        render_output_as_markdown: false,
        result_display: 'done',
        status: 'Success',
      },
    ]);

    render(<MessageList />, {
      wrapper: ({ children }) => <Wrapper messages={[message]}>{children}</Wrapper>,
    });

    expect(screen.getByTestId('tool-summary')).toHaveTextContent(message.id);
    expect(screen.queryByTestId('file-changes')).not.toBeInTheDocument();
    expect(screen.queryByTestId('tool-group')).not.toBeInTheDocument();
  });

  it('collapses intermediate steps when a reply finishes, replays in original order on click, and preserves expanded state across turns and conversation switches', () => {
    const turn1Messages: TMessage[] = [
      {
        id: 'user-q1',
        msg_id: 'user-q1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'right',
        content: { content: 'Inspect two files and answer' },
        created_at: 1,
      },
      { ...createAcpToolCall({ id: 'tool-step-1', status: 'completed' }), created_at: 2 },
      {
        id: 'progress-text-1',
        msg_id: 'progress-text-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: 'First tool done, running second tool...' },
        created_at: 3,
      },
      { ...createAcpToolCall({ id: 'tool-step-2', status: 'completed' }), created_at: 4 },
      {
        id: 'final-ans-1',
        msg_id: 'final-ans-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: 'Final answer for turn 1' },
        created_at: 5,
      },
    ];

    // 1. While reply is in progress, intermediate steps and progress text remain visible
    let nextMessages: TMessage[] = turn1Messages;
    mockIsProcessing = true;
    const { rerender, unmount } = render(
      <Wrapper messages={turn1Messages}>
        <MessageList />
        <ReplaceMessagesButton messages={nextMessages} />
      </Wrapper>
    );

    expect(screen.getByTestId('msgtext-user-q1')).toBeInTheDocument();
    expect(screen.getByTestId('msgtext-progress-text-1')).toBeInTheDocument();
    expect(screen.getByTestId('msgtext-final-ans-1')).toBeInTheDocument();
    expect(screen.getAllByTestId('tool-summary').map((el) => el.textContent)).toEqual(['tool-step-1', 'tool-step-2']);

    // 2. Reply finishes -> intermediate steps auto-collapse; question and final answer remain visible
    mockIsProcessing = false;
    rerender(
      <Wrapper messages={turn1Messages}>
        <MessageList />
        <ReplaceMessagesButton messages={nextMessages} />
      </Wrapper>
    );

    expect(screen.getByTestId('msgtext-user-q1')).toBeInTheDocument();
    expect(screen.getByTestId('msgtext-final-ans-1')).toBeInTheDocument();
    expect(screen.queryByTestId('msgtext-progress-text-1')).not.toBeInTheDocument();
    expect(screen.queryByTestId('tool-summary')).not.toBeInTheDocument();
    expect(screen.getByTestId('turn-steps-summary')).toHaveAttribute('data-expanded', 'false');
    expect(screen.getByTestId('turn-steps-toggle')).toHaveTextContent('View Steps · 3');

    // 3. Clicking the collapsed bar reveals all steps in exact chronological order
    fireEvent.click(screen.getByTestId('turn-steps-toggle'));
    expect(screen.getByTestId('turn-steps-summary')).toHaveAttribute('data-expanded', 'true');
    const body = screen.getByTestId('turn-steps-body');
    const orderedStepMarkers = Array.from(
      body.querySelectorAll('[data-testid="tool-summary"], [data-testid="msgtext-progress-text-1"]')
    ).map((el) => el.textContent);
    expect(orderedStepMarkers).toEqual(['tool-step-1', 'First tool done, running second tool...', 'tool-step-2']);

    // 4. Turn 2 starts and finishes -> user-expanded Turn 1 stays expanded while Turn 2 collapses
    const turn1And2Messages: TMessage[] = [
      ...turn1Messages,
      {
        id: 'user-q2',
        msg_id: 'user-q2',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'right',
        content: { content: 'Follow-up question' },
        created_at: 6,
      },
      { ...createAcpToolCall({ id: 'tool-step-3', status: 'completed' }), created_at: 7 },
      {
        id: 'progress-text-2',
        msg_id: 'progress-text-2',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: 'Turn 2 intermediate note' },
        created_at: 8,
      },
      {
        id: 'final-ans-2',
        msg_id: 'final-ans-2',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: 'Final answer for turn 2' },
        created_at: 9,
      },
    ];

    nextMessages = turn1And2Messages;
    mockIsProcessing = true;
    rerender(
      <Wrapper messages={turn1And2Messages}>
        <MessageList />
        <ReplaceMessagesButton messages={nextMessages} />
      </Wrapper>
    );
    fireEvent.click(screen.getByText('replace messages'));
    expect(screen.getByTestId('msgtext-progress-text-1')).toBeInTheDocument();
    expect(screen.getByTestId('msgtext-progress-text-2')).toBeInTheDocument();

    mockIsProcessing = false;
    rerender(
      <Wrapper messages={turn1And2Messages}>
        <MessageList />
        <ReplaceMessagesButton messages={nextMessages} />
      </Wrapper>
    );
    expect(screen.getByTestId('msgtext-progress-text-1')).toBeInTheDocument();
    expect(screen.queryByTestId('msgtext-progress-text-2')).not.toBeInTheDocument();
    expect(screen.getByTestId('msgtext-final-ans-2')).toBeInTheDocument();

    // 5. Switch to another conversation and switch back -> Turn 1 still stays expanded
    unmount();
    mockConversationId = 'conversation-2';
    const otherMount = render(
      <Wrapper messages={turn1And2Messages}>
        <MessageList />
      </Wrapper>
    );
    expect(screen.queryByTestId('msgtext-progress-text-1')).not.toBeInTheDocument();
    otherMount.unmount();

    mockConversationId = 'conversation-1';
    render(
      <Wrapper messages={turn1And2Messages}>
        <MessageList />
      </Wrapper>
    );
    expect(screen.getByTestId('msgtext-progress-text-1')).toBeInTheDocument();
    expect(screen.queryByTestId('msgtext-progress-text-2')).not.toBeInTheDocument();
  });

  it('tracks responseStream + turnCompleted when runtimeView.isProcessing is false (Team/WebUI) and never hides pending permission prompts', () => {
    const messages: TMessage[] = [
      {
        id: 'user-q1',
        msg_id: 'user-q1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'right',
        content: { content: 'Background team wake' },
        created_at: 1,
      },
      { ...createAcpToolCall({ id: 'team-tool-1', status: 'completed' }), created_at: 2 },
      {
        id: 'team-progress-1',
        msg_id: 'team-progress-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: 'Teammate working...' },
        created_at: 3,
      },
      {
        id: 'team-final-1',
        msg_id: 'team-final-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: 'Teammate done.' },
        created_at: 4,
      },
    ];

    // runtimeView.isProcessing stays false in Team background wake
    mockIsProcessing = false;
    const { unmount } = render(
      <Wrapper messages={messages}>
        <MessageList />
      </Wrapper>
    );

    expect(screen.queryByTestId('msgtext-team-progress-1')).not.toBeInTheDocument();

    // Stream frame wakes active turn state
    act(() => {
      responseStreamListeners.forEach((cb) =>
        cb({
          conversation_id: 'conversation-1',
          msg_id: 'team-final-1',
          type: 'content',
          data: 'streaming',
        } as IResponseMessage)
      );
    });
    expect(screen.getByTestId('msgtext-team-progress-1')).toBeInTheDocument();

    // Permission frame keeps turn expanded
    act(() => {
      responseStreamListeners.forEach((cb) =>
        cb({
          conversation_id: 'conversation-1',
          msg_id: 'perm-1',
          type: 'acp_permission',
          data: { tool_call: { tool_call_id: 'call-1' } },
        } as unknown as IResponseMessage)
      );
    });
    expect(screen.getByTestId('msgtext-team-progress-1')).toBeInTheDocument();

    // turnCompleted clears active turn state and auto-collapses steps
    act(() => {
      turnCompletedListeners.forEach((cb) =>
        cb({
          session_id: 'conversation-1',
          turn_id: 'turn-team-1',
          state: 'ai_waiting_input',
          runtime: { is_processing: false } as unknown as IConversationTurnCompletedEvent['runtime'],
          last_message: { content: null, created_at: 5 },
        })
      );
    });
    expect(screen.queryByTestId('msgtext-team-progress-1')).not.toBeInTheDocument();
    expect(screen.getByTestId('msgtext-team-final-1')).toBeInTheDocument();
    unmount();

    // Trailing permission card on mount stays visible and keeps preceding tool step expanded
    const pausedPermissionMessages: TMessage[] = [
      {
        id: 'user-perm',
        msg_id: 'user-perm',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'right',
        content: { content: 'Run dangerous command' },
        created_at: 10,
      },
      { ...createAcpToolCall({ id: 'pre-perm-tool', status: 'completed' }), created_at: 11 },
      {
        id: 'perm-card-1',
        msg_id: 'perm-card-1',
        conversation_id: 'conversation-1',
        type: 'permission',
        position: 'left',
        content: {
          id: 'perm-card-1',
          call_id: 'call-perm-1',
          description: 'Allow command?',
          options: [{ label: 'Allow', value: 'allow' }],
        },
        created_at: 12,
      } as IMessagePermission,
    ];

    render(
      <Wrapper messages={pausedPermissionMessages}>
        <MessageList />
      </Wrapper>
    );
    expect(screen.getByText('permission')).toBeInTheDocument();
    expect(screen.getByTestId('tool-summary')).toHaveAttribute('data-expanded', 'true');
  });

  it('controls single tool_summary directly without nested turn_steps wrapper', () => {
    const singleToolTurn: TMessage[] = [
      {
        id: 'user-s1',
        msg_id: 'user-s1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'right',
        content: { content: 'Read one file' },
        created_at: 1,
      },
      { ...createAcpToolCall({ id: 'single-tool-1', status: 'completed' }), created_at: 2 },
      {
        id: 'single-final-1',
        msg_id: 'single-final-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: 'Read completed.' },
        created_at: 3,
      },
    ];

    mockIsProcessing = true;
    const { rerender } = render(
      <Wrapper messages={singleToolTurn}>
        <MessageList />
      </Wrapper>
    );

    expect(screen.queryByTestId('turn-steps-summary')).not.toBeInTheDocument();
    expect(screen.getByTestId('tool-summary')).toHaveAttribute('data-expanded', 'true');

    mockIsProcessing = false;
    rerender(
      <Wrapper messages={singleToolTurn}>
        <MessageList />
      </Wrapper>
    );

    expect(screen.queryByTestId('turn-steps-summary')).not.toBeInTheDocument();
    expect(screen.getByTestId('tool-summary')).toHaveAttribute('data-expanded', 'false');

    fireEvent.click(screen.getByTestId('tool-summary'));
    expect(screen.getByTestId('tool-summary')).toHaveAttribute('data-expanded', 'true');
  });

  it('compensates message-list-scroller scrollTop when upper intermediate steps collapse so final answer stays anchored in viewport', () => {
    const messages: TMessage[] = [
      {
        id: 'user-anchor-1',
        msg_id: 'user-anchor-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'right',
        content: { content: 'Generate detailed report' },
        created_at: 1,
      },
      { ...createAcpToolCall({ id: 'anchor-tool-1', status: 'completed' }), created_at: 2 },
      {
        id: 'anchor-progress-1',
        msg_id: 'anchor-progress-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: 'Analyzing data...' },
        created_at: 3,
      },
      {
        id: 'anchor-final-1',
        msg_id: 'anchor-final-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: 'Long final report...' },
        created_at: 4,
      },
    ];

    let stepsHeight = 500;
    let scrollerScrollHeight = 1900;

    mockIsProcessing = true;
    const { rerender } = render(
      <Wrapper messages={messages}>
        <MessageList />
      </Wrapper>
    );

    const scroller = screen.getByTestId('message-list-scroller') as HTMLDivElement;
    const stepsWrapper = document.getElementById('message-turn-steps-anchor-tool-1') as HTMLDivElement;
    expect(stepsWrapper).toBeTruthy();

    Object.defineProperty(scroller, 'clientHeight', { configurable: true, get: () => 400 });
    Object.defineProperty(scroller, 'scrollHeight', { configurable: true, get: () => scrollerScrollHeight });
    Object.defineProperty(stepsWrapper, 'offsetTop', { configurable: true, get: () => 600 });
    Object.defineProperty(stepsWrapper, 'offsetHeight', { configurable: true, get: () => stepsHeight });

    // Trigger layout measurement while expanded (stepsWrapper occupies [600, 1100], final answer starts at 1100)
    scroller.scrollTop = 1100;
    rerender(
      <Wrapper messages={messages}>
        <MessageList />
      </Wrapper>
    );

    // Turn finishes: steps collapse from 500px -> 36px (delta = 464px), final answer moves up from 1100 -> 636
    stepsHeight = 36;
    scrollerScrollHeight = 1436;
    mockIsProcessing = false;
    rerender(
      <Wrapper messages={messages}>
        <MessageList />
      </Wrapper>
    );

    // scrollTop is compensated from 1100 -> 636 so the top of final answer stays at 0px in viewport
    expect(scroller.scrollTop).toBe(636);
  });

  it('auto-expands collapsed turn_steps when a message jump targets an internal step message', () => {
    const messages: TMessage[] = [
      {
        id: 'user-jump-1',
        msg_id: 'user-jump-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'right',
        content: { content: 'Find needle' },
        created_at: 1,
      },
      { ...createAcpToolCall({ id: 'jump-tool-1', status: 'completed' }), created_at: 2 },
      {
        id: 'jump-progress-1',
        msg_id: 'msg-jump-progress-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: 'Needle found in progress note' },
        created_at: 3,
      },
      {
        id: 'jump-final-1',
        msg_id: 'jump-final-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: 'Summary answer' },
        created_at: 4,
      },
    ];

    mockIsProcessing = false;
    render(
      <Wrapper messages={messages}>
        <MessageList />
      </Wrapper>
    );

    expect(screen.queryByTestId('msgtext-jump-progress-1')).not.toBeInTheDocument();

    act(() => {
      window.dispatchEvent(
        new CustomEvent(CHAT_MESSAGE_JUMP_EVENT, {
          detail: {
            conversation_id: 'conversation-1',
            messageId: 'jump-progress-1',
            align: 'center',
            behavior: 'smooth',
          },
        })
      );
    });

    expect(screen.getByTestId('turn-steps-summary')).toHaveAttribute('data-expanded', 'true');
    expect(screen.getByTestId('msgtext-jump-progress-1')).toBeInTheDocument();
  });

  it('renders MessageTurnSteps toggle as an accessible localized Arco Button operable via Enter and Space keys', async () => {
    mockTranslationOverrides['messages.viewSteps'] = '查看步骤';
    const user = userEvent.setup();
    const messages: TMessage[] = [
      {
        id: 'user-a11y-1',
        msg_id: 'user-a11y-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'right',
        content: { content: 'Check steps accessibility' },
        created_at: 1,
      },
      { ...createAcpToolCall({ id: 'a11y-tool-1', status: 'completed' }), created_at: 2 },
      {
        id: 'a11y-progress-1',
        msg_id: 'a11y-progress-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: 'Intermediate progress text' },
        created_at: 3,
      },
      {
        id: 'a11y-final-1',
        msg_id: 'a11y-final-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: 'Final answer' },
        created_at: 4,
      },
    ];

    render(
      <Wrapper messages={messages}>
        <MessageList />
      </Wrapper>
    );

    const toggle = screen.getByTestId('turn-steps-toggle');
    expect(toggle.tagName).toBe('BUTTON');
    expect(toggle).toHaveClass('arco-btn');
    expect(toggle).toHaveAttribute('aria-expanded', 'false');
    expect(toggle).toHaveTextContent('查看步骤 · 2');
    expect(toggle).not.toHaveTextContent('View Steps');

    toggle.focus();
    expect(toggle).toHaveFocus();

    await user.keyboard('{Enter}');
    expect(toggle).toHaveAttribute('aria-expanded', 'true');
    expect(screen.getByTestId('msgtext-a11y-progress-1')).toBeInTheDocument();

    await user.keyboard(' ');
    expect(toggle).toHaveAttribute('aria-expanded', 'false');
    expect(screen.queryByTestId('msgtext-a11y-progress-1')).not.toBeInTheDocument();
  });

  it('collapses progress text before an interleaved teammateMessage when the reply completes while keeping teammateMessage visible', () => {
    const messages: TMessage[] = [
      {
        id: 'user-tm-1',
        msg_id: 'user-tm-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'right',
        content: { content: 'Coordinate task' },
        created_at: 1,
      },
      { ...createAcpToolCall({ id: 'tm-tool-1', status: 'completed' }), created_at: 2 },
      {
        id: 'tm-progress-1',
        msg_id: 'tm-progress-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: 'Halfway progress note' },
        created_at: 3,
      },
      {
        id: 'tm-inbound-1',
        msg_id: 'tm-inbound-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: '@leader worker report', teammateMessage: true },
        created_at: 4,
      },
      { ...createAcpToolCall({ id: 'tm-tool-2', status: 'completed' }), created_at: 5 },
      {
        id: 'tm-final-1',
        msg_id: 'tm-final-1',
        conversation_id: 'conversation-1',
        type: 'text',
        position: 'left',
        content: { content: 'Unified final answer' },
        created_at: 6,
      },
    ];

    mockIsProcessing = false;
    render(
      <Wrapper messages={messages}>
        <MessageList />
      </Wrapper>
    );

    expect(screen.queryByTestId('msgtext-tm-progress-1')).not.toBeInTheDocument();
    expect(screen.getByTestId('msgtext-tm-inbound-1')).toBeInTheDocument();
    expect(screen.getByTestId('msgtext-tm-final-1')).toBeInTheDocument();
  });

  it('aggregates file_summary earliest startedAt and latest completedAt across WriteFile source messages and marks step text as isStepItem (029)', () => {
    vi.useFakeTimers();
    try {
      const base = new Date(2026, 11, 22, 22, 18, 0, 0).getTime();
      vi.setSystemTime(base + 60_000);

      parseDiffMock
        .mockReturnValueOnce({ file_name: 'a.ts', fullPath: '/w/a.ts', insertions: 1, deletions: 0, diff: '+a' })
        .mockReturnValueOnce({ file_name: 'b.ts', fullPath: '/w/b.ts', insertions: 2, deletions: 0, diff: '+b' });

      const wf1 = createToolGroup(
        [
          {
            call_id: 'wf-1',
            name: 'WriteFile',
            description: 'a.ts',
            render_output_as_markdown: false,
            status: 'Success',
            started_at: base + 1_000,
            completed_at: base + 3_000,
            result_display: { file_name: 'a.ts', file_diff: '+a' },
          },
        ],
        'tg-wf-1'
      );
      wf1.created_at = base + 1_000;

      const wf2 = createToolGroup(
        [
          {
            call_id: 'wf-2',
            name: 'WriteFile',
            description: 'b.ts',
            render_output_as_markdown: false,
            status: 'Success',
            started_at: base + 4_000,
            completed_at: base + 8_000,
            result_display: { file_name: 'b.ts', file_diff: '+b' },
          },
        ],
        'tg-wf-2'
      );
      wf2.created_at = base + 4_000;

      const messages: TMessage[] = [
        {
          id: 'u-wf',
          msg_id: 'u-wf',
          conversation_id: 'conversation-1',
          type: 'text',
          position: 'right',
          content: { content: 'Edit two files' },
          created_at: base,
        },
        wf1,
        wf2,
        {
          id: 'step-note',
          msg_id: 'step-note',
          conversation_id: 'conversation-1',
          type: 'text',
          position: 'left',
          content: { content: 'Updated both files.', started_at: base + 8_500, completed_at: base + 9_500 },
          created_at: base + 8_500,
        },
        {
          id: 'final-wf',
          msg_id: 'final-wf',
          conversation_id: 'conversation-1',
          type: 'text',
          position: 'left',
          content: { content: 'All edits complete.' },
          created_at: base + 10_000,
        },
      ];

      render(
        <Wrapper messages={messages}>
          <MessageList />
        </Wrapper>
      );

      // Collapsed turn_steps header shows full range 22:18:01 – 22:18:09 · 8s (8500ms)
      expect(screen.getByTestId('turn-steps-timing')).toHaveTextContent('22:18:01 – 22:18:09 · 8s');

      // Expand steps and verify file_summary aggregated both WriteFile entries & step text has isStepItem=true
      fireEvent.click(screen.getByTestId('turn-steps-toggle'));
      const fileChanges = screen.getByTestId('file-changes');
      expect(fileChanges).toHaveAttribute('data-file-count', '2');
      expect(fileChanges).toHaveAttribute('data-started-at', String(base + 1_000));
      expect(fileChanges).toHaveAttribute('data-completed-at', String(base + 8_000));
      expect(fileChanges).toHaveAttribute('data-duration-ms', '7000');

      expect(screen.getByTestId('msgtext-step-note')).toHaveAttribute('data-step-item', 'true');
      expect(screen.getByTestId('msgtext-final-wf')).toHaveAttribute('data-step-item', 'false');
    } finally {
      vi.useRealTimers();
    }
  });

  it.each([
    { bridge: false, expanded: true },
    { bridge: false, expanded: false },
    { bridge: true, expanded: true },
    { bridge: true, expanded: false },
  ])(
    'retains manual tool state when the supplement arrives (031, bridge=$bridge, expanded=$expanded)',
    ({ bridge, expanded }) => {
      const note = (id: string, content: string, created_at: number, teammateMessage = false): IMessageText => ({
        ...createTextMessage(),
        id,
        msg_id: id,
        backend_turn_id: 'shared',
        created_at,
        content: { content, teammateMessage },
      });
      const tool = (id: string, created_at: number): IMessageAcpToolCall => ({
        ...createAcpToolCall({ id, status: 'completed' }),
        backend_turn_id: 'shared',
        created_at,
      });
      const initial: TMessage[] = [
        note('report', '## Report', 1),
        note('progress', 'Checking...', 2),
        tool('first', 3),
        ...(bridge
          ? [note('teammate', 'Ready', 4, true), note('second-note', 'Verifying...', 5), tool('second', 6)]
          : []),
      ];
      const frame = (messages: TMessage[]) => (
        <Wrapper messages={initial}>
          <MessageList />
          <ReplaceMessagesButton messages={messages} />
        </Wrapper>
      );
      const { rerender } = render(frame(initial));
      const card = screen.getByText(bridge ? 'second' : 'first');
      fireEvent.click(card);
      expect(card).toHaveAttribute('data-expanded', 'true');
      if (!expanded) {
        fireEvent.click(card);
        expect(card).toHaveAttribute('data-expanded', 'false');
      }

      for (const text of ['Added', 'Added a supplement.']) {
        rerender(frame([...initial, note('supplement', text, 7)]));
        fireEvent.click(screen.getByText('replace messages'));
        const groups = screen.getAllByTestId('turn-steps-summary');
        expect(groups).toHaveLength(bridge ? 2 : 1);
        for (const group of groups) {
          expect(group).toHaveAttribute('data-expanded', String(expanded));
        }
        expect(screen.getByTestId('msgtext-supplement')).toBeInTheDocument();
        if (bridge) expect(screen.getByTestId('msgtext-teammate')).toBeInTheDocument();
      }
    }
  );

  it.each([true, false])(
    'keeps a prior answer grouped during an unfinished bridge and retains manual expansion=%s (031)',
    (expanded) => {
      const text = (id: string, created_at: number, teammateMessage = false): IMessageText => ({
        ...createTextMessage(),
        id,
        msg_id: id,
        backend_turn_id: 'shared',
        created_at,
        content: { content: id, teammateMessage },
      });
      const tool = (id: string, created_at: number) => ({
        ...createAcpToolCall({ id, status: 'completed' }),
        backend_turn_id: 'shared',
        created_at,
      });
      const initial = [tool('t1', 1), text('note', 2), tool('t2', 3), text('ans', 4)];
      const pending = [...initial, text('tm', 5, true), tool('t3', 6)];
      const frame = (messages: TMessage[]) => (
        <Wrapper messages={initial}>
          <MessageList />
          <ReplaceMessagesButton messages={messages} />
        </Wrapper>
      );
      const { rerender } = render(frame(initial));
      const advance = (messages: TMessage[]) => {
        rerender(frame(messages));
        fireEvent.click(screen.getByText('replace messages'));
      };
      expect(screen.getByTestId('turn-steps-summary')).toHaveAttribute('data-expanded', 'false');
      advance(pending);
      expect(screen.getByTestId('turn-steps-summary')).toHaveAttribute('data-expanded', 'false');
      expect(screen.queryByTestId('msgtext-note')).not.toBeInTheDocument();
      expect(screen.getByTestId('msgtext-ans')).toBeInTheDocument();
      fireEvent.click(screen.getByText('t3'));
      expect(screen.getByTestId('turn-steps-summary')).toHaveAttribute('data-expanded', 'true');
      if (!expanded) fireEvent.click(screen.getByText('t3'));
      for (const messages of [pending, [...pending, text('final', 7)]]) {
        advance(messages);
        expect(screen.getByTestId('turn-steps-summary')).toHaveAttribute('data-expanded', String(expanded));
        expect(screen.getByText('t3')).toHaveAttribute('data-expanded', String(expanded));
        expect(screen.getByTestId('msgtext-tm')).toBeInTheDocument();
      }
      expect(screen.getByTestId('msgtext-final')).toBeInTheDocument();
    }
  );

  it('keeps substantive answer visible outside independent step groups across repeated toggles, new messages, bridged teammate messages, and reload (031)', () => {
    vi.useFakeTimers();
    try {
      const base = new Date(2026, 11, 22, 22, 18, 0, 0).getTime();
      vi.setSystemTime(base + 60_000);

      const substantiveTableText = [
        '问题 029 与 030 交付说明：',
        '',
        '| 仓库 | 提交 | 说明 |',
        '| --- | --- | --- |',
        '| AionUi | cbfae02da | 步骤计时与技能治理 |',
        '',
        '- [ADR-0008](file:///J:/ExampleWorkspace/L/AionUi-src/docs/adr/0008.md)',
      ].join('\n');

      const tool1: IMessageAcpToolCall = {
        ...createAcpToolCall({ id: 't-031-1', status: 'completed' }),
        created_at: base + 1_000,
        content: {
          session_id: 'session-1',
          update: {
            sessionUpdate: 'tool_call_update',
            tool_call_id: 't-031-1',
            status: 'completed',
            title: 'Inspect repo',
            kind: 'read',
            started_at: base + 1_000,
            completed_at: base + 4_000,
          },
        },
      };
      const tool2: IMessageAcpToolCall = {
        ...createAcpToolCall({ id: 't-031-2', status: 'completed' }),
        created_at: base + 10_000,
        content: {
          session_id: 'session-1',
          update: {
            sessionUpdate: 'tool_call_update',
            tool_call_id: 't-031-2',
            status: 'completed',
            title: 'Patch doc',
            kind: 'edit',
            started_at: base + 10_000,
            completed_at: base + 15_000,
          },
        },
      };

      const baseMessages: TMessage[] = [
        {
          id: 'u-031',
          msg_id: 'u-031',
          conversation_id: 'conversation-1',
          type: 'text',
          position: 'right',
          content: { content: '完成 029/030 交付' },
          created_at: base,
        },
        tool1,
        {
          id: 'prog-031-1',
          msg_id: 'prog-031-1',
          conversation_id: 'conversation-1',
          type: 'text',
          position: 'left',
          content: { content: '核对五仓提交...', started_at: base + 4_100, completed_at: base + 5_000 },
          created_at: base + 4_100,
        },
        {
          id: 'ans-031',
          msg_id: 'ans-031',
          conversation_id: 'conversation-1',
          type: 'text',
          position: 'left',
          content: { content: substantiveTableText, started_at: base + 5_500, completed_at: base + 8_000 },
          created_at: base + 5_500,
        },
        tool2,
        {
          id: 'prog-031-2',
          msg_id: 'prog-031-2',
          conversation_id: 'conversation-1',
          type: 'text',
          position: 'left',
          content: { content: '修正文档第 9 行...', started_at: base + 15_100, completed_at: base + 16_000 },
          created_at: base + 15_100,
        },
        {
          id: 'sup-031',
          msg_id: 'sup-031',
          backend_turn_id: 'turn-031',
          conversation_id: 'conversation-1',
          type: 'text',
          position: 'left',
          content: {
            content: '补充副队长最终只读独立验收结论\n====\n全部实测一致。',
            started_at: base + 17_000,
            completed_at: base + 18_000,
          },
          created_at: base + 17_000,
        },
      ];

      let nextMessages: TMessage[] = baseMessages;
      mockIsProcessing = false;
      const { rerender, unmount } = render(
        <Wrapper messages={baseMessages}>
          <MessageList />
          <ReplaceMessagesButton messages={nextMessages} />
        </Wrapper>
      );

      // Both substantive answer and supplement remain visible when both step groups are collapsed
      const content = screen.getByTestId('message-list-content');
      const getVisibleOrder = () =>
        Array.from(
          content.querySelectorAll(
            '[data-testid="turn-steps-summary"], [data-testid="msgtext-ans-031"], [data-testid="msgtext-sup-031"]'
          )
        ).map((el) => el.getAttribute('data-testid'));
      expect(getVisibleOrder()).toEqual([
        'turn-steps-summary',
        'msgtext-ans-031',
        'turn-steps-summary',
        'msgtext-sup-031',
      ]);

      expect(screen.getByTestId('msgtext-ans-031')).toHaveAttribute('data-step-item', 'false');
      expect(screen.getByTestId('msgtext-sup-031')).toHaveAttribute('data-step-item', 'false');
      expect(screen.queryByTestId('msgtext-prog-031-1')).not.toBeInTheDocument();
      expect(screen.queryByTestId('msgtext-prog-031-2')).not.toBeInTheDocument();

      // Independent 029 timing ranges per step group
      const timings = screen.getAllByTestId('turn-steps-timing');
      expect(timings.map((el) => el.textContent)).toEqual(['22:18:01 – 22:18:05 · 4s', '22:18:10 – 22:18:16 · 6s']);

      // Repeatedly expand/collapse first and second groups independently: answers never duplicate or disappear
      const toggles = screen.getAllByTestId('turn-steps-toggle');
      expect(toggles).toHaveLength(2);

      fireEvent.click(toggles[0]);
      expect(screen.getByTestId('msgtext-prog-031-1')).toBeInTheDocument();
      expect(screen.queryByTestId('msgtext-prog-031-2')).not.toBeInTheDocument();
      expect(screen.getAllByTestId('msgtext-ans-031')).toHaveLength(1);
      expect(screen.getAllByTestId('msgtext-sup-031')).toHaveLength(1);

      fireEvent.click(toggles[1]);
      expect(screen.getByTestId('msgtext-prog-031-1')).toBeInTheDocument();
      expect(screen.getByTestId('msgtext-prog-031-2')).toBeInTheDocument();

      fireEvent.click(toggles[1]);
      expect(screen.getByTestId('msgtext-prog-031-1')).toBeInTheDocument();
      expect(screen.queryByTestId('msgtext-prog-031-2')).not.toBeInTheDocument();
      expect(screen.getAllByTestId('msgtext-ans-031')).toHaveLength(1);
      expect(screen.getAllByTestId('msgtext-sup-031')).toHaveLength(1);

      // User-expanded state on group 1 survives new incoming messages and a bridged teammate follow-up
      const followUpMessages: TMessage[] = [
        ...baseMessages,
        {
          ...createTextMessage(),
          id: 'bridge-note',
          msg_id: 'bridge-note',
          content: { content: 'Checking links...' },
          created_at: base + 18_500,
        },
        {
          id: 'tm-031-1',
          msg_id: 'tm-031-1',
          conversation_id: 'conversation-1',
          type: 'text',
          position: 'left',
          content: { content: '@leader 复核无误', teammateMessage: true },
          created_at: base + 19_000,
        },
        {
          ...createAcpToolCall({ id: 't-031-3', status: 'completed' }),
          backend_turn_id: 'turn-031',
          created_at: base + 20_000,
        },
        {
          id: 'sup-031-2',
          msg_id: 'sup-031-2',
          conversation_id: 'conversation-1',
          type: 'text',
          position: 'left',
          content: { content: '二次补充确认。' },
          created_at: base + 21_000,
        },
      ];
      nextMessages = followUpMessages;
      mockIsProcessing = true;
      rerender(
        <Wrapper messages={baseMessages}>
          <MessageList />
          <ReplaceMessagesButton messages={nextMessages} />
        </Wrapper>
      );
      fireEvent.click(screen.getByText('replace messages'));

      mockIsProcessing = false;
      rerender(
        <Wrapper messages={baseMessages}>
          <MessageList />
          <ReplaceMessagesButton messages={nextMessages} />
        </Wrapper>
      );

      // Only a real bridge can fold this note with the tool after the teammate.
      expect(screen.queryByTestId('msgtext-bridge-note')).not.toBeInTheDocument();
      expect(screen.getAllByTestId('turn-steps-summary')).toHaveLength(3);
      // Group 1 stayed expanded; group 2 & new tool group 3 stay collapsed; all answers & teammate msg remain visible
      expect(screen.getByTestId('msgtext-prog-031-1')).toBeInTheDocument();
      expect(screen.queryByTestId('msgtext-prog-031-2')).not.toBeInTheDocument();
      expect(screen.getByTestId('msgtext-ans-031')).toBeInTheDocument();
      expect(screen.getByTestId('msgtext-sup-031')).toBeInTheDocument();
      expect(screen.getByTestId('msgtext-tm-031-1')).toBeInTheDocument();
      expect(screen.getByTestId('msgtext-sup-031-2')).toBeInTheDocument();

      // Reload parity: fresh mount after clearing in-memory toggle state yields identical collapsed grouping & timings
      unmount();
      resetTurnStepsStateForTests();
      render(
        <Wrapper messages={baseMessages}>
          <MessageList />
        </Wrapper>
      );

      expect(screen.getAllByTestId('turn-steps-summary')).toHaveLength(2);
      expect(screen.getAllByTestId('turn-steps-timing').map((el) => el.textContent)).toEqual([
        '22:18:01 – 22:18:05 · 4s',
        '22:18:10 – 22:18:16 · 6s',
      ]);
      expect(screen.getByTestId('msgtext-ans-031')).toBeInTheDocument();
      expect(screen.getByTestId('msgtext-sup-031')).toBeInTheDocument();
      expect(screen.queryByTestId('msgtext-prog-031-1')).not.toBeInTheDocument();
      expect(screen.queryByTestId('msgtext-prog-031-2')).not.toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });
});
