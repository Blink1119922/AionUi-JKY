/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React from 'react';
import { render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { IMessageThinking } from '@/common/chat/chatLib';
import MessageThinking from '@/renderer/pages/conversation/Messages/components/MessageThinking';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (_key: string, options?: { defaultValue?: string }) => options?.defaultValue ?? _key,
  }),
}));

function createThinkingMessage(createdAt: number): IMessageThinking {
  return {
    id: 'thinking-1',
    type: 'thinking',
    msg_id: 'msg-1',
    conversation_id: 'conversation-1',
    position: 'left',
    created_at: createdAt,
    content: {
      content: 'analyzing',
      status: 'thinking',
    },
  };
}

describe('MessageThinking', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('preserves elapsed time when the component remounts for an active thinking message', () => {
    vi.setSystemTime(new Date('2026-05-26T09:00:10.000Z'));
    const createdAt = Date.now() - 5_000;

    const { unmount } = render(<MessageThinking message={createThinkingMessage(createdAt)} />);

    expect(screen.getByText('Thinking... · 5s')).toBeInTheDocument();

    unmount();

    vi.setSystemTime(new Date('2026-05-26T09:00:12.000Z'));
    render(<MessageThinking message={createThinkingMessage(createdAt)} />);

    expect(screen.getByText('Thinking... · 7s')).toBeInTheDocument();
  });

  it('displays permanent second-level start timestamp, <1s for fast done thinking, and never fabricates 0s on legacy history (029)', () => {
    const start = new Date(2026, 11, 22, 22, 18, 1, 0).getTime();
    vi.setSystemTime(new Date(2026, 11, 22, 22, 25, 0, 0));

    const fastDone: IMessageThinking = {
      id: 'thinking-fast',
      type: 'thinking',
      msg_id: 'msg-fast',
      conversation_id: 'conversation-1',
      position: 'left',
      created_at: start,
      content: {
        content: 'quick check',
        status: 'done',
        duration: 350,
        completed_at: start + 350,
      },
    };
    const { rerender } = render(<MessageThinking message={fastDone} />);
    expect(screen.getByText('Thought complete · <1s')).toBeInTheDocument();
    expect(screen.getByTestId('thinking-timestamp')).toHaveTextContent('22:18:01');

    // Legacy done thinking missing duration/duration_ms/completed_at must NOT show 0s
    const legacyDone: IMessageThinking = {
      id: 'thinking-legacy',
      type: 'thinking',
      msg_id: 'msg-legacy',
      conversation_id: 'conversation-1',
      position: 'left',
      created_at: start,
      content: {
        content: 'old thought',
        status: 'done',
      },
    };
    rerender(<MessageThinking message={legacyDone} />);
    expect(screen.getByText('Thought complete')).toBeInTheDocument();
    expect(screen.queryByText(/0s/)).not.toBeInTheDocument();
    expect(screen.getByTestId('thinking-timestamp')).toHaveTextContent('22:18:01');
  });
});
