/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type { IMessageAcpToolCall, IMessageToolCall, IMessageToolGroup } from '@/common/chat/chatLib';
import { normalizeAcpToolCall, normalizeToolCall, normalizeToolGroup } from '@/common/chat/normalizeToolCall';
import { describe, expect, it } from 'vitest';

describe('normalizeAcpToolCall', () => {
  it('preserves generated image paths for grouped tool summaries', () => {
    const message: IMessageAcpToolCall = {
      id: 'ig_test_image',
      conversation_id: 'conv-1',
      type: 'acp_tool_call',
      content: {
        sessionId: 'sess-1',
        update: {
          sessionUpdate: 'tool_call_update',
          tool_call_id: 'ig_test_image',
          status: 'completed',
          title: 'Image generation',
          kind: 'execute',
          raw_output: {
            image: {
              path: '/Users/test/.codex/generated_images/session/ig_test_image.png',
            },
          },
          content: [
            {
              type: 'content',
              content: {
                type: 'text',
                text: 'Revised prompt: 一张小猫照片',
              },
            },
          ],
        },
      },
    };

    const normalized = normalizeAcpToolCall(message);

    expect((normalized as { imagePath?: string } | undefined)?.imagePath).toBe(
      '/Users/test/.codex/generated_images/session/ig_test_image.png'
    );
  });

  it('exposes startedAt, completedAt, and durationMs for tool_call, acp_tool_call, and tool_group without fabricating 0ms', () => {
    const toolCall: IMessageToolCall = {
      id: 'tc-1',
      conversation_id: 'conv-1',
      type: 'tool_call',
      created_at: 10_000,
      content: {
        call_id: 'call-1',
        name: 'ReadFile',
        args: { path: 'a.ts' },
        status: 'completed',
        started_at: 10_200,
        completed_at: 13_700,
      },
    };
    expect(normalizeToolCall(toolCall)).toMatchObject({
      key: 'call-1',
      startedAt: 10_200,
      completedAt: 13_700,
      durationMs: 3_500,
    });

    const legacyToolCall: IMessageToolCall = {
      id: 'tc-legacy',
      conversation_id: 'conv-1',
      type: 'tool_call',
      created_at: 10_000,
      content: {
        call_id: 'call-legacy',
        name: 'ReadFile',
        args: {},
        status: 'completed',
      },
    };
    const normalizedLegacy = normalizeToolCall(legacyToolCall);
    expect(normalizedLegacy?.startedAt).toBe(10_000);
    expect(normalizedLegacy?.completedAt).toBeUndefined();
    expect(normalizedLegacy?.durationMs).toBeUndefined();

    const acpCall: IMessageAcpToolCall = {
      id: 'acp-1',
      conversation_id: 'conv-1',
      type: 'acp_tool_call',
      created_at: 20_000,
      content: {
        session_id: 'sess-1',
        update: {
          sessionUpdate: 'tool_call_update',
          tool_call_id: 'acp-call-1',
          status: 'completed',
          title: 'Run tests',
          kind: 'execute',
          started_at: 20_100,
          completed_at: 20_600,
        },
      },
    };
    expect(normalizeAcpToolCall(acpCall)).toMatchObject({
      key: 'acp-call-1',
      startedAt: 20_100,
      completedAt: 20_600,
      durationMs: 500,
    });

    const groupMsg: IMessageToolGroup = {
      id: 'tg-1',
      conversation_id: 'conv-1',
      type: 'tool_group',
      created_at: 30_000,
      content: [
        {
          call_id: 'g-1',
          name: 'Shell',
          description: 'ls',
          render_output_as_markdown: false,
          status: 'Success',
          started_at: 30_000,
          completed_at: 34_200,
        },
        {
          call_id: 'g-2',
          name: 'Shell',
          description: 'pwd',
          render_output_as_markdown: false,
          status: 'Executing',
          started_at: 34_500,
        },
      ],
    };
    const normalizedGroup = normalizeToolGroup(groupMsg);
    expect(normalizedGroup[0]).toMatchObject({
      key: 'g-1',
      startedAt: 30_000,
      completedAt: 34_200,
      durationMs: 4_200,
    });
    expect(normalizedGroup[1]?.startedAt).toBe(34_500);
    expect(normalizedGroup[1]?.completedAt).toBeUndefined();
    expect(normalizedGroup[1]?.durationMs).toBeUndefined();
  });
});
