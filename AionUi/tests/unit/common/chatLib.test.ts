/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { describe, expect, it } from 'vitest';
import type { IResponseMessage } from '@/common/adapter/ipcBridge';
import {
  composeMessage,
  normalizeAgentStreamError,
  normalizeTextMessageContent,
  preferTextMessageVersion,
  transformMessage,
  type IMessagePlan,
  type IMessageText,
  type IMessageTips,
  type IMessageAcpToolCall,
  type IMessageThinking,
  type IMessageToolCall,
  type IMessageToolGroup,
  type TMessage,
} from '@/common/chat/chatLib';
import { normalizeAcpToolCall } from '@/common/chat/normalizeToolCall';
import { getAcpToolCallMessageTiming } from '@/renderer/utils/chat/messageTime';
import { groupTurnSteps } from '@/renderer/utils/chat/turnStepsGrouping';

const CONVERSATION_ID = 'conversation-1';

function createThinkingMessage(msgId: string, content: string): IMessageThinking {
  return {
    id: `thinking-${content}`,
    type: 'thinking',
    msg_id: msgId,
    conversation_id: CONVERSATION_ID,
    position: 'left',
    content: {
      content,
      status: 'thinking',
    },
  };
}

function createThinkingDoneMessage(msgId: string, duration: number): IMessageThinking {
  return {
    id: `thinking-done-${msgId}`,
    type: 'thinking',
    msg_id: msgId,
    conversation_id: CONVERSATION_ID,
    position: 'left',
    content: {
      content: '',
      duration,
      status: 'done',
    },
  };
}

function createToolCallMessage(toolCallId: string): IMessageAcpToolCall {
  return {
    id: toolCallId,
    type: 'acp_tool_call',
    msg_id: toolCallId,
    conversation_id: CONVERSATION_ID,
    position: 'left',
    content: {
      session_id: 'session-1',
      update: {
        sessionUpdate: 'tool_call',
        tool_call_id: toolCallId,
        status: 'completed',
        title: 'Read file',
        kind: 'read',
      },
    },
  };
}

function createTipsMessage(msgId: string, content: string, supersedesKey?: string): IMessageTips {
  return {
    id: supersedesKey ? `tip:${supersedesKey}` : `tip-${msgId}`,
    type: 'tips',
    msg_id: msgId,
    conversation_id: CONVERSATION_ID,
    position: 'center',
    content: {
      content,
      type: 'warning',
      ...(supersedesKey ? { supersedes_key: supersedesKey } : {}),
    },
  };
}

describe('composeMessage', () => {
  it('preserves thinking boundaries once a tool message has been inserted', () => {
    let list: TMessage[] = [];

    list = composeMessage(createThinkingMessage('msg-1', 'alpha'), list);
    list = composeMessage(createThinkingMessage('msg-1', 'beta'), list);

    expect(list).toHaveLength(1);
    expect(list[0].type).toBe('thinking');
    expect((list[0] as IMessageThinking).content.content).toBe('alphabeta');

    list = composeMessage(createToolCallMessage('tool-1'), list);
    list = composeMessage(createThinkingMessage('msg-1', 'gamma'), list);

    expect(list).toHaveLength(3);
    expect(list.map((message) => message.type)).toEqual(['thinking', 'acp_tool_call', 'thinking']);
    expect((list[0] as IMessageThinking).content.content).toBe('alphabeta');
    expect((list[2] as IMessageThinking).content.content).toBe('gamma');
  });

  it('merges thinking done updates back into the latest matching thinking message', () => {
    let list: TMessage[] = [];

    list = composeMessage(createThinkingMessage('msg-1', 'alpha'), list);
    list = composeMessage(createToolCallMessage('tool-1'), list);
    list = composeMessage(createThinkingDoneMessage('msg-1', 3200), list);

    expect(list).toHaveLength(2);
    expect(list.map((message) => message.type)).toEqual(['thinking', 'acp_tool_call']);
    expect((list[0] as IMessageThinking).content.status).toBe('done');
    expect((list[0] as IMessageThinking).content.duration).toBe(3200);
  });

  it('merges a completed ACP diff into its running tool call', () => {
    const running = createToolCallMessage('edit-1');
    running.content.update = {
      ...running.content.update,
      status: 'in_progress',
      title: 'Edit file',
      kind: 'edit',
    };
    const completed: IMessageAcpToolCall = {
      ...running,
      content: {
        ...running.content,
        update: {
          ...running.content.update,
          status: 'completed',
          content: [{ type: 'diff', path: '/workspace/file.ts', old_text: 'old', new_text: 'new' }],
        },
      },
    };

    let list = composeMessage(running, []);
    list = composeMessage(completed, list);

    expect(list).toHaveLength(1);
    expect((list[0] as IMessageAcpToolCall).content.update.status).toBe('completed');
    expect((list[0] as IMessageAcpToolCall).content.update.content).toEqual(completed.content.update.content);
  });

  it('replaces a superseding tip in place instead of appending', () => {
    // codex reports a stalled turn as a series of retry attempts. Appending each
    // one buried the conversation under near-identical cards; the user should
    // watch a single card count up.
    const retry = (attempt: number) =>
      createTipsMessage(`tip-${attempt}`, `Reconnecting... ${attempt}/5 — high demand`, 'codex-retry:turn-1');

    let list = composeMessage(retry(1), []);
    // Something else arriving in between must not break the match: the branch
    // keys on supersedes_key, not on the tip being the tail of the list.
    list = composeMessage(createToolCallMessage('tool-1'), list);
    list = composeMessage(retry(2), list);
    list = composeMessage(retry(3), list);

    const tips = list.filter((message) => message.type === 'tips');
    expect(tips).toHaveLength(1);
    expect((tips[0] as IMessageTips).content.content).toContain('3/5');
    expect(list.map((message) => message.type)).toEqual(['tips', 'acp_tool_call']);
  });

  it('keeps a retry card scoped to its own turn', () => {
    let list = composeMessage(createTipsMessage('tip-1', 'Reconnecting... 1/5', 'codex-retry:turn-1'), []);
    list = composeMessage(createTipsMessage('tip-2', 'Reconnecting... 1/5', 'codex-retry:turn-2'), list);

    expect(list.filter((message) => message.type === 'tips')).toHaveLength(2);
  });

  it('still appends tips that carry no superseding key', () => {
    let list = composeMessage(createTipsMessage('tip-1', 'first'), []);
    list = composeMessage(createTipsMessage('tip-2', 'second'), list);

    expect(list.filter((message) => message.type === 'tips')).toHaveLength(2);
  });

  it('preserves earlier created_at, started_at, and first frozen completed_at when merging same msg_id text chunks (029)', () => {
    const first: IMessageText = {
      id: 'text-1',
      msg_id: 'msg-text-1',
      conversation_id: CONVERSATION_ID,
      type: 'text',
      position: 'left',
      created_at: 10_000,
      content: { content: 'Part A', started_at: 10_000 },
    };
    const second: IMessageText = {
      id: 'text-2',
      msg_id: 'msg-text-1',
      conversation_id: CONVERSATION_ID,
      type: 'text',
      position: 'left',
      created_at: 15_000,
      content: { content: ' Part B', started_at: 15_000, completed_at: 15_000 },
    };
    const lateReplace: IMessageText = {
      id: 'text-3',
      msg_id: 'msg-text-1',
      conversation_id: CONVERSATION_ID,
      type: 'text',
      position: 'left',
      created_at: 18_000,
      content: { content: 'Part A Part B', replace: true, completed_at: 18_000 },
    };

    let list = composeMessage(first, []);
    list = composeMessage(second, list);
    list = composeMessage(lateReplace, list);

    expect(list).toHaveLength(1);
    const merged = list[0] as IMessageText;
    expect(merged.created_at).toBe(10_000);
    expect(merged.content).toMatchObject({
      content: 'Part A Part B',
      started_at: 10_000,
      completed_at: 15_000,
    });

    // Also verify preferTextMessageVersion retains timestamps across persisted/live reconciliation
    const chosen = preferTextMessageVersion(
      { ...first, created_at: 12_000, content: { content: 'Part A' } },
      { ...second, created_at: 10_000, content: { content: 'Part A Part B', started_at: 10_000, completed_at: 15_000 } }
    );
    expect(chosen.created_at).toBe(10_000);
    expect(chosen.content.started_at).toBe(10_000);
    expect(chosen.content.completed_at).toBe(15_000);
  });

  it('merges empty-delta segment close frames into matching text even across intervening steps and ignores orphan empty close frames (029)', () => {
    const startDelta = transformMessage({
      type: 'content',
      msg_id: 'seg-close-1',
      conversation_id: CONVERSATION_ID,
      created_at: 10_000,
      data: 'Working on step 1...',
    });
    const closeFrame = transformMessage({
      type: 'content',
      msg_id: 'seg-close-1',
      conversation_id: CONVERSATION_ID,
      created_at: 10_000,
      status: 'finish',
      data: { content: '', started_at: 10_000, completed_at: 13_500 },
    });

    // 1. Contiguous close frame
    let list = composeMessage(startDelta, []);
    list = composeMessage(closeFrame, list);
    expect(list).toHaveLength(1);
    expect(list[0]).toMatchObject({
      type: 'text',
      status: 'finish',
      created_at: 10_000,
      content: {
        content: 'Working on step 1...',
        started_at: 10_000,
        completed_at: 13_500,
      },
    });

    // 2. Non-contiguous close frame arriving after an intervening tool call
    let interleaved = composeMessage(startDelta, []);
    interleaved = composeMessage(createToolCallMessage('tool-mid'), interleaved);
    interleaved = composeMessage(closeFrame, interleaved);
    expect(interleaved).toHaveLength(2);
    expect(interleaved[0]).toMatchObject({
      type: 'text',
      status: 'finish',
      created_at: 10_000,
      content: {
        content: 'Working on step 1...',
        started_at: 10_000,
        completed_at: 13_500,
      },
    });

    // 3. Orphan empty close frame with no prior text must not append an empty bubble
    const orphanClose = transformMessage({
      type: 'content',
      msg_id: 'seg-missing',
      conversation_id: CONVERSATION_ID,
      created_at: 20_000,
      status: 'finish',
      data: { content: '', started_at: 20_000, completed_at: 20_500 },
    });
    const afterOrphan = composeMessage(orphanClose, interleaved);
    expect(afterOrphan).toHaveLength(2);
  });

  it('protects tool_call, acp_tool_call, tool_group (per call_id), and thinking timestamps from late or duplicate frames (029)', () => {
    // 1. tool_call
    const tcRunning: IMessageToolCall = {
      id: 'tc-1',
      msg_id: 'tc-1',
      conversation_id: CONVERSATION_ID,
      type: 'tool_call',
      position: 'left',
      created_at: 10_000,
      content: { call_id: 'c1', name: 'Read', args: {}, status: 'running', started_at: 10_000 },
    };
    const tcDone: IMessageToolCall = {
      id: 'tc-1-done',
      msg_id: 'tc-1',
      conversation_id: CONVERSATION_ID,
      type: 'tool_call',
      position: 'left',
      created_at: 13_000,
      content: { call_id: 'c1', name: 'Read', args: {}, status: 'completed', completed_at: 13_000 },
    };
    const tcLateRunning: IMessageToolCall = {
      id: 'tc-1-late',
      msg_id: 'tc-1',
      conversation_id: CONVERSATION_ID,
      type: 'tool_call',
      position: 'left',
      created_at: 14_000,
      content: { call_id: 'c1', name: 'Read', args: {}, status: 'running', started_at: 14_000 },
    };
    let list = composeMessage(tcRunning, []);
    list = composeMessage(tcDone, list);
    list = composeMessage(tcLateRunning, list);
    const mergedTc = list[0] as IMessageToolCall;
    expect(mergedTc.created_at).toBe(10_000);
    expect(mergedTc.content.status).toBe('completed');
    expect(mergedTc.content.started_at).toBe(10_000);
    expect(mergedTc.content.completed_at).toBe(13_000);

    // 2. tool_group per call_id
    const tg1: IMessageToolGroup = {
      id: 'tg-1',
      msg_id: 'tg-1',
      conversation_id: CONVERSATION_ID,
      type: 'tool_group',
      created_at: 20_000,
      content: [
        {
          call_id: 'g1',
          name: 'Shell',
          description: 'cmd1',
          render_output_as_markdown: false,
          status: 'Success',
          started_at: 20_000,
          completed_at: 22_000,
        },
        {
          call_id: 'g2',
          name: 'Shell',
          description: 'cmd2',
          render_output_as_markdown: false,
          status: 'Executing',
          started_at: 21_000,
        },
      ],
    };
    const tg2: IMessageToolGroup = {
      id: 'tg-2',
      msg_id: 'tg-1',
      conversation_id: CONVERSATION_ID,
      type: 'tool_group',
      created_at: 25_000,
      content: [
        {
          call_id: 'g1',
          name: 'Shell',
          description: 'cmd1',
          render_output_as_markdown: false,
          status: 'Executing', // late out-of-order frame without completed_at
          started_at: 25_000,
        },
        {
          call_id: 'g2',
          name: 'Shell',
          description: 'cmd2',
          render_output_as_markdown: false,
          status: 'Success',
          completed_at: 25_000,
        },
      ],
    };
    let tgList = composeMessage(tg1, []);
    tgList = composeMessage(tg2, tgList);
    const mergedTg = tgList[0] as IMessageToolGroup;
    expect(mergedTg.created_at).toBe(20_000);
    expect(mergedTg.content[0]).toMatchObject({
      call_id: 'g1',
      status: 'Success',
      started_at: 20_000,
      completed_at: 22_000,
    });
    expect(mergedTg.content[1]).toMatchObject({
      call_id: 'g2',
      status: 'Success',
      started_at: 21_000,
      completed_at: 25_000,
    });

    // 3. acp_tool_call
    const acpDone: IMessageAcpToolCall = {
      id: 'acp-1',
      msg_id: 'acp-1',
      conversation_id: CONVERSATION_ID,
      type: 'acp_tool_call',
      position: 'left',
      created_at: 30_000,
      content: {
        session_id: 's1',
        update: {
          sessionUpdate: 'tool_call_update',
          tool_call_id: 'a1',
          status: 'completed',
          title: 'Read',
          kind: 'read',
          started_at: 30_000,
          completed_at: 32_000,
        },
      },
    };
    const acpLate: IMessageAcpToolCall = {
      id: 'acp-1-late',
      msg_id: 'acp-1',
      conversation_id: CONVERSATION_ID,
      type: 'acp_tool_call',
      position: 'left',
      created_at: 33_000,
      content: {
        session_id: 's1',
        update: {
          sessionUpdate: 'tool_call_update',
          tool_call_id: 'a1',
          status: 'in_progress',
          title: 'Read',
          kind: 'read',
          started_at: 33_000,
        },
      },
    };
    let acpList = composeMessage(acpDone, []);
    acpList = composeMessage(acpLate, acpList);
    const mergedAcp = acpList[0] as IMessageAcpToolCall;
    expect(mergedAcp.created_at).toBe(30_000);
    expect(mergedAcp.content.update.status).toBe('completed');
    expect(mergedAcp.content.update.started_at).toBe(30_000);
    expect(mergedAcp.content.update.completed_at).toBe(32_000);

    // 4. thinking
    const thStart: IMessageThinking = {
      id: 'th-1',
      msg_id: 'm1',
      conversation_id: CONVERSATION_ID,
      type: 'thinking',
      position: 'left',
      created_at: 40_000,
      content: { content: 'first', status: 'thinking', started_at: 40_000 },
    };
    const thDone: IMessageThinking = {
      id: 'th-done',
      msg_id: 'm1',
      conversation_id: CONVERSATION_ID,
      type: 'thinking',
      position: 'left',
      created_at: 43_000,
      content: { content: '', status: 'done', duration: 3_000, completed_at: 43_000 },
    };
    const thLateChunk: IMessageThinking = {
      id: 'th-late',
      msg_id: 'm1',
      conversation_id: CONVERSATION_ID,
      type: 'thinking',
      position: 'left',
      created_at: 44_000,
      content: { content: ' late', status: 'thinking', started_at: 44_000 },
    };
    let thList = composeMessage(thStart, []);
    thList = composeMessage(thDone, thList);
    thList = composeMessage(thLateChunk, thList);
    const mergedTh = thList[0] as IMessageThinking;
    expect(mergedTh.created_at).toBe(40_000);
    expect(mergedTh.content).toMatchObject({
      status: 'done',
      duration: 3_000,
      started_at: 40_000,
      completed_at: 43_000,
    });
  });

  it('preserves existing ACP status when partial tool_call_update omits status and keeps running until completed/failed (029 B1)', () => {
    const startFrame = transformMessage({
      type: 'acp_tool_call',
      msg_id: 'turn-1',
      conversation_id: CONVERSATION_ID,
      created_at: 10_000,
      data: {
        session_id: 's1',
        update: {
          sessionUpdate: 'tool_call',
          tool_call_id: 'acp-partial-1',
          status: 'in_progress',
          title: 'Run checks',
          kind: 'execute',
          started_at: 10_000,
        },
      },
    }) as IMessageAcpToolCall;

    // Core partial update omits status/kind and updates title/content only
    const titleOnlyUpdate = transformMessage({
      type: 'acp_tool_call',
      msg_id: 'turn-1',
      conversation_id: CONVERSATION_ID,
      created_at: 10_000,
      data: {
        session_id: 's1',
        update: {
          sessionUpdate: 'tool_call_update',
          tool_call_id: 'acp-partial-1',
          title: 'Run checks (2/5)',
          started_at: 10_000,
        },
      },
    }) as IMessageAcpToolCall;

    let list = composeMessage(startFrame, []);
    list = composeMessage(titleOnlyUpdate, list);

    expect(list).toHaveLength(1);
    const runningAcp = list[0] as IMessageAcpToolCall;
    expect(runningAcp.content.update.status).toBe('in_progress');
    expect(runningAcp.content.update.title).toBe('Run checks (2/5)');
    expect(runningAcp.content.update.kind).toBe('execute');
    expect(normalizeAcpToolCall(runningAcp)?.status).toBe('running');
    expect(getAcpToolCallMessageTiming(runningAcp)).toEqual({
      startedAt: 10_000,
      completedAt: undefined,
      durationMs: undefined,
      isRunning: true,
    });

    // Terminal completed freezes status and completed_at; late status-less or running frames cannot roll back
    const completedUpdate = transformMessage({
      type: 'acp_tool_call',
      msg_id: 'turn-1',
      conversation_id: CONVERSATION_ID,
      created_at: 10_000,
      data: {
        session_id: 's1',
        update: {
          sessionUpdate: 'tool_call_update',
          tool_call_id: 'acp-partial-1',
          status: 'completed',
          started_at: 10_000,
          completed_at: 16_000,
        },
      },
    }) as IMessageAcpToolCall;

    list = composeMessage(completedUpdate, list);
    list = composeMessage(titleOnlyUpdate, list);
    const doneAcp = list[0] as IMessageAcpToolCall;
    expect(doneAcp.content.update.status).toBe('completed');
    expect(doneAcp.content.update.completed_at).toBe(16_000);
    expect(getAcpToolCallMessageTiming(doneAcp)).toEqual({
      startedAt: 10_000,
      completedAt: 16_000,
      durationMs: 6_000,
      isRunning: false,
    });

    // Failed terminal also stops running and resists rollback
    const failedStart = transformMessage({
      type: 'acp_tool_call',
      msg_id: 'turn-1',
      conversation_id: CONVERSATION_ID,
      created_at: 20_000,
      data: {
        session_id: 's1',
        update: {
          sessionUpdate: 'tool_call',
          tool_call_id: 'acp-partial-fail',
          status: 'in_progress',
          title: 'Build',
          kind: 'execute',
          started_at: 20_000,
        },
      },
    }) as IMessageAcpToolCall;
    const failedPartial = transformMessage({
      type: 'acp_tool_call',
      msg_id: 'turn-1',
      conversation_id: CONVERSATION_ID,
      created_at: 20_000,
      data: {
        session_id: 's1',
        update: {
          sessionUpdate: 'tool_call_update',
          tool_call_id: 'acp-partial-fail',
          title: 'Build step 2',
        },
      },
    }) as IMessageAcpToolCall;
    const failedEnd = transformMessage({
      type: 'acp_tool_call',
      msg_id: 'turn-1',
      conversation_id: CONVERSATION_ID,
      created_at: 20_000,
      data: {
        session_id: 's1',
        update: {
          sessionUpdate: 'tool_call_update',
          tool_call_id: 'acp-partial-fail',
          status: 'failed',
          started_at: 20_000,
          completed_at: 24_000,
        },
      },
    }) as IMessageAcpToolCall;

    let failList = composeMessage(failedStart, []);
    failList = composeMessage(failedPartial, failList);
    expect(getAcpToolCallMessageTiming(failList[0] as IMessageAcpToolCall).isRunning).toBe(true);
    failList = composeMessage(failedEnd, failList);
    failList = composeMessage(failedPartial, failList);
    expect((failList[0] as IMessageAcpToolCall).content.update.status).toBe('failed');
    expect(getAcpToolCallMessageTiming(failList[0] as IMessageAcpToolCall)).toEqual({
      startedAt: 20_000,
      completedAt: 24_000,
      durationMs: 4_000,
      isRunning: false,
    });
  });

  it('merges same-segment text across non-segmenting plan snapshots without crossing tool or thinking boundaries (029 B4)', () => {
    const userMsg: IMessageText = {
      id: 'u-1',
      msg_id: 'u-1',
      conversation_id: CONVERSATION_ID,
      type: 'text',
      position: 'right',
      created_at: 9_000,
      content: { content: 'Inspect repo' },
    };
    const part1 = transformMessage({
      type: 'content',
      msg_id: 'seg-1',
      conversation_id: CONVERSATION_ID,
      created_at: 10_000,
      data: { content: 'working', started_at: 10_000 },
    });
    const planFrame = transformMessage({
      type: 'plan',
      msg_id: 'seg-1',
      turn_id: 'turn-1',
      conversation_id: CONVERSATION_ID,
      created_at: 11_000,
      data: {
        session_id: 's1',
        entries: [{ content: 'Step 1', status: 'in_progress' }],
      },
    }) as IMessagePlan;
    const part2 = transformMessage({
      type: 'content',
      msg_id: 'seg-1',
      conversation_id: CONVERSATION_ID,
      created_at: 10_000,
      data: { content: ' more', started_at: 10_000 },
    });
    const closeSeg1 = transformMessage({
      type: 'content',
      msg_id: 'seg-1',
      conversation_id: CONVERSATION_ID,
      created_at: 10_000,
      status: 'finish',
      data: { content: '', started_at: 10_000, completed_at: 14_000 },
    });
    const toolFrame = transformMessage({
      type: 'acp_tool_call',
      msg_id: 'seg-1',
      conversation_id: CONVERSATION_ID,
      created_at: 14_000,
      data: {
        session_id: 's1',
        update: {
          sessionUpdate: 'tool_call',
          tool_call_id: 'tool-after-plan',
          status: 'completed',
          title: 'Read file',
          kind: 'read',
          started_at: 14_000,
          completed_at: 17_000,
        },
      },
    });
    const finalReply = transformMessage({
      type: 'content',
      msg_id: 'seg-2',
      conversation_id: CONVERSATION_ID,
      created_at: 17_000,
      status: 'finish',
      data: { content: 'Final answer', started_at: 17_000, completed_at: 19_000 },
    });

    let liveList: TMessage[] = [userMsg];
    for (const frame of [part1, planFrame, part2, closeSeg1, toolFrame, finalReply]) {
      liveList = composeMessage(frame, liveList);
    }

    const visibleLive = liveList.filter((m) => m.type !== 'plan');
    expect(visibleLive).toHaveLength(4);
    expect((visibleLive[1] as IMessageText).content).toMatchObject({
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

    // Reloaded history has single merged text row + tool + final answer -> identical 2 steps and timing
    const reloadedVisible: TMessage[] = [
      userMsg,
      {
        id: 'seg-1',
        msg_id: 'seg-1',
        conversation_id: CONVERSATION_ID,
        type: 'text',
        position: 'left',
        status: 'finish',
        created_at: 10_000,
        content: { content: 'working more', started_at: 10_000, completed_at: 14_000 },
      },
      toolFrame!,
      finalReply!,
    ];
    const groupedReloaded = groupTurnSteps(reloadedVisible);
    const reloadedSteps = groupedReloaded.find((item) => item.type === 'turn_steps');
    expect(reloadedSteps).toMatchObject({
      type: 'turn_steps',
      stepCount: 2,
      startedAt: 10_000,
      completedAt: 17_000,
      durationMs: 7_000,
    });

    // Real tool or thinking boundaries are NEVER crossed even if a plan follows them
    let toolBoundaryList = composeMessage(part1, []);
    toolBoundaryList = composeMessage(toolFrame, toolBoundaryList);
    toolBoundaryList = composeMessage(planFrame, toolBoundaryList);
    toolBoundaryList = composeMessage(part2, toolBoundaryList);
    expect(toolBoundaryList.filter((m) => m.type === 'text')).toHaveLength(2);

    let thinkingBoundaryList = composeMessage(part1, []);
    thinkingBoundaryList = composeMessage(createThinkingMessage('th-1', 'reason'), thinkingBoundaryList);
    thinkingBoundaryList = composeMessage(planFrame, thinkingBoundaryList);
    thinkingBoundaryList = composeMessage(part2, thinkingBoundaryList);
    expect(thinkingBoundaryList.filter((m) => m.type === 'text')).toHaveLength(2);
  });
});

describe('normalizeAgentStreamError', () => {
  it('treats resolution-only error metadata as structured', () => {
    expect(
      normalizeAgentStreamError({
        message: 'Agent is still responding',
        resolution: {
          kind: 'wait_for_current_response',
        },
      })
    ).toEqual({
      message: 'Agent is still responding',
      resolution: {
        kind: 'wait_for_current_response',
      },
    });
  });

  it('drops unknown resolution kind and target values', () => {
    expect(
      normalizeAgentStreamError({
        message: 'Provider authentication failed',
        resolution: {
          kind: 'check_provider_credentials',
          target: 'unexpected_settings',
        },
      })
    ).toEqual({
      message: 'Provider authentication failed',
      resolution: {
        kind: 'check_provider_credentials',
      },
    });

    expect(
      normalizeAgentStreamError({
        message: 'Unknown recovery action',
        resolution: {
          kind: 'open_secret_panel',
          target: 'provider_settings',
        },
      })
    ).toBeUndefined();
  });

  it('preserves workspace path metadata on structured errors', () => {
    expect(
      normalizeAgentStreamError({
        message: 'The current Agent failed to run in this workspace path.',
        code: 'WORKSPACE_PATH_RUNTIME_UNAVAILABLE',
        workspacePath: '/tmp/Archive ',
      })
    ).toEqual({
      message: 'The current Agent failed to run in this workspace path.',
      code: 'WORKSPACE_PATH_RUNTIME_UNAVAILABLE',
      workspacePath: '/tmp/Archive ',
    });
  });

  it('preserves the rawError diagnostic summary on internal errors', () => {
    expect(
      normalizeAgentStreamError({
        message: 'Something went wrong, please try again.',
        code: 'AIONUI_INTERNAL_ERROR',
        rawError: {
          name: 'Error',
          message: 'connect ECONNREFUSED',
          code: 'ECONNREFUSED',
          status: 500,
          stack: 'Error: connect ECONNREFUSED\n    at frame',
        },
      })
    ).toEqual({
      message: 'Something went wrong, please try again.',
      code: 'AIONUI_INTERNAL_ERROR',
      rawError: {
        name: 'Error',
        message: 'connect ECONNREFUSED',
        code: 'ECONNREFUSED',
        status: 500,
        stack: 'Error: connect ECONNREFUSED\n    at frame',
      },
    });
  });

  it('drops malformed rawError fields and keeps only valid ones', () => {
    expect(
      normalizeAgentStreamError({
        message: 'Something went wrong, please try again.',
        code: 'AIONUI_INTERNAL_ERROR',
        rawError: {
          name: 'Error',
          message: 42,
          status: 'not-a-number',
          extra: 'ignored',
        },
      })
    ).toEqual({
      message: 'Something went wrong, please try again.',
      code: 'AIONUI_INTERNAL_ERROR',
      rawError: {
        name: 'Error',
      },
    });
  });

  it('omits rawError when it has no usable fields', () => {
    expect(
      normalizeAgentStreamError({
        message: 'Something went wrong, please try again.',
        code: 'AIONUI_INTERNAL_ERROR',
        rawError: { unrelated: true },
      })
    ).toEqual({
      message: 'Something went wrong, please try again.',
      code: 'AIONUI_INTERNAL_ERROR',
    });
  });
});

describe('normalizeTextMessageContent', () => {
  it('normalizes snake_case team metadata from an object payload', () => {
    expect(
      normalizeTextMessageContent({
        content: '已向 Lead Agent 报告就绪状态',
        teammate_message: true,
        sender_name: 'Codex Assistant',
        sender_backend: 'codex',
        sender_conversation_id: 'teammate-conversation-1',
      })
    ).toEqual({
      content: '已向 Lead Agent 报告就绪状态',
      teammateMessage: true,
      senderName: 'Codex Assistant',
      senderAgentType: 'codex',
      senderConversationId: 'teammate-conversation-1',
    });
  });

  it('preserves camelCase team metadata from an already-normalized object payload', () => {
    expect(
      normalizeTextMessageContent({
        content: 'online and ready',
        teammateMessage: true,
        senderName: 'Claude Assistant',
        senderAgentType: 'claude',
        senderConversationId: 'teammate-conversation-2',
        replace: true,
      })
    ).toEqual({
      content: 'online and ready',
      teammateMessage: true,
      senderName: 'Claude Assistant',
      senderAgentType: 'claude',
      senderConversationId: 'teammate-conversation-2',
      replace: true,
    });
  });

  it('normalizes JSON string text content from persisted DB payloads', () => {
    expect(
      normalizeTextMessageContent(
        JSON.stringify({
          content: '[Codex Assistant] idle',
          teammate_message: true,
          sender_name: 'Codex Assistant',
          sender_backend: 'codex',
          sender_conversation_id: 'teammate-conversation-3',
        })
      )
    ).toEqual({
      content: '[Codex Assistant] idle',
      teammateMessage: true,
      senderName: 'Codex Assistant',
      senderAgentType: 'codex',
      senderConversationId: 'teammate-conversation-3',
    });
  });

  it('keeps ordinary string text messages as plain content', () => {
    expect(normalizeTextMessageContent('hello')).toEqual({
      content: 'hello',
    });
  });

  it('lets stream-level replace override a plain text payload', () => {
    expect(normalizeTextMessageContent('replacement text', { replace: true })).toEqual({
      content: 'replacement text',
      replace: true,
    });
  });

  it('preserves valid started_at and completed_at on text content payloads and ignores invalid values (029)', () => {
    expect(
      normalizeTextMessageContent({
        content: 'step note',
        started_at: 10_000,
        completed_at: 12_500,
      })
    ).toEqual({
      content: 'step note',
      started_at: 10_000,
      completed_at: 12_500,
    });

    expect(
      normalizeTextMessageContent(
        JSON.stringify({
          content: 'persisted note',
          started_at: 20_000,
          completed_at: 21_000,
        })
      )
    ).toEqual({
      content: 'persisted note',
      started_at: 20_000,
      completed_at: 21_000,
    });

    expect(
      normalizeTextMessageContent({
        content: 'legacy',
        started_at: 0,
        completed_at: null,
      })
    ).toEqual({
      content: 'legacy',
    });
  });
});

describe('transformMessage', () => {
  it('returns undefined for hidden system stream messages', () => {
    const message: IResponseMessage = {
      type: 'system',
      data: 'cron metadata',
      msg_id: 'system-1',
      conversation_id: CONVERSATION_ID,
      hidden: true,
    };

    expect(transformMessage(message)).toBeUndefined();
  });

  it('uses explicit stream position for team projected user text messages', () => {
    const message: IResponseMessage = {
      type: 'text',
      data: {
        content: '你好',
      },
      msg_id: 'team-user-message-1',
      conversation_id: CONVERSATION_ID,
      position: 'right',
      status: 'finish',
      replace: true,
    };

    const transformed = transformMessage(message) as IMessageText;

    expect(transformed.type).toBe('text');
    expect(transformed.position).toBe('right');
    expect(transformed.status).toBe('finish');
    expect(transformed.content).toEqual({
      content: '你好',
      replace: true,
    });
  });

  it('normalizes team teammate metadata on realtime text messages', () => {
    const message: IResponseMessage = {
      type: 'text',
      data: {
        content: '[Codex Assistant] idle',
        teammate_message: true,
        sender_name: 'Codex Assistant',
        sender_backend: 'codex',
        sender_conversation_id: 'teammate-conversation-1',
      },
      msg_id: 'team-teammate-message-1',
      conversation_id: CONVERSATION_ID,
      position: 'left',
      status: 'finish',
    };

    const transformed = transformMessage(message) as IMessageText;

    expect(transformed.type).toBe('text');
    expect(transformed.position).toBe('left');
    expect(transformed.status).toBe('finish');
    expect(transformed.content).toEqual({
      content: '[Codex Assistant] idle',
      teammateMessage: true,
      senderName: 'Codex Assistant',
      senderAgentType: 'codex',
      senderConversationId: 'teammate-conversation-1',
    });
  });

  it('keeps plain text stream messages left when no explicit position is present', () => {
    const message: IResponseMessage = {
      type: 'text',
      data: {
        content: 'agent response',
      },
      msg_id: 'agent-message-1',
      conversation_id: CONVERSATION_ID,
    };

    const transformed = transformMessage(message) as IMessageText;

    expect(transformed.type).toBe('text');
    expect(transformed.position).toBe('left');
    expect(transformed.content.content).toBe('agent response');
  });

  it('preserves structured agent stream error metadata', () => {
    const message: IResponseMessage = {
      type: 'error',
      data: {
        message: 'The model provider rejected the request',
        code: 'USER_LLM_PROVIDER_AUTH_FAILED',
        ownership: 'user_llm_provider',
        detail: 'Provider returned 401.',
        workspacePath: '/tmp/provider-test',
        retryable: false,
        feedback_recommended: false,
        resolution: {
          kind: 'check_provider_credentials',
          target: 'provider_settings',
        },
      },
      msg_id: 'error-1',
      conversation_id: CONVERSATION_ID,
    };

    const transformed = transformMessage(message) as IMessageTips;

    expect(transformed.type).toBe('tips');
    expect(transformed.content.content).toBe('The model provider rejected the request');
    expect(transformed.content.error).toEqual({
      message: 'The model provider rejected the request',
      code: 'USER_LLM_PROVIDER_AUTH_FAILED',
      ownership: 'user_llm_provider',
      detail: 'Provider returned 401.',
      workspacePath: '/tmp/provider-test',
      retryable: false,
      feedback_recommended: false,
      resolution: {
        kind: 'check_provider_credentials',
        target: 'provider_settings',
      },
    });
  });

  it('preserves structured metadata on live tips error messages', () => {
    const message: IResponseMessage = {
      type: 'tips',
      data: {
        content: 'AionUI failed while sending the message',
        type: 'error',
        source: 'send_failed',
        code: 'INTERNAL_ERROR',
        error: {
          message: 'AionUI failed while sending the message',
          code: 'AIONUI_INTERNAL_ERROR',
          ownership: 'aionui',
          detail: 'Failed to write Codex sandbox config',
          retryable: true,
          feedback_recommended: true,
          resolution: {
            kind: 'send_feedback',
            target: 'feedback',
          },
        },
      },
      msg_id: 'tips-error-1',
      conversation_id: CONVERSATION_ID,
    };

    const transformed = transformMessage(message) as IMessageTips;

    expect(transformed.type).toBe('tips');
    expect(transformed.content.error).toEqual({
      message: 'AionUI failed while sending the message',
      code: 'AIONUI_INTERNAL_ERROR',
      ownership: 'aionui',
      detail: 'Failed to write Codex sandbox config',
      retryable: true,
      feedback_recommended: true,
      resolution: {
        kind: 'send_feedback',
        target: 'feedback',
      },
    });
  });

  it('preserves info tip type with code and params', () => {
    const message: IResponseMessage = {
      type: 'tips',
      data: {
        content: 'Select a slash command to continue',
        type: 'info',
        code: 'acp.empty_turn.choose_command',
        params: {
          command_count: 3,
        },
      },
      msg_id: 'tips-info-1',
      conversation_id: CONVERSATION_ID,
    };

    const transformed = transformMessage(message) as IMessageTips;

    expect(transformed.type).toBe('tips');
    expect(transformed.content).toMatchObject({
      content: 'Select a slash command to continue',
      type: 'info',
      code: 'acp.empty_turn.choose_command',
      params: {
        command_count: 3,
      },
    });
  });
});
