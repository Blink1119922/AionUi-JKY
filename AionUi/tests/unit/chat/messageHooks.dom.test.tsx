/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { useEffect } from 'react';
import { act, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { IMessageAcpToolCall, TMessage } from '@/common/chat/chatLib';
import {
  MessageListProvider,
  useAddOrUpdateMessage,
  useMessageList,
} from '@/renderer/pages/conversation/Messages/hooks';

const createImageToolCall = (id: string): IMessageAcpToolCall => ({
  id,
  msg_id: id,
  conversation_id: 'conv-1',
  type: 'acp_tool_call',
  content: {
    sessionId: 'sess-1',
    update: {
      sessionUpdate: 'tool_call_update',
      tool_call_id: id,
      status: 'completed',
      title: 'Image generation',
      kind: 'execute',
      rawOutput: {
        saved_path: `/Users/test/.codex/generated_images/session/${id}.png`,
        result: `iVBORw0KGgo${'A'.repeat(128 * 1024)}`,
      },
    },
  },
});

const existingTextMessage: TMessage = {
  id: 'text-1',
  msg_id: 'text-1',
  conversation_id: 'conv-1',
  type: 'text',
  position: 'left',
  content: {
    content: 'hello',
  },
};

const MessageListProbe: React.FC<{ message: TMessage; add?: boolean }> = ({ message, add = false }) => {
  const addOrUpdateMessage = useAddOrUpdateMessage();
  const messages = useMessageList();

  useEffect(() => {
    addOrUpdateMessage(message, add);
  }, [add, addOrUpdateMessage, message]);

  const acpMessage = messages.find((item): item is IMessageAcpToolCall => item.type === 'acp_tool_call');
  const rawOutput = acpMessage?.content.update.rawOutput;

  return (
    <div>
      <div data-testid='message-count'>{messages.length}</div>
      <div data-testid='last-message-type'>{messages.at(-1)?.type ?? ''}</div>
      <div data-testid='has-result'>{String(Boolean(rawOutput?.result))}</div>
      <div data-testid='image-path'>{rawOutput?.image?.path ?? ''}</div>
    </div>
  );
};

const renderMessageListProbe = (message: TMessage, options?: { add?: boolean; initial?: TMessage[] }) =>
  render(
    <MessageListProvider value={options?.initial ?? []}>
      <MessageListProbe message={message} add={options?.add} />
    </MessageListProvider>
  );

const flushNextMessageUpdate = () => {
  act(() => {
    vi.advanceTimersToNextTimer();
  });
};

describe('conversation message hooks ACP sanitization', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('sanitizes an ACP image message inserted into an empty list', () => {
    renderMessageListProbe(createImageToolCall('ig_first_image'));

    flushNextMessageUpdate();

    expect(screen.getByTestId('message-count')).toHaveTextContent('1');
    expect(screen.getByTestId('has-result')).toHaveTextContent('false');
    expect(screen.getByTestId('image-path')).toHaveTextContent(
      '/Users/test/.codex/generated_images/session/ig_first_image.png'
    );
  });

  it('sanitizes an ACP image message without msg_id inserted into an empty list', () => {
    const message = createImageToolCall('ig_first_image_without_msg_id') as IMessageAcpToolCall & {
      msg_id?: string;
    };
    delete message.msg_id;

    renderMessageListProbe(message);

    flushNextMessageUpdate();

    expect(screen.getByTestId('message-count')).toHaveTextContent('1');
    expect(screen.getByTestId('has-result')).toHaveTextContent('false');
    expect(screen.getByTestId('image-path')).toHaveTextContent(
      '/Users/test/.codex/generated_images/session/ig_first_image_without_msg_id.png'
    );
  });

  it('sanitizes an ACP image message inserted with add=true', () => {
    renderMessageListProbe(createImageToolCall('ig_added_image'), {
      add: true,
      initial: [existingTextMessage],
    });

    flushNextMessageUpdate();

    expect(screen.getByTestId('message-count')).toHaveTextContent('2');
    expect(screen.getByTestId('has-result')).toHaveTextContent('false');
    expect(screen.getByTestId('image-path')).toHaveTextContent(
      '/Users/test/.codex/generated_images/session/ig_added_image.png'
    );
  });

  it('sanitizes a new ACP image message appended to a non-empty list', () => {
    renderMessageListProbe(createImageToolCall('ig_appended_image'), {
      initial: [existingTextMessage],
    });

    flushNextMessageUpdate();

    expect(screen.getByTestId('message-count')).toHaveTextContent('2');
    expect(screen.getByTestId('last-message-type')).toHaveTextContent('acp_tool_call');
    expect(screen.getByTestId('has-result')).toHaveTextContent('false');
    expect(screen.getByTestId('image-path')).toHaveTextContent(
      '/Users/test/.codex/generated_images/session/ig_appended_image.png'
    );
  });

  it('keeps non-ACP messages unchanged when inserted with add=true', () => {
    renderMessageListProbe(
      {
        ...existingTextMessage,
        id: 'text-2',
        msg_id: 'text-2',
        content: {
          content: 'world',
        },
      },
      {
        add: true,
        initial: [existingTextMessage],
      }
    );

    flushNextMessageUpdate();

    expect(screen.getByTestId('message-count')).toHaveTextContent('2');
    expect(screen.getByTestId('last-message-type')).toHaveTextContent('text');
    expect(screen.getByTestId('has-result')).toHaveTextContent('false');
  });
});

describe('composeMessageWithIndex timing preservation (029)', () => {
  it('preserves earlier created_at, started_at, and first frozen completed_at across text, tool_call, acp_tool_call, tool_group, and thinking updates', async () => {
    const { buildMessageIndex, composeMessageWithIndex } = await import('@/renderer/pages/conversation/Messages/hooks');

    let list: TMessage[] = [
      {
        id: 'txt-1',
        msg_id: 'txt-1',
        conversation_id: 'conv-1',
        type: 'text',
        position: 'left',
        created_at: 10_000,
        content: { content: 'hello ', started_at: 10_000 },
      },
    ];
    let index = buildMessageIndex(list);

    list = composeMessageWithIndex(
      {
        id: 'txt-1-chunk2',
        msg_id: 'txt-1',
        conversation_id: 'conv-1',
        type: 'text',
        position: 'left',
        created_at: 12_500,
        content: { content: 'world', started_at: 12_500, completed_at: 12_500 },
      },
      list,
      index
    );
    list = composeMessageWithIndex(
      {
        id: 'txt-1-late',
        msg_id: 'txt-1',
        conversation_id: 'conv-1',
        type: 'text',
        position: 'left',
        created_at: 14_000,
        content: { content: 'hello world', replace: true, completed_at: 14_000 },
      },
      list,
      index
    );
    expect(list[0].created_at).toBe(10_000);
    expect((list[0] as Extract<TMessage, { type: 'text' }>).content).toMatchObject({
      content: 'hello world',
      started_at: 10_000,
      completed_at: 12_500,
    });

    // tool_call: terminal -> late running must keep started_at, completed_at, and terminal status
    list = composeMessageWithIndex(
      {
        id: 'tc-1',
        msg_id: 'tc-1',
        conversation_id: 'conv-1',
        type: 'tool_call',
        position: 'left',
        created_at: 20_000,
        content: { call_id: 'call-1', name: 'Read', args: {}, status: 'running', started_at: 20_000 },
      },
      list,
      index
    );
    list = composeMessageWithIndex(
      {
        id: 'tc-1-done',
        msg_id: 'tc-1',
        conversation_id: 'conv-1',
        type: 'tool_call',
        position: 'left',
        created_at: 23_000,
        content: { call_id: 'call-1', name: 'Read', args: {}, status: 'completed', completed_at: 23_000 },
      },
      list,
      index
    );
    list = composeMessageWithIndex(
      {
        id: 'tc-1-late',
        msg_id: 'tc-1',
        conversation_id: 'conv-1',
        type: 'tool_call',
        position: 'left',
        created_at: 24_000,
        content: { call_id: 'call-1', name: 'Read', args: {}, status: 'running', started_at: 24_000 },
      },
      list,
      index
    );
    const tc = list[1] as Extract<TMessage, { type: 'tool_call' }>;
    expect(tc.created_at).toBe(20_000);
    expect(tc.content.status).toBe('completed');
    expect(tc.content.started_at).toBe(20_000);
    expect(tc.content.completed_at).toBe(23_000);

    // acp_tool_call: terminal -> late in_progress keeps frozen completed_at & completed status
    list = composeMessageWithIndex(
      {
        id: 'acp-1',
        msg_id: 'acp-1',
        conversation_id: 'conv-1',
        type: 'acp_tool_call',
        position: 'left',
        created_at: 30_000,
        content: {
          session_id: 's1',
          update: {
            sessionUpdate: 'tool_call',
            tool_call_id: 'acp-call-1',
            status: 'in_progress',
            title: 'Exec',
            kind: 'execute',
            started_at: 30_000,
          },
        },
      },
      list,
      index
    );
    list = composeMessageWithIndex(
      {
        id: 'acp-1-done',
        msg_id: 'acp-1',
        conversation_id: 'conv-1',
        type: 'acp_tool_call',
        position: 'left',
        created_at: 35_000,
        content: {
          session_id: 's1',
          update: {
            sessionUpdate: 'tool_call_update',
            tool_call_id: 'acp-call-1',
            status: 'completed',
            title: 'Exec',
            kind: 'execute',
            completed_at: 35_000,
          },
        },
      },
      list,
      index
    );
    list = composeMessageWithIndex(
      {
        id: 'acp-1-late',
        msg_id: 'acp-1',
        conversation_id: 'conv-1',
        type: 'acp_tool_call',
        position: 'left',
        created_at: 36_000,
        content: {
          session_id: 's1',
          update: {
            sessionUpdate: 'tool_call_update',
            tool_call_id: 'acp-call-1',
            status: 'in_progress',
            title: 'Exec',
            kind: 'execute',
            started_at: 36_000,
          },
        },
      },
      list,
      index
    );
    const acp = list[2] as Extract<TMessage, { type: 'acp_tool_call' }>;
    expect(acp.created_at).toBe(30_000);
    expect(acp.content.update.status).toBe('completed');
    expect(acp.content.update.started_at).toBe(30_000);
    expect(acp.content.update.completed_at).toBe(35_000);

    // thinking: done preserves earliest created_at/started_at and completed_at
    list = composeMessageWithIndex(
      {
        id: 'th-1',
        msg_id: 'turn-1',
        conversation_id: 'conv-1',
        type: 'thinking',
        position: 'left',
        created_at: 40_000,
        content: { content: 'step 1', status: 'thinking', started_at: 40_000 },
      },
      list,
      index
    );
    list = composeMessageWithIndex(
      {
        id: 'th-1-done',
        msg_id: 'turn-1',
        conversation_id: 'conv-1',
        type: 'thinking',
        position: 'left',
        created_at: 44_000,
        content: { content: '', status: 'done', duration: 4_000, completed_at: 44_000 },
      },
      list,
      index
    );
    const th = list[3] as Extract<TMessage, { type: 'thinking' }>;
    expect(th.created_at).toBe(40_000);
    expect(th.content).toMatchObject({
      content: 'step 1',
      status: 'done',
      duration: 4_000,
      started_at: 40_000,
      completed_at: 44_000,
    });

    // Empty-delta close frame for earlier text msg_id merges back across intervening messages
    list = composeMessageWithIndex(
      {
        id: 'txt-seg-2',
        msg_id: 'txt-seg-2',
        conversation_id: 'conv-1',
        type: 'text',
        position: 'left',
        created_at: 50_000,
        content: { content: 'Checking...' },
      },
      list,
      index
    );
    list = composeMessageWithIndex(
      {
        id: 'tc-after-seg2',
        msg_id: 'tc-after-seg2',
        conversation_id: 'conv-1',
        type: 'tool_call',
        position: 'left',
        created_at: 51_000,
        content: { call_id: 'call-after-seg2', name: 'Grep', args: {}, status: 'running', started_at: 51_000 },
      },
      list,
      index
    );
    list = composeMessageWithIndex(
      {
        id: 'txt-seg-2-close',
        msg_id: 'txt-seg-2',
        conversation_id: 'conv-1',
        type: 'text',
        position: 'left',
        status: 'finish',
        created_at: 50_000,
        content: { content: '', started_at: 50_000, completed_at: 51_500 },
      },
      list,
      index
    );
    const closedSeg = list.find((m) => m.msg_id === 'txt-seg-2') as Extract<TMessage, { type: 'text' }>;
    expect(closedSeg.status).toBe('finish');
    expect(closedSeg.content).toMatchObject({
      content: 'Checking...',
      started_at: 50_000,
      completed_at: 51_500,
    });
    expect(list.filter((m) => m.msg_id === 'txt-seg-2')).toHaveLength(1);
  });

  it('preserves ACP status on status-less partial updates until completed/failed via composeMessageWithIndex (029 B1)', async () => {
    const { buildMessageIndex, composeMessageWithIndex } = await import('@/renderer/pages/conversation/Messages/hooks');
    const { getAcpToolCallMessageTiming } = await import('@/renderer/utils/chat/messageTime');

    let list: TMessage[] = [
      {
        id: 'acp-b1',
        msg_id: 'turn-b1',
        conversation_id: 'conv-1',
        type: 'acp_tool_call',
        position: 'left',
        created_at: 10_000,
        content: {
          session_id: 's1',
          update: {
            sessionUpdate: 'tool_call',
            tool_call_id: 'call-b1',
            status: 'in_progress',
            title: 'Initial title',
            kind: 'execute',
            started_at: 10_000,
          },
        },
      },
    ];
    const index = buildMessageIndex(list);

    // Partial update omits status and kind
    list = composeMessageWithIndex(
      {
        id: 'acp-b1-delta',
        msg_id: 'turn-b1',
        conversation_id: 'conv-1',
        type: 'acp_tool_call',
        position: 'left',
        created_at: 10_000,
        content: {
          session_id: 's1',
          update: {
            sessionUpdate: 'tool_call_update',
            tool_call_id: 'call-b1',
            title: 'Updated title',
            started_at: 10_000,
          },
        },
      },
      list,
      index
    );

    const running = list[0] as IMessageAcpToolCall;
    expect(running.content.update.status).toBe('in_progress');
    expect(running.content.update.title).toBe('Updated title');
    expect(running.content.update.kind).toBe('execute');
    expect(getAcpToolCallMessageTiming(running).isRunning).toBe(true);

    // Terminal completed freezes and ignores a later partial update
    list = composeMessageWithIndex(
      {
        id: 'acp-b1-done',
        msg_id: 'turn-b1',
        conversation_id: 'conv-1',
        type: 'acp_tool_call',
        position: 'left',
        created_at: 10_000,
        content: {
          session_id: 's1',
          update: {
            sessionUpdate: 'tool_call_update',
            tool_call_id: 'call-b1',
            status: 'completed',
            started_at: 10_000,
            completed_at: 15_000,
          },
        },
      },
      list,
      index
    );
    list = composeMessageWithIndex(
      {
        id: 'acp-b1-late-partial',
        msg_id: 'turn-b1',
        conversation_id: 'conv-1',
        type: 'acp_tool_call',
        position: 'left',
        created_at: 10_000,
        content: {
          session_id: 's1',
          update: {
            sessionUpdate: 'tool_call_update',
            tool_call_id: 'call-b1',
            title: 'Late title',
          },
        },
      },
      list,
      index
    );
    const done = list[0] as IMessageAcpToolCall;
    expect(done.content.update.status).toBe('completed');
    expect(getAcpToolCallMessageTiming(done)).toEqual({
      startedAt: 10_000,
      completedAt: 15_000,
      durationMs: 5_000,
      isRunning: false,
    });
  });

  it('merges same-segment text across plan snapshots via composeMessageWithIndex while preserving tool/thinking boundaries and reload parity (029 B4)', async () => {
    const { buildMessageIndex, composeMessageWithIndex } = await import('@/renderer/pages/conversation/Messages/hooks');
    const { transformMessage } = await import('@/common/chat/chatLib');
    const { groupTurnSteps } = await import('@/renderer/utils/chat/turnStepsGrouping');

    const userMsg: TMessage = {
      id: 'user-b4',
      msg_id: 'user-b4',
      conversation_id: 'conv-1',
      type: 'text',
      position: 'right',
      created_at: 9_000,
      content: { content: 'Run check' },
    };
    let list: TMessage[] = [userMsg];
    const index = buildMessageIndex(list);

    const frames = [
      transformMessage({
        type: 'content',
        msg_id: 'seg-b4',
        conversation_id: 'conv-1',
        created_at: 10_000,
        data: { content: 'working', started_at: 10_000 },
      }),
      transformMessage({
        type: 'plan',
        msg_id: 'seg-b4',
        turn_id: 'turn-b4',
        conversation_id: 'conv-1',
        created_at: 11_000,
        data: { session_id: 's1', entries: [{ content: 'Check', status: 'in_progress' }] },
      }),
      transformMessage({
        type: 'content',
        msg_id: 'seg-b4',
        conversation_id: 'conv-1',
        created_at: 10_000,
        data: { content: ' more', started_at: 10_000 },
      }),
      transformMessage({
        type: 'content',
        msg_id: 'seg-b4',
        conversation_id: 'conv-1',
        created_at: 10_000,
        status: 'finish',
        data: { content: '', started_at: 10_000, completed_at: 14_000 },
      }),
      transformMessage({
        type: 'tool_call',
        msg_id: 'seg-b4',
        conversation_id: 'conv-1',
        created_at: 14_000,
        data: {
          call_id: 'tool-b4',
          name: 'Read',
          args: {},
          status: 'completed',
          started_at: 14_000,
          completed_at: 17_000,
        },
      }),
      transformMessage({
        type: 'content',
        msg_id: 'seg-b4-final',
        conversation_id: 'conv-1',
        created_at: 17_000,
        status: 'finish',
        data: { content: 'Done.', started_at: 17_000, completed_at: 19_000 },
      }),
    ];

    for (const frame of frames) {
      list = composeMessageWithIndex(frame, list, index);
    }

    const visibleLive = list.filter((m) => m.type !== 'plan');
    expect(visibleLive).toHaveLength(4);
    expect((visibleLive[1] as Extract<TMessage, { type: 'text' }>).content).toMatchObject({
      content: 'working more',
      started_at: 10_000,
      completed_at: 14_000,
    });

    const groupedLive = groupTurnSteps(visibleLive);
    const liveSteps = groupedLive.find((item) => item.type === 'turn_steps');
    expect(liveSteps).toMatchObject({
      type: 'turn_steps',
      stepCount: 2,
      startedAt: 10_000,
      completedAt: 17_000,
      durationMs: 7_000,
    });

    // Does NOT merge across a real tool boundary followed by a plan
    let splitList: TMessage[] = [];
    const splitIndex = buildMessageIndex(splitList);
    splitList = composeMessageWithIndex(frames[0], splitList, splitIndex);
    splitList = composeMessageWithIndex(frames[4], splitList, splitIndex);
    splitList = composeMessageWithIndex(frames[1], splitList, splitIndex);
    splitList = composeMessageWithIndex(frames[2], splitList, splitIndex);
    expect(splitList.filter((m) => m.type === 'text')).toHaveLength(2);
  });
});
