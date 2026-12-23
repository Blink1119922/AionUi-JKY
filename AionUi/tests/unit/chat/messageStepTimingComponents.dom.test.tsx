/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React from 'react';
import { render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { IMessageToolCall, IMessageToolGroup } from '@/common/chat/chatLib';
import MessageTurnSteps from '@/renderer/pages/conversation/Messages/components/MessageTurnSteps';
import MessageToolCall from '@/renderer/pages/conversation/Messages/components/MessageToolCall';
import MessageToolGroup from '@/renderer/pages/conversation/Messages/components/MessageToolGroup';
import MessageFileChanges from '@/renderer/pages/conversation/Messages/MessageFileChanges';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: { defaultValue?: string; count?: number }) => {
      if (key === 'common.unit.second_short') return 's';
      if (key === 'common.unit.minute_short') return 'm';
      if (key === 'messages.fileChangesCount') return `Changed ${options?.count ?? 0} files`;
      return options?.defaultValue ?? key;
    },
  }),
}));

vi.mock('@/renderer/hooks/file/usePreviewLauncher', () => ({
  usePreviewLauncher: () => ({ launchPreview: vi.fn() }),
}));

vi.mock('@/renderer/hooks/file/useDiffPreviewHandlers', () => ({
  useDiffPreviewHandlers: () => ({ handleFileClick: vi.fn(), handleDiffClick: vi.fn() }),
}));

vi.mock('@/renderer/components/base/ButlerDiagnoseButton', () => ({ default: () => null }));
vi.mock('@/renderer/components/base/FeedbackButton', () => ({ default: () => null }));
vi.mock('@renderer/components/chat/CollapsibleContent', () => ({
  default: ({ children }: { children?: React.ReactNode }) => <div>{children}</div>,
}));
vi.mock('@renderer/components/Markdown', () => ({
  default: ({ children }: { children?: React.ReactNode }) => <div>{children}</div>,
}));
vi.mock('@renderer/components/media/LocalImageView', () => ({ default: () => null }));

const localMs = (h: number, m: number, s: number) => new Date(2026, 11, 22, h, m, s, 0).getTime();

describe('Step timing across MessageTurnSteps, MessageToolCall, MessageToolGroup, and MessageFileChanges (029)', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(localMs(23, 0, 0));
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
  });

  it('renders turn time range and total duration on MessageTurnSteps header', () => {
    const start = localMs(22, 18, 1);
    render(
      <MessageTurnSteps
        stepCount={3}
        expanded={false}
        isRunning={false}
        startedAt={start}
        completedAt={start + 7_000}
        durationMs={7_000}
        onToggle={() => {}}
      >
        <div>step body</div>
      </MessageTurnSteps>
    );

    expect(screen.getByTestId('turn-steps-timing')).toHaveTextContent('22:18:01 – 22:18:08 · 7s');
  });

  it('renders permanent timing on MessageToolCall (both standard and Edit/replace preview)', () => {
    const start = localMs(22, 18, 1);
    const stdTool: IMessageToolCall = {
      id: 'tc-std',
      conversation_id: 'c1',
      type: 'tool_call',
      created_at: start,
      content: {
        call_id: 'c-std',
        name: 'Grep',
        args: { pattern: 'foo' },
        status: 'completed',
        started_at: start,
        completed_at: start + 2_000,
      },
    };
    const { rerender } = render(<MessageToolCall message={stdTool} />);
    expect(screen.getByTestId('tool-call-timing')).toHaveTextContent('22:18:01 · 2s');

    const editTool: IMessageToolCall = {
      id: 'tc-edit',
      conversation_id: 'c1',
      type: 'tool_call',
      created_at: start,
      content: {
        call_id: 'c-edit',
        name: 'Edit',
        args: { file_path: 'src/a.ts', old_string: 'a', new_string: 'b' },
        status: 'completed',
        started_at: start,
        completed_at: start + 500,
      },
    };
    rerender(<MessageToolCall message={editTool} />);
    expect(screen.getByTestId('tool-call-timing')).toHaveTextContent('22:18:01 · <1s');
  });

  it('renders per-entry timing on MessageToolGroup items and aggregated timing on WriteFile MessageFileChanges', () => {
    const start = localMs(22, 18, 1);
    const group: IMessageToolGroup = {
      id: 'tg-mix',
      conversation_id: 'c1',
      type: 'tool_group',
      created_at: start,
      content: [
        {
          call_id: 'entry-1',
          name: 'Shell',
          description: 'echo hi',
          render_output_as_markdown: false,
          status: 'Success',
          started_at: start,
          completed_at: start + 4_000,
        },
        {
          call_id: 'entry-2',
          name: 'WriteFile',
          description: 'write a.ts',
          render_output_as_markdown: false,
          status: 'Success',
          started_at: start + 5_000,
          completed_at: start + 8_000,
          result_display: {
            file_name: 'a.ts',
            file_diff: '--- a/a.ts\n+++ b/a.ts\n@@ -1 +1 @@\n-old\n+new\n',
          },
        },
        {
          call_id: 'entry-3',
          name: 'WriteFile',
          description: 'write b.ts',
          render_output_as_markdown: false,
          status: 'Success',
          started_at: start + 6_000,
          completed_at: start + 11_000,
          result_display: {
            file_name: 'b.ts',
            file_diff: '--- a/b.ts\n+++ b/b.ts\n@@ -1 +1 @@\n-x\n+y\n',
          },
        },
      ],
    };

    render(<MessageToolGroup message={group} />);
    expect(screen.getByTestId('tool-group-item-timing-entry-1')).toHaveTextContent('22:18:01 · 4s');
    // Aggregated WriteFile span: 22:18:06 -> 22:18:12 = 6s
    expect(screen.getByTestId('file-changes-timing')).toHaveTextContent('22:18:06 · 6s');
  });

  it('renders MessageFileChanges timing without 0s on legacy history', () => {
    const start = localMs(22, 18, 1);
    render(
      <MessageFileChanges
        diffsChanges={[
          { file_name: 'demo.ts', fullPath: '/workspace/demo.ts', insertions: 2, deletions: 1, diff: '+a\n-b' },
        ]}
        startedAt={start}
      />
    );
    const badge = screen.getByTestId('file-changes-timing');
    expect(badge).toHaveTextContent(/^22:18:01$/);
    expect(badge.textContent).not.toContain('0s');
  });
});
