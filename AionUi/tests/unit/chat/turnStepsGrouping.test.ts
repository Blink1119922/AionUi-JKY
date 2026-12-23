/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { beforeEach, describe, expect, it } from 'vitest';
import type { IConversationArtifact } from '@/common/adapter/ipcBridge';
import type { IMessageAcpToolCall, IMessageText, IMessageTips, TMessage } from '@/common/chat/chatLib';
import {
  SUBSTANTIVE_ANSWER_LENGTH_THRESHOLD,
  clearConversationTurnStepsState,
  collectTopLevelProgressTextIds,
  groupTurnSteps,
  isSubstantiveAssistantAnswer,
  resetTurnStepsStateForTests,
  resolveTurnStepExpanded,
  setTurnStepUserToggled,
  type TurnGroupableItem,
} from '@/renderer/utils/chat/turnStepsGrouping';

const createUserText = (id: string, content = 'question', created_at = 1): IMessageText => ({
  id,
  msg_id: id,
  conversation_id: 'conv-1',
  type: 'text',
  position: 'right',
  content: { content },
  created_at,
});

const createAiText = (
  id: string,
  content: string,
  created_at = 2,
  extra?: Partial<IMessageText['content']>
): IMessageText => ({
  id,
  msg_id: id,
  conversation_id: 'conv-1',
  type: 'text',
  position: 'left',
  content: { content, ...extra },
  created_at,
});

const createAcpToolMessage = (
  id: string,
  status: 'in_progress' | 'completed' = 'completed',
  created_at = 2
): IMessageAcpToolCall =>
  ({
    id,
    msg_id: id,
    conversation_id: 'conv-1',
    type: 'acp_tool_call',
    position: 'left',
    created_at,
    content: {
      session_id: 'session-1',
      update: {
        sessionUpdate: 'tool_call_update',
        tool_call_id: `call-${id}`,
        status,
        title: `Tool ${id}`,
        kind: 'read',
      },
    },
  }) as IMessageAcpToolCall;

const createToolSummary = (
  id: string,
  toolIds: string[],
  status: 'in_progress' | 'completed' = 'completed',
  created_at = 2
): TurnGroupableItem => ({
  type: 'tool_summary',
  id: `tool-summary-${id}`,
  messages: toolIds.map((tid) => createAcpToolMessage(tid, status, created_at)),
  sourceMessageIds: toolIds,
  created_at,
});

describe('groupTurnSteps', () => {
  it('groups multi-block intermediate steps [tool_1, progress_text, tool_2] before final answer in original order', () => {
    const items: TurnGroupableItem[] = [
      createUserText('u-1', 'Run two tools and summarize', 1),
      createToolSummary('1', ['t-1'], 'completed', 2),
      createAiText('progress-1', 'Checked first file, running second tool...', 3),
      createToolSummary('2', ['t-2'], 'completed', 4),
      createAiText('final-1', 'Here is the final answer.', 5),
    ];

    const grouped = groupTurnSteps(items);

    expect(grouped).toHaveLength(3);
    expect((grouped[0] as TMessage).id).toBe('u-1');
    expect(grouped[1]).toMatchObject({
      type: 'turn_steps',
      turnKey: 't-1',
      stepCount: 3,
      sourceMessageIds: ['t-1', 'progress-1', 't-2'],
      isLastTurn: true,
    });
    if (grouped[1].type === 'turn_steps') {
      expect(grouped[1].steps.map((s) => s.id)).toEqual(['tool-summary-1', 'progress-1', 'tool-summary-2']);
    }
    expect((grouped[2] as TMessage).id).toBe('final-1');
  });

  it('avoids nested wrapper when intermediate steps consist of only a single tool_summary', () => {
    const items: TurnGroupableItem[] = [
      createUserText('u-1', 'Quick lookup', 1),
      createToolSummary('1', ['t-1', 't-2'], 'completed', 2),
      createAiText('final-1', 'Found both matches.', 3),
    ];

    const grouped = groupTurnSteps(items);

    expect(grouped).toHaveLength(3);
    expect(grouped[1]).toMatchObject({
      type: 'tool_summary',
      id: 'tool-summary-1',
      turnKey: 't-1',
      isLastTurn: true,
    });
    expect((grouped[2] as TMessage).id).toBe('final-1');
  });

  it('does not swallow intermediate text when the turn ends with a tool call and has no final answer', () => {
    const items: TurnGroupableItem[] = [
      createUserText('u-1', 'Delegate to teammate', 1),
      createToolSummary('1', ['t-1'], 'completed', 2),
      createAiText('progress-1', 'Sending findings to coordinator...', 3),
      createToolSummary('2', ['t-2'], 'completed', 4),
    ];

    const grouped = groupTurnSteps(items);

    expect(grouped.map((item) => item.id)).toEqual(['u-1', 'tool-summary-1', 'progress-1', 'tool-summary-2']);
    expect(grouped.some((item) => item.type === 'turn_steps')).toBe(false);
  });

  it('does not fold consecutive plain text messages when no tool/thinking/file step occurred', () => {
    const items: TurnGroupableItem[] = [
      createAiText('text-before', 'before the plan', 1),
      createAiText('text-after', 'after the plan', 3),
    ];

    const grouped = groupTurnSteps(items);

    expect(grouped.map((item) => item.id)).toEqual(['text-before', 'text-after']);
    expect(grouped.some((item) => item.type === 'turn_steps')).toBe(false);
  });

  it('treats Team teammateMessage as a turn boundary instead of swallowing it as intermediate text or final answer', () => {
    const items: TurnGroupableItem[] = [
      createUserText('u-1', 'Start team task', 1),
      createToolSummary('1', ['t-1'], 'completed', 2),
      createAiText('progress-1', 'Delegating...', 3),
      createAiText('final-1', 'Dispatched worker.', 4),
      createAiText('teammate-msg-1', '@leader worker finished task', 5, { teammateMessage: true }),
      createToolSummary('2', ['t-2'], 'in_progress', 6),
    ];

    const grouped = groupTurnSteps(items);

    expect(grouped.map((item) => item.id)).toEqual([
      'u-1',
      'turn-steps-t-1',
      'final-1',
      'teammate-msg-1',
      'tool-summary-2',
    ]);
    expect(grouped[1]).toMatchObject({
      type: 'turn_steps',
      turnKey: 't-1',
      isLastTurn: false,
    });
    expect(grouped[4]).toMatchObject({
      type: 'tool_summary',
      turnKey: 't-2',
      isLastTurn: true,
    });
  });

  it('folds intermediate progress text and tools on both sides of an interleaved teammateMessage within the same assistant reply while keeping teammateMessage visible in place', () => {
    const items: TurnGroupableItem[] = [
      createUserText('u-1', 'Coordinate and finish report', 1),
      createToolSummary('1', ['t-1'], 'completed', 2),
      createAiText('progress-1', 'First tool done, waiting on second check...', 3),
      createAiText('teammate-msg-1', '@leader worker-a finished sub-task', 4, { teammateMessage: true }),
      createToolSummary('2', ['t-2'], 'completed', 5),
      createAiText('final-1', 'All checks complete, here is the final report.', 6),
    ];

    const grouped = groupTurnSteps(items);

    expect(grouped.map((item) => item.id)).toEqual([
      'u-1',
      'turn-steps-t-1',
      'teammate-msg-1',
      'tool-summary-2',
      'final-1',
    ]);
    expect(grouped[1]).toMatchObject({
      type: 'turn_steps',
      turnKey: 't-1',
      stepCount: 2,
      sourceMessageIds: ['t-1', 'progress-1'],
      isLastTurn: true,
      finalAnswerId: 'final-1',
    });
    if (grouped[1].type === 'turn_steps') {
      expect(grouped[1].steps.map((s) => s.id)).toEqual(['tool-summary-1', 'progress-1']);
    }
    expect((grouped[2] as TMessage).id).toBe('teammate-msg-1');
    expect(grouped[3]).toMatchObject({
      type: 'tool_summary',
      id: 'tool-summary-2',
      turnKey: 't-1',
      isLastTurn: true,
      finalAnswerId: 'final-1',
    });
    expect((grouped[4] as TMessage).id).toBe('final-1');
  });

  it('keeps prior turn final answer separate when teammateMessage arrives after a plain-text reply or distinct backend_turn_id', () => {
    const afterPlainReply: TurnGroupableItem[] = [
      createUserText('u-1', 'Ping', 1),
      createAiText('final-1', 'Standing by for teammate.', 2),
      createAiText('teammate-msg-1', '@leader ready', 3, { teammateMessage: true }),
      createToolSummary('2', ['t-2'], 'completed', 4),
      createAiText('final-2', 'Done.', 5),
    ];

    expect(groupTurnSteps(afterPlainReply).map((item) => item.id)).toEqual([
      'u-1',
      'final-1',
      'teammate-msg-1',
      'tool-summary-2',
      'final-2',
    ]);

    const distinctTurnIds: TurnGroupableItem[] = [
      createUserText('u-1', 'Run step 1', 1),
      {
        ...createToolSummary('1', ['t-1'], 'completed', 2),
        messages: [{ ...createAcpToolMessage('t-1', 'completed', 2), backend_turn_id: 'turn-1' }],
      },
      { ...createAiText('final-1', 'Turn 1 complete.', 3), backend_turn_id: 'turn-1' },
      createAiText('teammate-msg-1', '@leader start turn 2', 4, { teammateMessage: true }),
      {
        ...createToolSummary('2', ['t-2'], 'completed', 5),
        messages: [{ ...createAcpToolMessage('t-2', 'completed', 5), backend_turn_id: 'turn-2' }],
      },
      { ...createAiText('final-2', 'Turn 2 complete.', 6), backend_turn_id: 'turn-2' },
    ];

    const groupedDistinct = groupTurnSteps(distinctTurnIds);
    expect(groupedDistinct.map((item) => item.id)).toEqual([
      'u-1',
      'tool-summary-1',
      'final-1',
      'teammate-msg-1',
      'tool-summary-2',
      'final-2',
    ]);
    expect(groupedDistinct[1]).toMatchObject({ turnKey: 't-1', isLastTurn: false });
    expect(groupedDistinct[4]).toMatchObject({ turnKey: 't-2', isLastTurn: true });
  });

  it('keeps artifacts and trailing tips at top level outside turn_steps', () => {
    const artifact: IConversationArtifact = {
      id: 'art-1',
      conversation_id: 'conv-1',
      kind: 'skill_suggest',
      status: 'pending',
      payload: {},
      created_at: 3,
      updated_at: 3,
    } as unknown as IConversationArtifact;

    const trailingTip: IMessageTips = {
      id: 'tip-1',
      msg_id: 'tip-1',
      conversation_id: 'conv-1',
      type: 'tips',
      position: 'center',
      content: { content: 'Session reconnected', type: 'info' },
      created_at: 6,
    };

    const items: TurnGroupableItem[] = [
      createUserText('u-1', 'Build feature', 1),
      createToolSummary('1', ['t-1'], 'completed', 2),
      { type: 'artifact', id: 'art-1', artifact, created_at: 3 },
      createAiText('progress-1', 'Almost done...', 4),
      createAiText('final-1', 'Feature ready.', 5),
      trailingTip,
    ];

    const grouped = groupTurnSteps(items);

    expect(grouped.map((item) => item.id)).toEqual(['u-1', 'turn-steps-t-1', 'art-1', 'final-1', 'tip-1']);
  });

  it('aggregates turn_steps time span from earliest valid start to latest valid completion and avoids fabricating 0s on legacy history (029)', () => {
    const tool1: IMessageAcpToolCall = {
      ...createAcpToolMessage('t-1', 'completed', 10_000),
      content: {
        session_id: 'session-1',
        update: {
          sessionUpdate: 'tool_call_update',
          tool_call_id: 'call-t-1',
          status: 'completed',
          title: 'Tool t-1',
          kind: 'read',
          started_at: 10_000,
          completed_at: 13_000,
        },
      },
    };
    const progress = createAiText('progress-1', 'Intermediate note', 13_100, {
      started_at: 13_100,
      completed_at: 14_500,
    });
    const fileSummary: TurnGroupableItem = {
      type: 'file_summary',
      id: 'summary-f1',
      diffs: [],
      sourceMessageIds: ['f-1', 'f-2'],
      created_at: 14_600,
      startedAt: 14_600,
      completedAt: 17_000,
      durationMs: 2_400,
    };

    const grouped = groupTurnSteps([
      createUserText('u-1', 'Run steps', 9_000),
      {
        type: 'tool_summary',
        id: 'tool-summary-1',
        messages: [tool1],
        sourceMessageIds: ['t-1'],
        created_at: 10_000,
      },
      progress,
      fileSummary,
      createAiText('final-1', 'Done.', 18_000),
    ]);

    expect(grouped[1]).toMatchObject({
      type: 'turn_steps',
      startedAt: 10_000,
      completedAt: 17_000,
      durationMs: 7_000,
      hasRunningSteps: false,
    });

    // Historical turn without any completed_at must keep completedAt/durationMs undefined (never 0)
    const legacyGrouped = groupTurnSteps([
      createUserText('u-legacy', 'Old question', 50_000),
      createToolSummary('legacy-1', ['legacy-t1'], 'completed', 51_000),
      createAiText('legacy-progress', 'Old progress', 52_000),
      createAiText('legacy-final', 'Old answer', 53_000),
    ]);
    const legacySteps = legacyGrouped[1];
    expect(legacySteps.type).toBe('turn_steps');
    if (legacySteps.type === 'turn_steps') {
      expect(legacySteps.startedAt).toBe(51_000);
      expect(legacySteps.completedAt).toBeUndefined();
      expect(legacySteps.durationMs).toBeUndefined();
    }
  });

  it('identifies top-level intermediate progress text preceding tools before final reply arrives (029 B3)', () => {
    const groupedInFlight = groupTurnSteps([
      createUserText('u-prev', 'Earlier question', 1_000),
      createAiText('a-prev', 'Earlier final answer', 2_000),
      createUserText('u-cur', 'Current question', 10_000),
      createAiText('p-1', 'Working before tool...', 11_000),
      createToolSummary('ts-live', ['t-live'], 'in_progress', 12_000),
    ]);

    const progressIds = collectTopLevelProgressTextIds(groupedInFlight);
    expect(progressIds.has('p-1')).toBe(true);
    expect(progressIds.has('a-prev')).toBe(false);
    expect(progressIds.has('u-cur')).toBe(false);

    // Once final answer arrives, p-1 moves into turn_steps and final answer is NOT a progress text
    const groupedCompleted = groupTurnSteps([
      createUserText('u-cur', 'Current question', 10_000),
      createAiText('p-1', 'Working before tool...', 11_000),
      createToolSummary('ts-live', ['t-live'], 'completed', 12_000),
      createAiText('a-final', 'Final answer', 15_000),
    ]);
    const completedProgressIds = collectTopLevelProgressTextIds(groupedCompleted);
    expect(completedProgressIds.size).toBe(0);
  });
});

describe('isSubstantiveAssistantAnswer (031)', () => {
  it('exports SUBSTANTIVE_ANSWER_LENGTH_THRESHOLD initialized to 400 and enforces it on cleaned text', () => {
    expect(SUBSTANTIVE_ANSWER_LENGTH_THRESHOLD).toBe(400);

    const belowThreshold = 'a'.repeat(SUBSTANTIVE_ANSWER_LENGTH_THRESHOLD - 1);
    const atThreshold = 'a'.repeat(SUBSTANTIVE_ANSWER_LENGTH_THRESHOLD);

    expect(isSubstantiveAssistantAnswer(createAiText('below', belowThreshold))).toBe(false);
    expect(isSubstantiveAssistantAnswer(createAiText('at', atThreshold))).toBe(true);

    // Leading/trailing whitespace, <think> blocks, and [SKILL_SUGGEST] blocks do not inflate cleaned length
    expect(
      isSubstantiveAssistantAnswer(createAiText('padded', `${'   '.repeat(200)}Checking files...${'   '.repeat(200)}`))
    ).toBe(false);
    expect(
      isSubstantiveAssistantAnswer(
        createAiText(
          'think-heavy',
          `<think>${'x'.repeat(600)}\n## Hidden heading\n| A | B |\n| --- | --- |\n| 1 | 2 |</think>\nChecking next file...`
        )
      )
    ).toBe(false);
    expect(
      isSubstantiveAssistantAnswer(
        createAiText(
          'skill-heavy',
          `Still checking...[SKILL_SUGGEST]name: demo\ndescription: ${'y'.repeat(500)}[/SKILL_SUGGEST]`
        )
      )
    ).toBe(false);
  });

  it.each(['交付结论\n========\n全部通过。', '  标题\r\n   ----  '])('recognizes Setext headings: %s', (text) => {
    expect(isSubstantiveAssistantAnswer(createAiText('answer', text))).toBe(true);
  });

  it.each([
    '~~~md\n标题\n====\n~~~',
    '检查中\n\n---',
    '检查中\n--- | ---',
    '| --- | --- |\n---',
    '- 检查中\n---',
    '1. 检查中\n---',
    '> 引用\n---',
    '    code\n---',
    '---\n---',
  ])('ignores non-heading Setext lookalikes: %s', (text) => {
    expect(isSubstantiveAssistantAnswer(createAiText('progress', text))).toBe(false);
  });

  it('detects Markdown tables and ATX headings outside fenced code blocks', () => {
    // GFM table with outer pipes (matches issue 031 real-world report)
    const tableReport = [
      '问题 029 与 030 已全部修复并完成合流。',
      '',
      '| 仓库 / 分支 | 最终合流提交 | 核心落地内容 |',
      '| --- | --- | --- |',
      '| AionCore | 17e3da20 | 029 计时与 030 技能治理 |',
      '| AionUi | cbfae02da | 统一技能管理台 |',
      '',
      '- [版本配对清单](file:///J:/ExampleWorkspace/L/AionUi-src/outputs/manifest.md)',
    ].join('\n');
    expect(isSubstantiveAssistantAnswer(createAiText('tbl-1', tableReport))).toBe(true);

    // GFM table without outer pipes, with alignment colons, single-column piped, and escaped pipe
    expect(isSubstantiveAssistantAnswer(createAiText('tbl-2', 'Col A | Col B\n:--- | ---:\n1 | 2'))).toBe(true);
    expect(isSubstantiveAssistantAnswer(createAiText('tbl-3', '| Item |\n| --- |\n| Done |'))).toBe(true);
    expect(isSubstantiveAssistantAnswer(createAiText('tbl-4', '| A \\| B | C |\n| --- | --- |\n| x | y |'))).toBe(true);

    // ATX headings (# through ######, up to 3 leading spaces, optional closing hashes, CRLF)
    expect(isSubstantiveAssistantAnswer(createAiText('h-1', '# 总结\r\n修改已完成。'))).toBe(true);
    expect(isSubstantiveAssistantAnswer(createAiText('h-2', '   ### 变更明细\n- 更新分组函数'))).toBe(true);
    expect(isSubstantiveAssistantAnswer(createAiText('h-3', '## Result ##\nAll checks passed.'))).toBe(true);
    expect(isSubstantiveAssistantAnswer(createAiText('h-4', '## C#\nRuntime note'))).toBe(true);
    expect(isSubstantiveAssistantAnswer(createAiText('h-5', '## #031 交付总结'))).toBe(true);

    // Heading or table AFTER a closed fenced code block still counts
    expect(
      isSubstantiveAssistantAnswer(createAiText('after-fence', '```bash\n# comment\n```\n\n## Final Summary'))
    ).toBe(true);
    expect(isSubstantiveAssistantAnswer(createAiText('inline-backticks', '```inline``` note\n## Real Heading'))).toBe(
      true
    );
  });

  it('ignores pipes and hashes inside fenced code blocks and rejects non-table/non-heading progress notes', () => {
    const fencedHash = ['Running shell check:', '```bash', '# Inspect git status', 'git status', '```'].join('\n');
    const tildeFence = [
      'Checking script:',
      '~~~markdown',
      '## Heading inside tilde fence',
      '| A | B |',
      '| --- | --- |',
      '~~~',
    ].join('\n');
    const nestedFence = ['Sample:', '````markdown', '```md', '## Nested heading', '```', '````'].join('\n');
    const unclosedFence = ['Streaming snippet:', '```python', '# unclosed comment', '| A | B |', '| --- | --- |'].join(
      '\n'
    );
    const splitByFence = ['a | b', '```txt', 'code', '```', '--- | ---'].join('\n');

    expect(isSubstantiveAssistantAnswer(createAiText('f-1', fencedHash))).toBe(false);
    expect(isSubstantiveAssistantAnswer(createAiText('f-2', tildeFence))).toBe(false);
    expect(isSubstantiveAssistantAnswer(createAiText('f-3', nestedFence))).toBe(false);
    expect(isSubstantiveAssistantAnswer(createAiText('f-4', unclosedFence))).toBe(false);
    expect(isSubstantiveAssistantAnswer(createAiText('f-5', splitByFence))).toBe(false);

    // Short progress notes, inline #refs, inline pipes, horizontal rules, 4-space indented code, mismatched columns
    const progressSamples = [
      '已核对 AionCore 与 AionUi 基线，继续检查 turnStepsGrouping.ts 与测试文件。',
      'Fixed issue #031 and #032, running targeted Vitest suite next.',
      '#031 reproduced locally; next step is checking DOM tests.',
      '####### Seven hashes is not a heading',
      '## ##',
      '    ## Indented 4 spaces is a code block',
      '    | A | B |\n    | --- | --- |',
      'Running rg foo | head -n 5\nChecking output | next step',
      'Option A | Option B\n---',
      'a | b | c\n--- | ---',
      '|   |   |\n| --- | --- |',
    ];
    for (const [idx, sample] of progressSamples.entries()) {
      expect(isSubstantiveAssistantAnswer(createAiText(`prog-${idx}`, sample)), sample).toBe(false);
    }

    // User, teammate, and non-text messages are never substantive assistant answers
    expect(isSubstantiveAssistantAnswer(createUserText('u-tbl', '## Heading\n| A | B |\n| --- | --- |'))).toBe(false);
    expect(
      isSubstantiveAssistantAnswer(
        createAiText('tm-tbl', '## Heading\n| A | B |\n| --- | --- |', 2, { teammateMessage: true })
      )
    ).toBe(false);
    expect(
      isSubstantiveAssistantAnswer(
        createAiText('tm-snake', '## Heading', 2, { teammate_message: true } as Partial<IMessageText['content']>)
      )
    ).toBe(false);
    expect(isSubstantiveAssistantAnswer(createAcpToolMessage('t-1'))).toBe(false);
    expect(isSubstantiveAssistantAnswer(createAiText('empty', '   '))).toBe(false);
  });
});

describe('groupTurnSteps preserves substantive answers (031)', () => {
  const createTimedToolSummary = (
    id: string,
    toolId: string,
    startedAt: number,
    completedAt: number,
    backendTurnId?: string
  ): TurnGroupableItem => {
    const tool: IMessageAcpToolCall = {
      ...createAcpToolMessage(toolId, 'completed', startedAt),
      ...(backendTurnId ? { backend_turn_id: backendTurnId } : {}),
      content: {
        session_id: 'session-1',
        update: {
          sessionUpdate: 'tool_call_update',
          tool_call_id: `call-${toolId}`,
          status: 'completed',
          title: `Tool ${toolId}`,
          kind: 'read',
          started_at: startedAt,
          completed_at: completedAt,
        },
      },
    };
    return {
      type: 'tool_summary',
      id: `tool-summary-${id}`,
      messages: [tool],
      sourceMessageIds: [toolId],
      created_at: startedAt,
    };
  };

  const tableAnswerContent = [
    '交付完成，详见下表与链接：',
    '',
    '| 仓库 | 提交 | 说明 |',
    '| --- | --- | --- |',
    '| AionUi | cbfae02da | 029/030 合流 |',
    '',
    '- [交付文档](file:///J:/ExampleWorkspace/L/AionUi-src/docs/adr/0008.md)',
  ].join('\n');

  it('keeps substantive answer with table and links outside steps and splits surrounding tools into independent groups with per-group 029 timings', () => {
    const items: TurnGroupableItem[] = [
      createUserText('u-1', 'Deliver 029/030 and verify', 9_000),
      createTimedToolSummary('1', 't-1', 10_000, 13_000),
      createAiText('p-1', 'Checked repo hashes...', 13_100, { started_at: 13_100, completed_at: 14_000 }),
      createAiText('ans-1', tableAnswerContent, 14_500, { started_at: 14_500, completed_at: 18_000 }),
      createTimedToolSummary('2', 't-2', 20_000, 25_000),
      createAiText('p-2', 'Updating ADR line 9...', 25_100, { started_at: 25_100, completed_at: 26_000 }),
      createAiText('sup-1', '补充副队长最终只读独立验收结论：全部实测一致。', 27_000, {
        started_at: 27_000,
        completed_at: 28_000,
      }),
    ];

    const grouped = groupTurnSteps(items);

    expect(grouped.map((item) => item.id)).toEqual(['u-1', 'turn-steps-t-1', 'ans-1', 'turn-steps-t-2', 'sup-1']);
    expect(grouped[1]).toMatchObject({
      type: 'turn_steps',
      id: 'turn-steps-t-1',
      turnKey: 't-1',
      stepCount: 2,
      sourceMessageIds: ['t-1', 'p-1'],
      startedAt: 10_000,
      completedAt: 14_000,
      durationMs: 4_000,
      isLastTurn: false,
      finalAnswerId: 'ans-1',
    });
    expect(grouped[3]).toMatchObject({
      type: 'turn_steps',
      id: 'turn-steps-t-2',
      turnKey: 't-2',
      stepCount: 2,
      sourceMessageIds: ['t-2', 'p-2'],
      startedAt: 20_000,
      completedAt: 26_000,
      durationMs: 6_000,
      isLastTurn: true,
      finalAnswerId: 'sup-1',
    });

    // All generated IDs are unique
    const ids = grouped.map((item) => item.id);
    expect(new Set(ids).size).toBe(ids.length);
  });

  it('keeps single tools on both sides of a substantive answer as independent tool_summary groups without empty wrappers', () => {
    const items: TurnGroupableItem[] = [
      createUserText('u-1', 'Report then verify', 9_000),
      createTimedToolSummary('1', 't-1', 10_000, 12_000),
      createAiText('ans-1', tableAnswerContent, 13_000),
      createTimedToolSummary('2', 't-2', 15_000, 19_000),
      createAiText('sup-1', '补充说明完成。', 20_000),
    ];

    const grouped = groupTurnSteps(items);

    expect(grouped.map((item) => item.id)).toEqual(['u-1', 'tool-summary-1', 'ans-1', 'tool-summary-2', 'sup-1']);
    expect(grouped[1]).toMatchObject({
      type: 'tool_summary',
      turnKey: 't-1',
      startedAt: 10_000,
      completedAt: 12_000,
      durationMs: 2_000,
      isLastTurn: false,
      finalAnswerId: 'ans-1',
    });
    expect(grouped[3]).toMatchObject({
      type: 'tool_summary',
      turnKey: 't-2',
      startedAt: 15_000,
      completedAt: 19_000,
      durationMs: 4_000,
      isLastTurn: true,
      finalAnswerId: 'sup-1',
    });
  });

  it('does not create empty or text-only folding groups when no non-text steps precede or follow a substantive answer', () => {
    // Screenshot shape: substantive answer first, then tools, then short supplement
    const answerFirst: TurnGroupableItem[] = [
      createUserText('u-1', 'Deliver', 1),
      createAiText('ans-1', tableAnswerContent, 2),
      createTimedToolSummary('1', 't-1', 3_000, 5_000),
      createAiText('sup-1', '补充说明。', 6_000),
    ];
    expect(groupTurnSteps(answerFirst).map((item) => item.id)).toEqual(['u-1', 'ans-1', 'tool-summary-1', 'sup-1']);

    // Consecutive substantive answers and plain-text slices without non-text steps
    const noNonTextBetween: TurnGroupableItem[] = [
      createUserText('u-1', 'Explain', 1),
      createAiText('short-lead', '先给结论：', 2),
      createAiText('ans-1', '## 方案一\n内容如下', 3),
      createAiText('ans-2', '## 方案二\n内容如下', 4),
      createAiText('short-mid', '顺便补充一句', 5),
      createAiText('sup-1', '完毕。', 6),
    ];
    const groupedPlain = groupTurnSteps(noNonTextBetween);
    expect(groupedPlain.map((item) => item.id)).toEqual(['u-1', 'short-lead', 'ans-1', 'ans-2', 'short-mid', 'sup-1']);
    expect(groupedPlain.some((item) => item.type === 'turn_steps')).toBe(false);
  });

  it.each([
    ['same', 'shared', 'shared', 't1'],
    ['missing', undefined, undefined, 't1'],
    ['different', 'first', 'second', 't3'],
  ])('preserves a closed group while the teammate follow-up has no answer (%s turn IDs)', (_, first, second, key) => {
    const initial = [
      createTimedToolSummary('1', 't1', 1, 2, first),
      createAiText('note', 'Checking...', 3),
      createTimedToolSummary('2', 't2', 4, 5, first),
      createAiText('ans', 'Done', 6),
      createAiText('tm', 'Ready', 7, { teammateMessage: true }),
      createTimedToolSummary('3', 't3', 8, 9, second),
    ];
    const pending = groupTurnSteps(initial);
    expect(pending.map((item) => item.id)).toEqual(['turn-steps-t1', 'ans', 'tm', 'tool-summary-3']);
    expect(pending[0]).toMatchObject({
      turnKey: 't1',
      sourceMessageIds: ['t1', 'note', 't2'],
      finalAnswerId: 'ans',
      isLastTurn: false,
    });
    expect(pending[3]).toMatchObject({ turnKey: key, isLastTurn: true });
    const completed = groupTurnSteps([...initial, createAiText('final', 'Finished', 10)]);
    expect(completed.map((item) => item.id)).toEqual(
      key === 't1'
        ? ['turn-steps-t1', 'tm', 'tool-summary-3', 'final']
        : ['turn-steps-t1', 'ans', 'tm', 'tool-summary-3', 'final']
    );
    expect(completed.at(-2)).toMatchObject({ turnKey: key });
  });

  it('keeps the same turn key on both sides of a bridge as the final text arrives', () => {
    const initial = [
      createAiText('p1', 'Checking...'),
      createTimedToolSummary('1', 'a', 2, 3, 'shared'),
      createAiText('tm', 'Ready', 4, { teammateMessage: true }),
      createAiText('p2', 'Verifying...'),
      createTimedToolSummary('2', 'b', 5, 6, 'shared'),
    ];
    for (const items of [initial, [...initial, createAiText('sup', 'Done')]]) {
      const groups = groupTurnSteps(items).filter((item) => item.type === 'tool_summary' || item.type === 'turn_steps');
      expect(groups.map((group) => group.turnKey)).toEqual(['a', 'a']);
      expect(new Set(groups.map((group) => group.id)).size).toBe(2);
    }
  });

  it('does not create an empty progress card for a hidden text slice', () => {
    const items = [
      { ...createAiText('hidden', '<think>internal</think>'), backend_turn_id: 'shared' },
      createAiText('tm', 'Ready', 3, { teammateMessage: true }),
      createTimedToolSummary('1', 'a', 4, 5, 'shared'),
      createAiText('answer', 'Done'),
    ];
    expect(groupTurnSteps(items).map((item) => item.id)).toEqual(['hidden', 'tm', 'tool-summary-1', 'answer']);
  });

  it('folds text-only slices on either side of a tool in one backend turn without moving teammate messages', () => {
    const note = (id: string) => ({ ...createAiText(id, 'Checking...'), backend_turn_id: 'shared' });
    const teammate = (id: string) => createAiText(id, 'Ready', 3, { teammateMessage: true });
    const before = [
      createTimedToolSummary('1', 'a', 1, 2, 'shared'),
      createAiText('report', '## Done'),
      note('p1'),
      teammate('tm1'),
    ];
    const after = [teammate('tm2'), note('p2'), note('answer')];
    const grouped = groupTurnSteps([...before, createTimedToolSummary('2', 'b', 4, 5, 'shared'), ...after]);
    expect(grouped.map((item) => item.id)).toEqual([
      'tool-summary-1',
      'report',
      'turn-steps-p1',
      'tm1',
      'tool-summary-2',
      'tm2',
      'turn-steps-p2',
      'answer',
    ]);
    expect(grouped.filter((item) => item.type === 'turn_steps')).toMatchObject([
      { turnKey: 'b', stepCount: 1, sourceMessageIds: ['p1'] },
      { turnKey: 'b', stepCount: 1, sourceMessageIds: ['p2'] },
    ]);
    expect(groupTurnSteps([...before, note('answer')]).map((item) => item.id)).toEqual([
      'tool-summary-1',
      'report',
      'p1',
      'tm1',
      'answer',
    ]);
  });

  it('preserves substantive answers across bridged teammateMessage turns (both before and after teammateMessage)', () => {
    // Case A: substantive answer before teammateMessage, tools + supplement after (same backend_turn_id)
    const bridgedBefore: TurnGroupableItem[] = [
      createUserText('u-1', 'Deliver and confirm', 1_000),
      createTimedToolSummary('1', 't-1', 2_000, 5_000, 'turn-shared'),
      { ...createAiText('ans-1', tableAnswerContent, 6_000), backend_turn_id: 'turn-shared' },
      createAiText('tm-1', '[milestone] ADR line 9 wording note', 7_000, { teammateMessage: true }),
      createTimedToolSummary('2', 't-2', 8_000, 12_000, 'turn-shared'),
      {
        ...createAiText('p-2', 'Fixing ADR line 9...', 12_500, { started_at: 12_500, completed_at: 13_000 }),
        backend_turn_id: 'turn-shared',
      },
      { ...createAiText('sup-1', '补充验收结论：已校准文档表述。', 14_000), backend_turn_id: 'turn-shared' },
    ];

    const groupedBefore = groupTurnSteps(bridgedBefore);
    expect(groupedBefore.map((item) => item.id)).toEqual([
      'u-1',
      'tool-summary-1',
      'ans-1',
      'tm-1',
      'turn-steps-t-2',
      'sup-1',
    ]);
    expect(groupedBefore[1]).toMatchObject({
      type: 'tool_summary',
      turnKey: 't-1',
      startedAt: 2_000,
      completedAt: 5_000,
      durationMs: 3_000,
      isLastTurn: false,
      finalAnswerId: 'ans-1',
    });
    expect(groupedBefore[4]).toMatchObject({
      type: 'turn_steps',
      id: 'turn-steps-t-2',
      turnKey: 't-2',
      startedAt: 8_000,
      completedAt: 13_000,
      durationMs: 5_000,
      isLastTurn: true,
      finalAnswerId: 'sup-1',
    });

    // Case B: substantive answer AFTER teammateMessage, followed by more tools + supplement
    const bridgedAfter: TurnGroupableItem[] = [
      createUserText('u-1', 'Coordinate', 1_000),
      createTimedToolSummary('1', 't-1', 2_000, 4_000),
      createAiText('p-1', 'Waiting for worker...', 4_500, { started_at: 4_500, completed_at: 5_000 }),
      createAiText('tm-1', '@leader worker ready', 6_000, { teammateMessage: true }),
      createTimedToolSummary('2', 't-2', 7_000, 9_000),
      createAiText('ans-1', '## 阶段汇报\n主任务已完成。', 10_000),
      createTimedToolSummary('3', 't-3', 11_000, 15_000),
      createAiText('sup-1', '补充：已清理临时文件。', 16_000),
    ];

    const groupedAfter = groupTurnSteps(bridgedAfter);
    expect(groupedAfter.map((item) => item.id)).toEqual([
      'u-1',
      'turn-steps-t-1',
      'tm-1',
      'tool-summary-2',
      'ans-1',
      'tool-summary-3',
      'sup-1',
    ]);
    expect(groupedAfter[1]).toMatchObject({
      type: 'turn_steps',
      turnKey: 't-1',
      startedAt: 2_000,
      completedAt: 5_000,
      durationMs: 3_000,
      isLastTurn: false,
      finalAnswerId: 'ans-1',
    });
    expect(groupedAfter[3]).toMatchObject({
      type: 'tool_summary',
      turnKey: 't-1',
      startedAt: 7_000,
      completedAt: 9_000,
      durationMs: 2_000,
      isLastTurn: false,
      finalAnswerId: 'ans-1',
    });
    expect(groupedAfter[5]).toMatchObject({
      type: 'tool_summary',
      turnKey: 't-3',
      startedAt: 11_000,
      completedAt: 15_000,
      durationMs: 4_000,
      isLastTurn: true,
      finalAnswerId: 'sup-1',
    });

    // Case C: substantive answer before teammateMessage, direct supplement after (same backend_turn_id, no second tool)
    const bridgedNoSecondTool: TurnGroupableItem[] = [
      createUserText('u-1', 'Report', 1_000),
      createTimedToolSummary('1', 't-1', 2_000, 4_000, 'turn-c'),
      { ...createAiText('ans-1', tableAnswerContent, 5_000), backend_turn_id: 'turn-c' },
      createAiText('tm-1', '@leader ok', 6_000, { teammateMessage: true }),
      { ...createAiText('sup-1', '已收到。', 7_000), backend_turn_id: 'turn-c' },
    ];
    expect(groupTurnSteps(bridgedNoSecondTool).map((item) => item.id)).toEqual([
      'u-1',
      'tool-summary-1',
      'ans-1',
      'tm-1',
      'sup-1',
    ]);
  });

  it('folds steps before a substantive answer even when trailing tools have no final text yet, and excludes substantive answers from collectTopLevelProgressTextIds', () => {
    const items: TurnGroupableItem[] = [
      createUserText('u-1', 'Deliver and send notice', 1_000),
      createTimedToolSummary('1', 't-1', 2_000, 4_000),
      createAiText('p-1', 'Checking before report...', 4_100),
      createAiText('ans-1', tableAnswerContent, 5_000),
      createAiText('p-2', 'Sending follow-up notice...', 6_000),
      createToolSummary('2', ['t-2'], 'in_progress', 7_000),
    ];

    const grouped = groupTurnSteps(items);
    expect(grouped.map((item) => item.id)).toEqual(['u-1', 'turn-steps-t-1', 'ans-1', 'p-2', 'tool-summary-2']);
    expect(grouped[1]).toMatchObject({
      type: 'turn_steps',
      turnKey: 't-1',
      isLastTurn: false,
      finalAnswerId: 'ans-1',
    });
    expect(grouped[4]).toMatchObject({
      type: 'tool_summary',
      turnKey: 't-2',
      isLastTurn: true,
      hasRunningSteps: true,
    });

    const progressIds = collectTopLevelProgressTextIds(grouped);
    expect(progressIds.has('p-2')).toBe(true);
    expect(progressIds.has('ans-1')).toBe(false);
  });
});

describe('turnSteps state machine (M5-003)', () => {
  beforeEach(() => {
    resetTurnStepsStateForTests();
  });

  it('evaluates expanded = isActiveRunningTurn || userToggled.get(turnKey) === true isolated by conversationId', () => {
    expect(resolveTurnStepExpanded({ conversationId: 'conv-a', turnKey: 'turn-1', isActiveRunningTurn: true })).toBe(
      true
    );
    expect(resolveTurnStepExpanded({ conversationId: 'conv-a', turnKey: 'turn-1', isActiveRunningTurn: false })).toBe(
      false
    );

    // User expands turn-1 in conv-a
    setTurnStepUserToggled('conv-a', 'turn-1', true);
    expect(resolveTurnStepExpanded({ conversationId: 'conv-a', turnKey: 'turn-1', isActiveRunningTurn: false })).toBe(
      true
    );

    // Same turnKey in conv-b remains collapsed
    expect(resolveTurnStepExpanded({ conversationId: 'conv-b', turnKey: 'turn-1', isActiveRunningTurn: false })).toBe(
      false
    );

    // Turn 2 starts and finishes in conv-a: turn-1 stays expanded, turn-2 collapses
    expect(resolveTurnStepExpanded({ conversationId: 'conv-a', turnKey: 'turn-2', isActiveRunningTurn: true })).toBe(
      true
    );
    expect(resolveTurnStepExpanded({ conversationId: 'conv-a', turnKey: 'turn-2', isActiveRunningTurn: false })).toBe(
      false
    );
    expect(resolveTurnStepExpanded({ conversationId: 'conv-a', turnKey: 'turn-1', isActiveRunningTurn: false })).toBe(
      true
    );

    // User collapses turn-1 manually
    setTurnStepUserToggled('conv-a', 'turn-1', false);
    expect(resolveTurnStepExpanded({ conversationId: 'conv-a', turnKey: 'turn-1', isActiveRunningTurn: false })).toBe(
      false
    );

    // Conversation deletion clears stored toggles
    setTurnStepUserToggled('conv-a', 'turn-1', true);
    clearConversationTurnStepsState('conv-a');
    expect(resolveTurnStepExpanded({ conversationId: 'conv-a', turnKey: 'turn-1', isActiveRunningTurn: false })).toBe(
      false
    );
  });
});
