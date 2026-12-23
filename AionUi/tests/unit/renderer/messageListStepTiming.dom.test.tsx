/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { type PropsWithChildren } from 'react';
import { act, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ipcBridge } from '@/common';
import type { IConversationTurnCompletedEvent, IResponseMessage } from '@/common/adapter/ipcBridge';
import { transformMessage, type TMessage } from '@/common/chat/chatLib';
import {
  buildMessageIndex,
  composeMessageWithIndex,
  MessageListLoadingProvider,
  MessageListProvider,
  MessagePaginationProvider,
  useUpdateMessageList,
} from '@/renderer/pages/conversation/Messages/hooks';
import MessageList from '@/renderer/pages/conversation/Messages/MessageList';
import { resetTurnStepsStateForTests } from '@/renderer/utils/chat/turnStepsGrouping';

const { responseStreamListeners, turnCompletedListeners } = vi.hoisted(() => ({
  responseStreamListeners: new Set<(message: IResponseMessage) => void>(),
  turnCompletedListeners: new Set<(event: IConversationTurnCompletedEvent) => void>(),
}));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: { defaultValue?: string }) => {
      if (key === 'common.unit.second_short') return 's';
      if (key === 'common.unit.minute_short') return 'm';
      if (key === 'messages.viewSteps') return 'View Steps';
      return options?.defaultValue ?? key;
    },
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
    Tooltip: ({ children }: PropsWithChildren) => <>{children}</>,
  };
});

vi.mock('@/renderer/hooks/context/ConversationContext', () => ({
  useConversationContextSafe: () => ({
    conversation_id: 'conv-b3',
    workspace: '/workspace/demo',
    type: 'acp',
  }),
}));

vi.mock('@/renderer/hooks/context/LayoutContext', () => ({
  useLayoutContext: () => ({ isMobile: false }),
}));

vi.mock('@/renderer/hooks/chat/useForkConversation', () => ({
  useForkConversation: () => vi.fn(),
}));

vi.mock('@/renderer/pages/conversation/Preview/hooks/useLocalFilePreview', () => ({
  useLocalFilePreview: () => vi.fn(),
}));

vi.mock('@/renderer/utils/model/agentLogo', () => ({
  useAgentLogos: () => [],
  resolveAgentLogo: () => null,
}));

vi.mock('@/renderer/pages/team/identity/TeamIdentityContext', () => ({
  useTeammateColor: () => undefined,
}));

vi.mock('@renderer/components/Markdown', () => ({
  default: ({ children }: PropsWithChildren) => <div>{children}</div>,
}));

vi.mock('@renderer/components/media/FilePreview', () => ({
  default: () => null,
}));

vi.mock('@renderer/components/media/HorizontalFileList', () => ({
  default: ({ children }: PropsWithChildren) => <div>{children}</div>,
}));

vi.mock('@/renderer/pages/conversation/Messages/components/SelectionReplyButton', () => ({
  default: () => null,
}));

vi.mock('@/renderer/pages/conversation/Messages/artifacts', () => ({
  useConversationArtifacts: () => [],
}));

vi.mock('@/renderer/pages/conversation/Messages/anchorRail', () => ({
  MessageAnchorRail: () => null,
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

let mockIsProcessing = false;
vi.mock('@/renderer/pages/conversation/runtime/useConversationRuntimeView', () => ({
  useConversationRuntimeView: () => ({ isProcessing: mockIsProcessing }),
}));

vi.mock('@/renderer/pages/conversation/Messages/components/MessageToolGroupSummary', () => ({
  default: ({ messages }: { messages: TMessage[] }) => (
    <div data-testid='tool-summary'>{messages.map((m) => m.id).join(',')}</div>
  ),
}));

const localMs = (h: number, m: number, s: number) => new Date(2026, 11, 22, h, m, s, 0).getTime();

let setMessagesExternal: ((next: TMessage[]) => void) | null = null;

const ListController: React.FC = () => {
  const updateList = useUpdateMessageList();
  setMessagesExternal = (next: TMessage[]) => updateList(() => next);
  return null;
};

const Wrapper: React.FC<PropsWithChildren<{ initialMessages: TMessage[] }>> = ({ children, initialMessages }) => (
  <MessageListLoadingProvider value={false}>
    <MessagePaginationProvider
      value={{
        hasMoreBefore: false,
        hasMoreAfter: false,
        isLoadingBefore: false,
        isLoadingAnchor: false,
      }}
    >
      <MessageListProvider value={initialMessages}>
        <ListController />
        {children}
      </MessageListProvider>
    </MessagePaginationProvider>
  </MessageListLoadingProvider>
);

describe('MessageList live progress text timing & plan parity (029 B3 & B4)', () => {
  let responseStreamOnSpy: ReturnType<typeof vi.spyOn>;
  let turnCompletedOnSpy: ReturnType<typeof vi.spyOn>;
  let listChangedOnSpy: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    vi.useFakeTimers();
    resetTurnStepsStateForTests();
    responseStreamListeners.clear();
    turnCompletedListeners.clear();
    mockIsProcessing = false;
    setMessagesExternal = null;

    responseStreamOnSpy = vi.spyOn(ipcBridge.conversation.responseStream, 'on').mockImplementation((cb) => {
      responseStreamListeners.add(cb);
      return () => {
        responseStreamListeners.delete(cb);
      };
    });
    turnCompletedOnSpy = vi.spyOn(ipcBridge.conversation.turnCompleted, 'on').mockImplementation((cb) => {
      turnCompletedListeners.add(cb);
      return () => {
        turnCompletedListeners.delete(cb);
      };
    });
    listChangedOnSpy = vi.spyOn(ipcBridge.conversation.listChanged, 'on').mockImplementation(() => () => {});
  });

  afterEach(() => {
    responseStreamOnSpy.mockRestore();
    turnCompletedOnSpy.mockRestore();
    listChangedOnSpy.mockRestore();
    vi.clearAllTimers();
    vi.useRealTimers();
  });

  it('ticks real Core content frames live, retains progress duration during following tool execution, and shows timestamp-only on final reply after turn end (B3)', () => {
    const base = localMs(22, 18, 0);
    vi.setSystemTime(base);

    const userMsg: TMessage = {
      id: 'user-1',
      msg_id: 'user-1',
      conversation_id: 'conv-b3',
      type: 'text',
      position: 'right',
      created_at: base - 1_000,
      content: { content: 'Inspect logs' },
    };

    let list: TMessage[] = [userMsg];
    const index = buildMessageIndex(list);

    const emitCoreFrame = (frame: IResponseMessage) => {
      act(() => {
        responseStreamListeners.forEach((cb) => cb(frame));
        const transformed = transformMessage(frame);
        if (transformed) {
          list = composeMessageWithIndex(transformed, list, index);
          setMessagesExternal?.(list);
        }
      });
    };

    render(
      <Wrapper initialMessages={list}>
        <MessageList />
      </Wrapper>
    );

    // 1. Real Core streaming content frame: has started_at, NO top-level status="work"
    emitCoreFrame({
      type: 'start',
      msg_id: 'seg-1',
      turn_id: 'turn-1',
      conversation_id: 'conv-b3',
      created_at: base,
      data: null,
    });
    emitCoreFrame({
      type: 'content',
      msg_id: 'seg-1',
      turn_id: 'turn-1',
      conversation_id: 'conv-b3',
      created_at: base,
      data: { content: 'Checking workspace...', started_at: base },
    });

    const seg1Row = document.getElementById(`message-${list[1].id}`) as HTMLElement;
    expect(within(seg1Row).getByTestId('message-text-timestamp')).toHaveTextContent('22:18:00 · <1s');

    act(() => {
      vi.advanceTimersByTime(3_000);
    });
    expect(within(seg1Row).getByTestId('message-text-timestamp')).toHaveTextContent('22:18:00 · 3s');

    // 2. Empty close frame freezes progress text at 4s
    act(() => {
      vi.advanceTimersByTime(1_000);
    });
    emitCoreFrame({
      type: 'content',
      msg_id: 'seg-1',
      turn_id: 'turn-1',
      conversation_id: 'conv-b3',
      created_at: base,
      status: 'finish',
      data: { content: '', started_at: base, completed_at: base + 4_000 },
    });
    expect(within(seg1Row).getByTestId('message-text-timestamp')).toHaveTextContent('22:18:00 · 4s');

    // 3. Tool starts executing (no final answer yet -> seg-1 stays top-level, MUST keep its 4s duration)
    emitCoreFrame({
      type: 'acp_tool_call',
      msg_id: 'seg-1',
      turn_id: 'turn-1',
      conversation_id: 'conv-b3',
      created_at: base + 4_000,
      data: {
        session_id: 's1',
        update: {
          sessionUpdate: 'tool_call',
          tool_call_id: 'tool-1',
          status: 'in_progress',
          title: 'Read file',
          kind: 'read',
          started_at: base + 4_000,
        },
      },
    });

    act(() => {
      vi.advanceTimersByTime(2_000);
    });
    const seg1RowDuringTool = document.getElementById(`message-${list[1].id}`) as HTMLElement;
    expect(within(seg1RowDuringTool).getByTestId('message-text-timestamp')).toHaveTextContent('22:18:00 · 4s');

    // 4. Tool finishes at +7s and final reply streams (ticks while streaming)
    act(() => {
      vi.advanceTimersByTime(1_000);
    });
    emitCoreFrame({
      type: 'acp_tool_call',
      msg_id: 'seg-1',
      turn_id: 'turn-1',
      conversation_id: 'conv-b3',
      created_at: base + 4_000,
      data: {
        session_id: 's1',
        update: {
          sessionUpdate: 'tool_call_update',
          tool_call_id: 'tool-1',
          status: 'completed',
          started_at: base + 4_000,
          completed_at: base + 7_000,
        },
      },
    });
    emitCoreFrame({
      type: 'content',
      msg_id: 'seg-2',
      turn_id: 'turn-1',
      conversation_id: 'conv-b3',
      created_at: base + 7_000,
      data: { content: 'All checks passed.', started_at: base + 7_000 },
    });

    const finalMsgId = list[3].id;
    const finalRowStreaming = document.getElementById(`message-${finalMsgId}`) as HTMLElement;
    act(() => {
      vi.advanceTimersByTime(2_000);
    });
    expect(within(finalRowStreaming).getByTestId('message-text-timestamp')).toHaveTextContent('22:18:07 · 2s');

    // 5. Final reply closes and turn finishes -> turn_steps collapses with 7s total, final reply shows timestamp ONLY
    act(() => {
      vi.advanceTimersByTime(1_000);
    });
    emitCoreFrame({
      type: 'content',
      msg_id: 'seg-2',
      turn_id: 'turn-1',
      conversation_id: 'conv-b3',
      created_at: base + 7_000,
      status: 'finish',
      data: { content: '', started_at: base + 7_000, completed_at: base + 10_000 },
    });
    emitCoreFrame({
      type: 'finish',
      msg_id: 'seg-1',
      turn_id: 'turn-1',
      conversation_id: 'conv-b3',
      created_at: base + 10_000,
      data: null,
    });

    expect(screen.getByTestId('turn-steps-toggle')).toHaveTextContent('View Steps · 2');
    expect(screen.getByTestId('turn-steps-timing')).toHaveTextContent('22:18:00 – 22:18:07 · 7s');

    const finalRowDone = document.getElementById(`message-${finalMsgId}`) as HTMLElement;
    expect(within(finalRowDone).getByTestId('message-text-timestamp')).toHaveTextContent(/^22:18:07$/);
  });

  it('never starts timers on historical text lacking completed_at (idle or from an earlier turn while a new turn runs) (B3)', () => {
    const base = localMs(22, 18, 0);
    vi.setSystemTime(base + 30_000);

    const historicalMessages: TMessage[] = [
      {
        id: 'u-old',
        msg_id: 'u-old',
        conversation_id: 'conv-b3',
        type: 'text',
        position: 'right',
        created_at: base,
        content: { content: 'Old question' },
      },
      {
        id: 'a-old-incomplete',
        msg_id: 'a-old-incomplete',
        conversation_id: 'conv-b3',
        type: 'text',
        position: 'left',
        created_at: base + 1_000,
        content: { content: 'Interrupted old reply', started_at: base + 1_000 },
      },
      {
        id: 'a-old-legacy',
        msg_id: 'a-old-legacy',
        conversation_id: 'conv-b3',
        type: 'text',
        position: 'left',
        created_at: base + 2_000,
        content: { content: 'Legacy reply without started_at' },
      },
    ];

    const { rerender } = render(
      <Wrapper initialMessages={historicalMessages}>
        <MessageList />
      </Wrapper>
    );

    act(() => {
      vi.advanceTimersByTime(10_000);
    });

    const incompleteRow = document.getElementById('message-a-old-incomplete') as HTMLElement;
    const legacyRow = document.getElementById('message-a-old-legacy') as HTMLElement;
    expect(within(incompleteRow).getByTestId('message-text-timestamp')).toHaveTextContent(/^22:18:01$/);
    expect(within(legacyRow).getByTestId('message-text-timestamp')).toHaveTextContent(/^22:18:02$/);

    // Even when a new turn starts running after a new user message, earlier turn's text never starts ticking
    mockIsProcessing = true;
    const nextMessages: TMessage[] = [
      ...historicalMessages,
      {
        id: 'u-new',
        msg_id: 'u-new',
        conversation_id: 'conv-b3',
        type: 'text',
        position: 'right',
        created_at: base + 40_000,
        content: { content: 'New turn question' },
      },
    ];
    act(() => {
      setMessagesExternal?.(nextMessages);
    });
    rerender(
      <Wrapper initialMessages={nextMessages}>
        <MessageList />
      </Wrapper>
    );

    act(() => {
      vi.advanceTimersByTime(5_000);
    });
    expect(within(incompleteRow).getByTestId('message-text-timestamp')).toHaveTextContent(/^22:18:01$/);
    expect(within(legacyRow).getByTestId('message-text-timestamp')).toHaveTextContent(/^22:18:02$/);
  });

  it('keeps working -> plan -> continuation -> close -> tool -> final reply collapsed to 2 steps with terminal durations matching reload (B4)', () => {
    const base = localMs(22, 18, 0);
    vi.setSystemTime(base + 20_000);

    const userMsg: TMessage = {
      id: 'u-b4',
      msg_id: 'u-b4',
      conversation_id: 'conv-b3',
      type: 'text',
      position: 'right',
      created_at: base - 1_000,
      content: { content: 'Do task' },
    };
    let liveList: TMessage[] = [userMsg];
    const index = buildMessageIndex(liveList);

    const frames: IResponseMessage[] = [
      {
        type: 'content',
        msg_id: 'seg-plan',
        turn_id: 'turn-b4',
        conversation_id: 'conv-b3',
        created_at: base,
        data: { content: 'working', started_at: base },
      },
      {
        type: 'plan',
        msg_id: 'seg-plan',
        turn_id: 'turn-b4',
        conversation_id: 'conv-b3',
        created_at: base + 1_500,
        data: { session_id: 's1', entries: [{ content: 'Step 1', status: 'in_progress' }] },
      },
      {
        type: 'content',
        msg_id: 'seg-plan',
        turn_id: 'turn-b4',
        conversation_id: 'conv-b3',
        created_at: base,
        data: { content: ' more', started_at: base },
      },
      {
        type: 'content',
        msg_id: 'seg-plan',
        turn_id: 'turn-b4',
        conversation_id: 'conv-b3',
        created_at: base,
        status: 'finish',
        data: { content: '', started_at: base, completed_at: base + 4_000 },
      },
      {
        type: 'acp_tool_call',
        msg_id: 'seg-plan',
        turn_id: 'turn-b4',
        conversation_id: 'conv-b3',
        created_at: base + 4_000,
        data: {
          session_id: 's1',
          update: {
            sessionUpdate: 'tool_call',
            tool_call_id: 'tool-b4-1',
            status: 'completed',
            title: 'Read',
            kind: 'read',
            started_at: base + 4_000,
            completed_at: base + 7_000,
          },
        },
      },
      {
        type: 'content',
        msg_id: 'seg-plan-final',
        turn_id: 'turn-b4',
        conversation_id: 'conv-b3',
        created_at: base + 7_000,
        status: 'finish',
        data: { content: 'Final answer', started_at: base + 7_000, completed_at: base + 9_000 },
      },
    ];

    for (const frame of frames) {
      const transformed = transformMessage(frame);
      if (transformed) {
        liveList = composeMessageWithIndex(transformed, liveList, index);
      }
    }

    render(
      <Wrapper initialMessages={liveList}>
        <MessageList />
      </Wrapper>
    );

    expect(screen.getByTestId('turn-steps-toggle')).toHaveTextContent('View Steps · 2');
    expect(screen.getByTestId('turn-steps-timing')).toHaveTextContent('22:18:00 – 22:18:07 · 7s');

    fireEvent.click(screen.getByTestId('turn-steps-toggle'));
    const body = screen.getByTestId('turn-steps-body');
    expect(within(body).getByText('working more')).toBeInTheDocument();
    expect(within(body).getByTestId('message-text-timestamp')).toHaveTextContent('22:18:00 · 4s');
    expect(within(body).getByTestId('tool-summary')).toBeInTheDocument();
  });

  it('times a bridged progress-only slice separately from the tool across the teammate message (031)', () => {
    const base = localMs(22, 18, 0);
    vi.setSystemTime(base + 30_000);
    const note = (id: string, offset: number, teammateMessage = false): TMessage => ({
      id,
      msg_id: id,
      conversation_id: 'conv-b3',
      backend_turn_id: 'shared',
      type: 'text',
      position: 'left',
      created_at: base + offset,
      content: { content: id, teammateMessage, started_at: base + offset, completed_at: base + offset + 1000 },
    });
    const messages: TMessage[] = [
      note('progress', 0),
      note('teammate', 3000, true),
      {
        id: 'check',
        msg_id: 'check',
        conversation_id: 'conv-b3',
        backend_turn_id: 'shared',
        type: 'acp_tool_call',
        position: 'left',
        created_at: base + 5000,
        content: {
          session_id: 's1',
          update: {
            sessionUpdate: 'tool_call',
            tool_call_id: 'check',
            status: 'completed',
            title: 'Check',
            kind: 'read',
            started_at: base + 5000,
            completed_at: base + 8000,
          },
        },
      },
      note('finishing', 8000),
      note('answer', 12000),
    ];
    render(
      <Wrapper initialMessages={messages}>
        <MessageList />
      </Wrapper>
    );
    expect(screen.getAllByTestId('turn-steps-timing').map((el) => el.textContent)).toEqual([
      '22:18:00 – 22:18:01 · 1s',
      '22:18:05 – 22:18:09 · 4s',
    ]);
    expect(screen.getAllByTestId('turn-steps-toggle')[0]).toHaveTextContent(/· 1$/);
  });

  it('keeps substantive answer timestamp-only and matches live streaming vs reloaded history with split step timings (031)', () => {
    const base = localMs(22, 18, 0);
    vi.setSystemTime(base + 30_000);

    const reportText = ['## 交付总结', '', '| 模块 | 状态 |', '| --- | --- |', '| 029 | 已完成 |'].join('\n');

    const userMsg: TMessage = {
      id: 'u-031-live',
      msg_id: 'u-031-live',
      conversation_id: 'conv-b3',
      type: 'text',
      position: 'right',
      created_at: base - 1_000,
      content: { content: '汇报结果并补充验收' },
    };

    let liveList: TMessage[] = [userMsg];
    const index = buildMessageIndex(liveList);

    const liveFrames: IResponseMessage[] = [
      {
        type: 'acp_tool_call',
        msg_id: 'seg-1',
        turn_id: 'turn-031',
        conversation_id: 'conv-b3',
        created_at: base,
        data: {
          session_id: 's1',
          update: {
            sessionUpdate: 'tool_call',
            tool_call_id: 'tool-a',
            status: 'completed',
            title: 'Check git',
            kind: 'read',
            started_at: base,
            completed_at: base + 3_000,
          },
        },
      },
      {
        type: 'content',
        msg_id: 'seg-prog-1',
        turn_id: 'turn-031',
        conversation_id: 'conv-b3',
        created_at: base + 3_000,
        status: 'finish',
        data: { content: '核对完成，开始整理表格...', started_at: base + 3_000, completed_at: base + 4_000 },
      },
      {
        type: 'content',
        msg_id: 'seg-ans',
        turn_id: 'turn-031',
        conversation_id: 'conv-b3',
        created_at: base + 4_000,
        status: 'finish',
        data: { content: reportText, started_at: base + 4_000, completed_at: base + 8_000 },
      },
      {
        type: 'acp_tool_call',
        msg_id: 'seg-2',
        turn_id: 'turn-031',
        conversation_id: 'conv-b3',
        created_at: base + 10_000,
        data: {
          session_id: 's1',
          update: {
            sessionUpdate: 'tool_call',
            tool_call_id: 'tool-b',
            status: 'completed',
            title: 'Fix doc',
            kind: 'edit',
            started_at: base + 10_000,
            completed_at: base + 15_000,
          },
        },
      },
      {
        type: 'content',
        msg_id: 'seg-prog-2',
        turn_id: 'turn-031',
        conversation_id: 'conv-b3',
        created_at: base + 15_000,
        status: 'finish',
        data: { content: '已修正文档表述...', started_at: base + 15_000, completed_at: base + 16_000 },
      },
      {
        type: 'content',
        msg_id: 'seg-sup',
        turn_id: 'turn-031',
        conversation_id: 'conv-b3',
        created_at: base + 17_000,
        status: 'finish',
        data: { content: '补充结论：复核无阻塞。', started_at: base + 17_000, completed_at: base + 19_000 },
      },
    ];

    for (const frame of liveFrames) {
      const transformed = transformMessage(frame);
      if (transformed) {
        liveList = composeMessageWithIndex(transformed, liveList, index);
      }
    }

    const { unmount } = render(
      <Wrapper initialMessages={liveList}>
        <MessageList />
      </Wrapper>
    );

    expect(screen.getAllByTestId('turn-steps-timing').map((el) => el.textContent)).toEqual([
      '22:18:00 – 22:18:04 · 4s',
      '22:18:10 – 22:18:16 · 6s',
    ]);
    const liveAnsRow = document.getElementById(`message-${liveList[3].id}`) as HTMLElement;
    const liveSupRow = document.getElementById(`message-${liveList[6].id}`) as HTMLElement;
    expect(within(liveAnsRow).getByTestId('message-text-timestamp')).toHaveTextContent(/^22:18:04$/);
    expect(within(liveSupRow).getByTestId('message-text-timestamp')).toHaveTextContent(/^22:18:17$/);

    unmount();

    // Reloaded snapshot with persisted messages produces identical groups and timestamps
    const reloadedList: TMessage[] = structuredClone(liveList);
    render(
      <Wrapper initialMessages={reloadedList}>
        <MessageList />
      </Wrapper>
    );
    expect(screen.getAllByTestId('turn-steps-timing').map((el) => el.textContent)).toEqual([
      '22:18:00 – 22:18:04 · 4s',
      '22:18:10 – 22:18:16 · 6s',
    ]);
    const reloadedAnsRow = document.getElementById(`message-${reloadedList[3].id}`) as HTMLElement;
    const reloadedSupRow = document.getElementById(`message-${reloadedList[6].id}`) as HTMLElement;
    expect(within(reloadedAnsRow).getByTestId('message-text-timestamp')).toHaveTextContent(/^22:18:04$/);
    expect(within(reloadedSupRow).getByTestId('message-text-timestamp')).toHaveTextContent(/^22:18:17$/);
  });
});
