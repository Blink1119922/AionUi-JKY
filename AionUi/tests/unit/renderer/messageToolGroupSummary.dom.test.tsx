import React from 'react';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { ipcBridge } from '@/common';
import type { TMessage } from '@/common/chat/chatLib';
import type { ToolMessage } from '@/common/chat/normalizeToolCall';
import MessageToolGroupSummary from '@/renderer/pages/conversation/Messages/components/MessageToolGroupSummary';

vi.mock('@/common', () => ({
  ipcBridge: {
    database: {
      getConversationMessage: {
        invoke: vi.fn(),
      },
    },
  },
}));

describe('MessageToolGroupSummary', () => {
  it('loads full tool content when expanding a compact history item', async () => {
    const invoke = vi.mocked(ipcBridge.database.getConversationMessage.invoke);
    invoke.mockResolvedValue({
      id: 'message-1',
      conversation_id: 'conversation-1',
      type: 'acp_tool_call',
      content: {
        update: {
          session_update: 'tool_call',
          tool_call_id: 'tool-1',
          status: 'completed',
          title: 'rg',
          kind: 'search',
          raw_input: { pattern: 'needle', path: '.' },
          content: [{ type: 'content', content: { type: 'text', text: 'full output' } }],
        },
      },
    } as unknown as TMessage);

    render(
      <MessageToolGroupSummary
        messages={[
          {
            id: 'message-1',
            conversation_id: 'conversation-1',
            type: 'acp_tool_call',
            content: {
              _compact: {
                truncated: true,
                original_size: 90000,
                preview_chars: 4096,
              },
              update: {
                session_update: 'tool_call',
                tool_call_id: 'tool-1',
                status: 'completed',
                title: 'rg',
                kind: 'search',
                raw_input: { pattern: 'needle', path: '.' },
                content: [{ type: 'content', content: { type: 'text', text: 'preview' } }],
              },
            },
          } as unknown as ToolMessage,
        ]}
      />
    );

    fireEvent.click(screen.getByText('View Steps · 1'));
    fireEvent.click(screen.getByText('rg'));

    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith({
        conversation_id: 'conversation-1',
        message_id: 'message-1',
      });
    });
    expect(await screen.findByText('full output')).toBeInTheDocument();
  });

  it('auto-collapses after running tools complete and supports controlled expanded/onToggle props', () => {
    const createToolMsg = (status: 'in_progress' | 'completed'): ToolMessage =>
      ({
        id: 'message-run-1',
        conversation_id: 'conversation-1',
        type: 'acp_tool_call',
        content: {
          update: {
            session_update: 'tool_call',
            tool_call_id: 'tool-run-1',
            status,
            title: 'search_files',
            kind: 'search',
          },
        },
      }) as unknown as ToolMessage;

    const { rerender } = render(<MessageToolGroupSummary messages={[createToolMsg('in_progress')]} />);
    expect(screen.getByText('search_files')).toBeInTheDocument();

    // Once the tool completes without manual user expansion, the body auto-collapses
    rerender(<MessageToolGroupSummary messages={[createToolMsg('completed')]} />);
    expect(screen.queryByText('search_files')).not.toBeInTheDocument();

    // User manually expands it
    fireEvent.click(screen.getByText('View Steps · 1'));
    expect(screen.getByText('search_files')).toBeInTheDocument();

    // Controlled mode honors expanded and delegates header clicks to onToggle
    const onToggle = vi.fn();
    rerender(<MessageToolGroupSummary messages={[createToolMsg('completed')]} expanded={false} onToggle={onToggle} />);
    expect(screen.queryByText('search_files')).not.toBeInTheDocument();

    fireEvent.click(screen.getByText('View Steps · 1'));
    expect(onToggle).toHaveBeenCalledTimes(1);
    expect(screen.queryByText('search_files')).not.toBeInTheDocument();

    rerender(<MessageToolGroupSummary messages={[createToolMsg('completed')]} expanded={true} onToggle={onToggle} />);
    expect(screen.getByText('search_files')).toBeInTheDocument();
  });
});
