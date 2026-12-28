/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React, { type PropsWithChildren, useState } from 'react';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { IMessageText, TMessage } from '@/common/chat/chatLib';
import {
  MessageListLoadingProvider,
  MessageListProvider,
  MessagePaginationProvider,
  useMessageLstCache,
} from '@/renderer/pages/conversation/Messages/hooks';
import MessageList from '@/renderer/pages/conversation/Messages/MessageList';
import SendBox from '@/renderer/components/chat/SendBox';
import { dispatchChatMessageJump } from '@/renderer/utils/chat/chatMinimapEvents';

const CONVERSATION_ID = 'conv-far-jump-1';
const OTHER_CONVERSATION_ID = 'conv-far-jump-2';

const mocks = vi.hoisted(() => ({
  activeConversationId: 'conv-far-jump-1',
  getConversationMessages: vi.fn(),
  getConversationTurns: vi.fn(),
  copyText: vi.fn(),
  scrollToBottom: vi.fn(),
  scrollElementIntoView: vi.fn(),
  hideScrollButton: vi.fn(),
  messageSuccess: vi.fn(),
  messageWarning: vi.fn(),
  messageError: vi.fn(),
}));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: { defaultValue?: string }) => options?.defaultValue ?? key,
    i18n: { language: 'en-US' },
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
    Message: {
      ...actual.Message,
      useMessage: () => [
        {
          success: (...args: unknown[]) => mocks.messageSuccess(...args),
          warning: (...args: unknown[]) => mocks.messageWarning(...args),
          error: (...args: unknown[]) => mocks.messageError(...args),
        },
        null,
      ],
      success: (...args: unknown[]) => mocks.messageSuccess(...args),
      warning: (...args: unknown[]) => mocks.messageWarning(...args),
      error: (...args: unknown[]) => mocks.messageError(...args),
    },
    Spin: () => <span>spin</span>,
  };
});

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
      getConversationMessages: { invoke: (...args: unknown[]) => mocks.getConversationMessages(...args) },
      getConversationTurns: { invoke: (...args: unknown[]) => mocks.getConversationTurns(...args) },
    },
    fs: {
      listAvailableSkills: { invoke: vi.fn().mockResolvedValue([]) },
      listWorkspaceFiles: { invoke: vi.fn().mockResolvedValue([]) },
    },
  },
}));

vi.mock('@/renderer/utils/ui/clipboard', () => ({
  copyText: (...args: unknown[]) => mocks.copyText(...args),
}));

vi.mock('@/renderer/hooks/context/ConversationContext', () => ({
  useConversationContextSafe: () => ({ conversation_id: mocks.activeConversationId, type: 'acp' }),
}));

vi.mock('@/renderer/hooks/context/LayoutContext', () => ({
  useLayoutContext: () => ({ isMobile: false }),
}));

vi.mock('@/renderer/hooks/chat/useInputFocusRing', () => ({
  useInputFocusRing: () => ({
    activeBorderColor: 'var(--color-primary-6)',
    inactiveBorderColor: 'var(--color-border-2)',
    activeShadow: 'none',
  }),
}));

vi.mock('@/renderer/pages/conversation/Preview', () => ({
  usePreviewContext: () => ({
    setSendBoxHandler: vi.fn(),
    domSnippets: [],
    removeDomSnippet: vi.fn(),
    clearDomSnippets: vi.fn(),
  }),
}));

vi.mock('@/renderer/hooks/file/useConversationExport', () => ({
  useConversationExport: () => ({
    isOpen: false,
    step: 'closed',
    filename: '',
    pathPreview: '',
    menuItems: [],
    activeIndex: 0,
    loading: false,
    openExportFlow: vi.fn(),
    closeExportFlow: vi.fn(),
    handleKeyDown: vi.fn(() => false),
    onSelectMenuItem: vi.fn(),
    setActiveIndex: vi.fn(),
    setFilename: vi.fn(),
    submitFilename: vi.fn(),
  }),
}));

vi.mock('@/renderer/components/chat/BtwOverlay/useBtwCommand', () => ({
  useBtwCommand: () => ({
    answer: '',
    question: '',
    isLoading: false,
    isOpen: false,
    ask: vi.fn(),
    dismiss: vi.fn(),
  }),
}));

vi.mock('@/renderer/hooks/file/useDragUpload', () => ({
  useDragUpload: () => ({ isFileDragging: false, dragHandlers: {} }),
}));

vi.mock('@/renderer/hooks/file/usePasteService', () => ({
  usePasteService: () => ({ onPaste: vi.fn(), onFocus: vi.fn() }),
}));

vi.mock('@/renderer/hooks/file/useUploadState', () => ({
  useUploadState: () => ({ isUploading: false, activeCount: 0, overallPercent: 0 }),
  useActiveUploads: () => [],
}));

vi.mock('@/renderer/hooks/file/useAbortUploadsOnConversationChange', () => ({
  useAbortUploadsOnConversationChange: vi.fn(),
}));

vi.mock('@/renderer/hooks/system/useLiveTranscriptInsertion', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/renderer/hooks/system/useLiveTranscriptInsertion')>();
  return {
    ...actual,
    useLiveTranscriptInsertion: () => ({ handleLiveTranscript: vi.fn() }),
  };
});

vi.mock('@/renderer/pages/team/hooks/TeamPermissionContext', () => ({
  useTeamPermission: () => undefined,
}));

vi.mock('@/renderer/pages/conversation/runtime/useConversationRuntimeView', () => ({
  useConversationRuntimeView: () => ({ isProcessing: false }),
}));

vi.mock('@/renderer/pages/conversation/Messages/artifacts', () => ({
  useConversationArtifacts: () => [],
}));

vi.mock('@/renderer/pages/conversation/Messages/anchorRail', () => ({
  MessageAnchorRail: () => null,
}));

vi.mock('@/renderer/pages/conversation/Messages/components/SelectionReplyButton', () => ({
  default: () => null,
}));

vi.mock('@/renderer/pages/conversation/Messages/useAutoScroll', () => ({
  useAutoScroll: () => ({
    handleScrollerRef: () => {},
    handleContentRef: () => {},
    handleScroll: () => {},
    handleWheel: () => {},
    handlePointerDown: () => {},
    showScrollButton: false,
    scrollToBottom: (...args: unknown[]) => mocks.scrollToBottom(...args),
    scrollElementIntoView: (...args: unknown[]) => mocks.scrollElementIntoView(...args),
    hideScrollButton: (...args: unknown[]) => mocks.hideScrollButton(...args),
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

vi.mock('@icon-park/react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@icon-park/react')>();
  return {
    ...actual,
    Down: () => <span>down</span>,
  };
});

const makeText = (id: string, position: 'left' | 'right', content: string, createdAt: number): TMessage =>
  ({
    id,
    msg_id: id,
    conversation_id: CONVERSATION_ID,
    type: 'text',
    position,
    status: 'finish',
    hidden: false,
    created_at: createdAt,
    content: { content },
  }) as unknown as TMessage;

const makeToolCall = (id: string, createdAt: number): TMessage =>
  ({
    id,
    msg_id: id,
    conversation_id: CONVERSATION_ID,
    type: 'tool_call',
    position: 'left',
    status: 'finish',
    hidden: false,
    created_at: createdAt,
    content: { callId: id, name: 'read_file', args: {}, status: 'success' },
  }) as unknown as TMessage;

const makeFiftyToolFrames = (): TMessage[] =>
  Array.from({ length: 50 }, (_, index) => makeToolCall(`tool-${index + 1}`, 7000 + index));

const OLD_WINDOW_MESSAGES: TMessage[] = [
  makeText('u-2', 'right', 'old question 2', 200),
  makeText('a-2', 'left', 'old assistant reply 2', 201),
];

const LATEST_WINDOW_MESSAGES: TMessage[] = [
  makeText('u-60', 'right', 'latest question 60', 6000),
  makeText('a-60', 'left', 'latest assistant reply 60', 6001),
];

const ChatSurfaceHarness: React.FC<{ conversationId?: string }> = ({ conversationId = CONVERSATION_ID }) => {
  useMessageLstCache(conversationId);
  const [value, setValue] = useState('');
  return (
    <>
      <MessageList />
      <SendBox value={value} onChange={setValue} onSend={vi.fn(async () => {})} loading={false} />
    </>
  );
};

const buildChatSurface = (conversationId = CONVERSATION_ID) => (
  <MessageListLoadingProvider value={false}>
    <MessagePaginationProvider
      value={{ hasMoreBefore: false, hasMoreAfter: false, isLoadingBefore: false, isLoadingAnchor: false }}
    >
      <MessageListProvider value={[]}>
        <ChatSurfaceHarness conversationId={conversationId} />
      </MessageListProvider>
    </MessagePaginationProvider>
  </MessageListLoadingProvider>
);

const renderChatSurface = (conversationId = CONVERSATION_ID) => render(buildChatSurface(conversationId));

const jumpToOldWindow = async () => {
  act(() => {
    dispatchChatMessageJump({
      conversation_id: CONVERSATION_ID,
      messageId: 'u-2',
      align: 'start',
      behavior: 'smooth',
    });
  });

  await waitFor(() => expect(screen.getByTestId('msg-a-2')).toBeInTheDocument());
  expect(screen.getByTestId('message-list-scroll-to-bottom')).toBeInTheDocument();
};

const triggerSlashCopy = () => {
  const input = screen.getByRole('textbox');
  fireEvent.change(input, { target: { value: '/copy' } });
  fireEvent.keyDown(input, { key: 'Enter' });
};

const flushMicrotasks = async () => {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
  });
};

describe('far-jump to old window -> /copy latest reply & scroll-to-bottom recovery', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.activeConversationId = CONVERSATION_ID;
    mocks.copyText.mockResolvedValue(undefined);
    mocks.getConversationTurns.mockResolvedValue({ items: [], total: 0 });
    mocks.getConversationMessages.mockImplementation((params: { anchor_message_id?: string }) => {
      if (params.anchor_message_id === 'u-2') {
        return Promise.resolve({
          items: OLD_WINDOW_MESSAGES,
          oldest_cursor: 'u-2',
          newest_cursor: 'a-2',
          has_more_before: true,
          has_more_after: true,
        });
      }
      return Promise.resolve({
        items: LATEST_WINDOW_MESSAGES,
        oldest_cursor: 'u-60',
        newest_cursor: 'a-60',
        has_more_before: true,
        has_more_after: false,
      });
    });
  });

  it('copies the true latest reply while detached on an old window and restores the latest page cleanly on scroll-to-bottom without accumulating old pages', async () => {
    const rafSpy = vi.spyOn(window, 'requestAnimationFrame').mockImplementation((cb) => {
      cb(0);
      return 1;
    });

    try {
      renderChatSurface();

      // 1. Initial hydration loads the latest page (turn 60), no scroll button yet.
      await waitFor(() => expect(screen.getByTestId('msg-a-60')).toBeInTheDocument());
      expect(screen.queryByTestId('message-list-scroll-to-bottom')).toBeNull();
      expect(mocks.getConversationMessages).toHaveBeenCalledTimes(1);

      // 2. Far-jump to turn 2 (outside the latest window, no in-flight messages).
      act(() => {
        dispatchChatMessageJump({
          conversation_id: CONVERSATION_ID,
          messageId: 'u-2',
          align: 'start',
          behavior: 'smooth',
        });
      });

      await waitFor(() => expect(screen.getByTestId('msg-a-2')).toBeInTheDocument());
      expect(screen.queryByTestId('msg-a-60')).toBeNull();
      expect(screen.getByTestId('message-list-scroll-to-bottom')).toBeInTheDocument();
      expect(mocks.getConversationMessages).toHaveBeenCalledTimes(2);

      // 3. Execute `/copy` while viewing the old anchor window (hasMoreAfter === true):
      // must fetch the latest page on demand and copy "latest assistant reply 60" (NOT "old assistant reply 2"),
      // without accumulating the latest page into the currently viewed old window.
      const input = screen.getByRole('textbox');
      fireEvent.change(input, { target: { value: '/copy' } });
      fireEvent.keyDown(input, { key: 'Enter' });

      await waitFor(() => expect(mocks.copyText).toHaveBeenCalledWith('latest assistant reply 60'));
      expect(mocks.copyText).toHaveBeenCalledTimes(1);
      expect(mocks.getConversationMessages).toHaveBeenCalledTimes(3);
      // Old window remains displayed and un-accumulated while user has not returned to bottom.
      expect(screen.getByTestId('msg-a-2')).toBeInTheDocument();
      expect(screen.queryByTestId('msg-a-60')).toBeNull();

      // 4. Click "Scroll to bottom": reloads latest page cleanly, drops the old hydrated window
      // (no old-page accumulation), hides the scroll button, and scrolls to bottom.
      fireEvent.click(screen.getByTestId('message-list-scroll-to-bottom'));

      await waitFor(() => expect(screen.getByTestId('msg-a-60')).toBeInTheDocument());
      expect(screen.queryByTestId('msg-a-2')).toBeNull();
      expect(screen.queryByTestId('message-list-scroll-to-bottom')).toBeNull();
      expect(mocks.scrollToBottom).toHaveBeenCalledWith('smooth');
      expect(mocks.getConversationMessages).toHaveBeenCalledTimes(4);

      // 5. Running `/copy` again after returning to the latest page uses memory directly (0 extra fetch).
      mocks.copyText.mockClear();
      fireEvent.change(input, { target: { value: '/copy' } });
      fireEvent.keyDown(input, { key: 'Enter' });

      await waitFor(() => expect(mocks.copyText).toHaveBeenCalledWith('latest assistant reply 60'));
      expect(mocks.getConversationMessages).toHaveBeenCalledTimes(4);
    } finally {
      rafSpy.mockRestore();
    }
  });

  it('scans past a 50-tool-frame latest page on old window /copy, returns the true latest reply, and stops before fetching older pages', async () => {
    const fiftyToolFrames = makeFiftyToolFrames();
    mocks.getConversationMessages.mockImplementation((params: { anchor_message_id?: string; before?: string }) => {
      if (params.anchor_message_id === 'u-2') {
        return Promise.resolve({
          items: OLD_WINDOW_MESSAGES,
          oldest_cursor: 'u-2',
          newest_cursor: 'a-2',
          has_more_before: true,
          has_more_after: true,
        });
      }
      if (params.before === 'tool-1') {
        return Promise.resolve({
          items: [
            makeText('a-58', 'left', 'earlier reply 58', 5800),
            makeText('a-59', 'left', 'true latest reply before tool burst', 5900),
            makeToolCall('tool-pre-1', 5950),
          ],
          oldest_cursor: 'a-58',
          newest_cursor: 'tool-pre-1',
          has_more_before: true,
          has_more_after: true,
        });
      }
      if (params.before === 'a-58') {
        return Promise.resolve({
          items: [makeText('a-10', 'left', 'should never fetch page 3', 1000)],
          oldest_cursor: 'a-10',
          newest_cursor: 'a-10',
          has_more_before: false,
          has_more_after: true,
        });
      }
      return Promise.resolve({
        items: fiftyToolFrames,
        oldest_cursor: 'tool-1',
        newest_cursor: 'tool-50',
        has_more_before: true,
        has_more_after: false,
      });
    });

    const rafSpy = vi.spyOn(window, 'requestAnimationFrame').mockImplementation((cb) => {
      cb(0);
      return 1;
    });

    try {
      renderChatSurface();
      await waitFor(() => expect(mocks.getConversationMessages).toHaveBeenCalledTimes(1));

      await jumpToOldWindow();
      mocks.getConversationMessages.mockClear();

      triggerSlashCopy();

      await waitFor(() => expect(mocks.copyText).toHaveBeenCalledWith('true latest reply before tool burst'));
      expect(mocks.copyText).toHaveBeenCalledTimes(1);
      expect(mocks.messageSuccess).toHaveBeenCalledWith('messages.copySuccess');
      // Only latest page + page before `tool-1` were fetched; page before `a-58` was never requested.
      expect(mocks.getConversationMessages).toHaveBeenCalledTimes(2);
      expect(mocks.getConversationMessages).toHaveBeenNthCalledWith(1, {
        conversation_id: CONVERSATION_ID,
        limit: 50,
        content_mode: 'compact',
      });
      expect(mocks.getConversationMessages).toHaveBeenNthCalledWith(2, {
        conversation_id: CONVERSATION_ID,
        limit: 50,
        before: 'tool-1',
        content_mode: 'compact',
      });
      // Old anchor window remains visible and un-accumulated.
      expect(screen.getByTestId('msg-a-2')).toBeInTheDocument();
    } finally {
      rafSpy.mockRestore();
    }
  });

  it('warns empty and never falls back to the old window when all history pages contain no copyable assistant reply', async () => {
    const fiftyToolFrames = makeFiftyToolFrames();
    mocks.getConversationMessages.mockImplementation((params: { anchor_message_id?: string; before?: string }) => {
      if (params.anchor_message_id === 'u-2') {
        return Promise.resolve({
          items: OLD_WINDOW_MESSAGES,
          oldest_cursor: 'u-2',
          newest_cursor: 'a-2',
          has_more_before: true,
          has_more_after: true,
        });
      }
      if (params.before === 'tool-1') {
        return Promise.resolve({
          items: [makeText('u-1', 'right', 'only user text', 100)],
          oldest_cursor: 'u-1',
          newest_cursor: 'u-1',
          has_more_before: false,
          has_more_after: true,
        });
      }
      return Promise.resolve({
        items: fiftyToolFrames,
        oldest_cursor: 'tool-1',
        newest_cursor: 'tool-50',
        has_more_before: true,
        has_more_after: false,
      });
    });

    const rafSpy = vi.spyOn(window, 'requestAnimationFrame').mockImplementation((cb) => {
      cb(0);
      return 1;
    });

    try {
      renderChatSurface();
      await waitFor(() => expect(mocks.getConversationMessages).toHaveBeenCalledTimes(1));

      await jumpToOldWindow();
      mocks.getConversationMessages.mockClear();

      triggerSlashCopy();

      await waitFor(() => expect(mocks.messageWarning).toHaveBeenCalledWith('messages.copyLastOutput.empty'));
      expect(mocks.copyText).not.toHaveBeenCalled();
      expect(mocks.messageError).not.toHaveBeenCalled();
      expect(mocks.getConversationMessages).toHaveBeenCalledTimes(2);
    } finally {
      rafSpy.mockRestore();
    }
  });

  it('shows copyFailed and never falls back to the old window when backward pagination hits a cursor stall', async () => {
    const fiftyToolFrames = makeFiftyToolFrames();
    mocks.getConversationMessages.mockImplementation((params: { anchor_message_id?: string; before?: string }) => {
      if (params.anchor_message_id === 'u-2') {
        return Promise.resolve({
          items: OLD_WINDOW_MESSAGES,
          oldest_cursor: 'u-2',
          newest_cursor: 'a-2',
          has_more_before: true,
          has_more_after: true,
        });
      }
      if (params.before === 'cursor-stall') {
        return Promise.resolve({
          items: [makeToolCall('tool-dup', 6900)],
          oldest_cursor: 'cursor-stall',
          newest_cursor: 'cursor-stall',
          has_more_before: true,
          has_more_after: true,
        });
      }
      return Promise.resolve({
        items: fiftyToolFrames,
        oldest_cursor: 'cursor-stall',
        newest_cursor: 'tool-50',
        has_more_before: true,
        has_more_after: false,
      });
    });

    const rafSpy = vi.spyOn(window, 'requestAnimationFrame').mockImplementation((cb) => {
      cb(0);
      return 1;
    });

    try {
      renderChatSurface();
      await waitFor(() => expect(mocks.getConversationMessages).toHaveBeenCalledTimes(1));

      await jumpToOldWindow();
      mocks.getConversationMessages.mockClear();

      triggerSlashCopy();

      await waitFor(() => expect(mocks.messageError).toHaveBeenCalledWith('messages.copyFailed'));
      expect(mocks.copyText).not.toHaveBeenCalled();
      expect(mocks.messageWarning).not.toHaveBeenCalled();
      expect(mocks.getConversationMessages).toHaveBeenCalledTimes(2);
    } finally {
      rafSpy.mockRestore();
    }
  });

  it('aborts in-flight /copy pagination on conversation switch, unmount, and re-triggered /copy', async () => {
    const fiftyToolFrames = makeFiftyToolFrames();
    let resolveDeferredPage: ((value: unknown) => void) | null = null;
    let copyPhase: 'switch' | 'unmount' | 'retrigger' = 'switch';
    let retriggerCallCount = 0;

    mocks.getConversationMessages.mockImplementation(
      (params: { conversation_id?: string; anchor_message_id?: string; before?: string }) => {
        if (params.conversation_id === OTHER_CONVERSATION_ID) {
          return Promise.resolve({
            items: [makeText('other-1', 'left', 'other conversation reply', 9000)],
            oldest_cursor: 'other-1',
            newest_cursor: 'other-1',
            has_more_before: false,
            has_more_after: false,
          });
        }
        if (params.anchor_message_id === 'u-2') {
          return Promise.resolve({
            items: OLD_WINDOW_MESSAGES,
            oldest_cursor: 'u-2',
            newest_cursor: 'a-2',
            has_more_before: true,
            has_more_after: true,
          });
        }
        if (copyPhase === 'retrigger') {
          retriggerCallCount += 1;
          if (retriggerCallCount === 1) {
            return new Promise((resolve) => {
              resolveDeferredPage = resolve;
            });
          }
          return Promise.resolve({
            items: [makeText('a-retrigger', 'left', 'fresh reply from second copy', 8000)],
            oldest_cursor: 'a-retrigger',
            newest_cursor: 'a-retrigger',
            has_more_before: false,
            has_more_after: false,
          });
        }
        if (params.before === 'tool-1') {
          return new Promise((resolve) => {
            resolveDeferredPage = resolve;
          });
        }
        return Promise.resolve({
          items: fiftyToolFrames,
          oldest_cursor: 'tool-1',
          newest_cursor: 'tool-50',
          has_more_before: true,
          has_more_after: false,
        });
      }
    );

    const rafSpy = vi.spyOn(window, 'requestAnimationFrame').mockImplementation((cb) => {
      cb(0);
      return 1;
    });

    try {
      // 1. Conversation switch aborts in-flight page 2 scan.
      const { rerender, unmount } = renderChatSurface(CONVERSATION_ID);
      await waitFor(() => expect(mocks.getConversationMessages).toHaveBeenCalledTimes(1));
      await jumpToOldWindow();
      mocks.getConversationMessages.mockClear();

      triggerSlashCopy();
      await waitFor(() =>
        expect(mocks.getConversationMessages).toHaveBeenCalledWith({
          conversation_id: CONVERSATION_ID,
          limit: 50,
          before: 'tool-1',
          content_mode: 'compact',
        })
      );

      mocks.activeConversationId = OTHER_CONVERSATION_ID;
      rerender(buildChatSurface(OTHER_CONVERSATION_ID));

      resolveDeferredPage?.({
        items: [makeToolCall('tool-older', 5000)],
        oldest_cursor: 'tool-older',
        newest_cursor: 'tool-older',
        has_more_before: true,
        has_more_after: true,
      });
      resolveDeferredPage = null;
      await flushMicrotasks();

      const conv1CallsAfterSwitch = mocks.getConversationMessages.mock.calls.filter(
        ([args]) => (args as { conversation_id?: string }).conversation_id === CONVERSATION_ID
      );
      expect(conv1CallsAfterSwitch).toHaveLength(2);
      expect(mocks.copyText).not.toHaveBeenCalled();
      expect(mocks.messageSuccess).not.toHaveBeenCalled();
      expect(mocks.messageWarning).not.toHaveBeenCalled();
      expect(mocks.messageError).not.toHaveBeenCalled();
      unmount();

      // 2. Unmount aborts in-flight page 2 scan.
      vi.clearAllMocks();
      mocks.activeConversationId = CONVERSATION_ID;
      mocks.copyText.mockResolvedValue(undefined);
      mocks.getConversationTurns.mockResolvedValue({ items: [], total: 0 });
      copyPhase = 'unmount';

      const mountedForUnmount = renderChatSurface(CONVERSATION_ID);
      await waitFor(() => expect(mocks.getConversationMessages).toHaveBeenCalledTimes(1));
      await jumpToOldWindow();
      mocks.getConversationMessages.mockClear();

      triggerSlashCopy();
      await waitFor(() =>
        expect(mocks.getConversationMessages).toHaveBeenCalledWith({
          conversation_id: CONVERSATION_ID,
          limit: 50,
          before: 'tool-1',
          content_mode: 'compact',
        })
      );

      mountedForUnmount.unmount();

      resolveDeferredPage?.({
        items: [makeText('a-stale', 'left', 'reply after unmount', 5000)],
        oldest_cursor: 'a-stale',
        newest_cursor: 'a-stale',
        has_more_before: true,
        has_more_after: true,
      });
      resolveDeferredPage = null;
      await flushMicrotasks();

      expect(mocks.getConversationMessages).toHaveBeenCalledTimes(2);
      expect(mocks.copyText).not.toHaveBeenCalled();
      expect(mocks.messageSuccess).not.toHaveBeenCalled();
      expect(mocks.messageWarning).not.toHaveBeenCalled();
      expect(mocks.messageError).not.toHaveBeenCalled();

      // 3. Re-triggering `/copy` aborts the first in-flight scan so its stale cursor never continues.
      vi.clearAllMocks();
      mocks.activeConversationId = CONVERSATION_ID;
      mocks.copyText.mockResolvedValue(undefined);
      mocks.getConversationTurns.mockResolvedValue({ items: [], total: 0 });
      copyPhase = 'switch';

      const mountedForRetrigger = renderChatSurface(CONVERSATION_ID);
      await waitFor(() => expect(mocks.getConversationMessages).toHaveBeenCalledTimes(1));
      await jumpToOldWindow();
      mocks.getConversationMessages.mockClear();
      copyPhase = 'retrigger';
      retriggerCallCount = 0;

      // Trigger first `/copy` (stays pending on page 1).
      triggerSlashCopy();
      await waitFor(() => expect(mocks.getConversationMessages).toHaveBeenCalledTimes(1));

      // Trigger second `/copy` immediately; aborts first scan and resolves cleanly.
      triggerSlashCopy();
      await waitFor(() => expect(mocks.copyText).toHaveBeenCalledWith('fresh reply from second copy'));

      // Now settle the aborted first scan's page 1 with tool frames + `has_more_before: true`.
      resolveDeferredPage?.({
        items: [makeToolCall('tool-stale', 4000)],
        oldest_cursor: 'stale-cursor',
        newest_cursor: 'tool-stale',
        has_more_before: true,
        has_more_after: false,
      });
      resolveDeferredPage = null;
      await flushMicrotasks();

      // First scan never fetched `before: 'stale-cursor'` and never triggered an error toast.
      expect(mocks.getConversationMessages).toHaveBeenCalledTimes(2);
      expect(mocks.copyText).toHaveBeenCalledTimes(1);
      expect(mocks.messageSuccess).toHaveBeenCalledTimes(1);
      expect(mocks.messageError).not.toHaveBeenCalled();
      mountedForRetrigger.unmount();
    } finally {
      rafSpy.mockRestore();
    }
  });
});
