/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { ipcBridge } from '@/common';
import type { IConversationArtifact } from '@/common/adapter/ipcBridge';
import type { IMessageAcpToolCall, IMessageToolCall, IMessageToolGroup, TMessage } from '@/common/chat/chatLib';
import { useConversationContextSafe } from '@/renderer/hooks/context/ConversationContext';
import { useConversationRuntimeView } from '@/renderer/pages/conversation/runtime/useConversationRuntimeView';
import { getChatSurfaceWidthClass } from '@/renderer/pages/conversation/utils/chatSurfaceWidth';
import { iconColors } from '@/renderer/styles/colors';
import { CHAT_MESSAGE_JUMP_EVENT, type ChatMessageJumpDetail } from '@/renderer/utils/chat/chatMinimapEvents';
import { collectAiCopyRows, type TurnCopyItem } from '@/renderer/utils/chat/turnCopy';
import {
  clearConversationTurnStepsState,
  collectTopLevelProgressTextIds,
  getTurnStepsStateVersion,
  groupTurnSteps,
  isTeammateTextMessage,
  resolveTurnStepExpanded,
  setTurnStepUserToggled,
  subscribeTurnStepsState,
  type TurnFileSummaryItem,
  type TurnGroupedItem,
  type TurnStepLeafItem,
  type TurnToolSummaryItem,
} from '@/renderer/utils/chat/turnStepsGrouping';
import { aggregateWriteFileToolGroupTiming, isWriteFileToolGroupEntry } from '@/renderer/utils/chat/messageTime';
import { Image } from '@arco-design/web-react';
import { Down } from '@icon-park/react';
import MessageAcpPermission from '@renderer/pages/conversation/Messages/acp/MessageAcpPermission';
import MessageQuestion from './MessageQuestion';
import MessagePermission from './components/MessagePermission';
import MessageAcpTerminalOutput from '@renderer/pages/conversation/Messages/acp/MessageAcpTerminalOutput';
import MessageAcpToolCall from '@renderer/pages/conversation/Messages/acp/MessageAcpToolCall';
import classNames from 'classnames';
import React, {
  createContext,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from 'react';
import { useTranslation } from 'react-i18next';
import { useLocation } from 'react-router-dom';
import { uuid } from '@renderer/utils/common';
import './messages.css';
import HOC from '@renderer/utils/ui/HOC';
import type { FileChangeInfo } from './MessageFileChanges';
import MessageFileChanges, { parseDiff } from './MessageFileChanges';
import { useConversationArtifacts } from './artifacts';
import { MessageAnchorRail } from './anchorRail';
import {
  useLoadAnchorMessageWindow,
  useLoadLatestMessagePage,
  useLoadPreviousMessagePage,
  useMessageList,
  useMessageListLoading,
  useMessagePaginationState,
} from './hooks';
import MessageAgentStatus from './components/MessageAgentStatus';
import MessageTips from './components/MessageTips';
import MessageToolCall from './components/MessageToolCall';
import MessageToolGroup from './components/MessageToolGroup';
import MessageToolGroupSummary from './components/MessageToolGroupSummary';
import MessageTurnSteps from './components/MessageTurnSteps';
import MessageCronTrigger from './components/MessageCronTrigger';
import MessageSkillSuggest from './components/MessageSkillSuggest';
import MessageText from './components/MessageText';
import MessageThinking from './components/MessageThinking';
import { useAutoScroll } from './useAutoScroll';
import SelectionReplyButton from './components/SelectionReplyButton';

type IMessageVO = TMessage | TurnFileSummaryItem | TurnToolSummaryItem;
type IArtifactVO = { type: 'artifact'; id: string; artifact: IConversationArtifact; created_at: number };
type IRawProcessedItem = IMessageVO | IArtifactVO;
type IProcessedItem = TurnGroupedItem;

const isActiveStreamFrameType = (type: string): boolean =>
  type === 'content' ||
  type === 'start' ||
  type === 'thought' ||
  type === 'thinking' ||
  type === 'tool_group' ||
  type === 'tool_call' ||
  type === 'acp_tool_call' ||
  type === 'acp_terminal_output' ||
  type === 'acp_permission' ||
  type === 'permission' ||
  type === 'ask' ||
  type === 'plan';

const isTerminalStreamFrame = (message: { type: string; data: unknown }): boolean => {
  if (message.type === 'finish' || message.type === 'error') {
    return true;
  }
  if (message.type === 'agent_status' && message.data && typeof message.data === 'object') {
    const { status } = message.data as { status?: string };
    return status === 'error' || status === 'disconnected';
  }
  return false;
};

const isInteractiveConfirmationMessage = (item: IRawProcessedItem): boolean =>
  item.type === 'permission' || item.type === 'acp_permission' || item.type === 'ask';

const useConversationStreamTurnRunning = (conversationId: string): boolean => {
  const [streamState, setStreamState] = useState<{ conversationId: string; active: boolean }>({
    conversationId,
    active: false,
  });
  const completedTurnIdRef = useRef<string | null>(null);

  useEffect(() => {
    completedTurnIdRef.current = null;
    if (!conversationId) {
      return;
    }

    const responseStreamEmitter = ipcBridge.conversation?.responseStream;
    const turnCompletedEmitter = ipcBridge.conversation?.turnCompleted;
    const listChangedEmitter = ipcBridge.conversation?.listChanged;

    const disposeStream = responseStreamEmitter?.on((message) => {
      if (!message || message.conversation_id !== conversationId) {
        return;
      }

      if (isTerminalStreamFrame(message)) {
        setStreamState({ conversationId, active: false });
        return;
      }

      if (!isActiveStreamFrameType(message.type)) {
        return;
      }

      if (
        message.type === 'content' &&
        (message.status === 'finish' || message.status === 'error') &&
        message.replace !== true &&
        typeof message.data === 'object' &&
        message.data !== null &&
        (message.data as { content?: unknown }).content === ''
      ) {
        return;
      }

      if (message.type === 'start') {
        completedTurnIdRef.current = null;
        setStreamState({ conversationId, active: true });
        return;
      }

      const streamTurnId = message.turn_id ?? null;
      if (
        message.type !== 'permission' &&
        message.type !== 'acp_permission' &&
        message.type !== 'ask' &&
        completedTurnIdRef.current &&
        streamTurnId &&
        streamTurnId === completedTurnIdRef.current
      ) {
        return;
      }

      if (streamTurnId && completedTurnIdRef.current && streamTurnId !== completedTurnIdRef.current) {
        completedTurnIdRef.current = null;
      }

      setStreamState({ conversationId, active: true });
    });

    const disposeTurnCompleted = turnCompletedEmitter?.on((event) => {
      if (!event || event.session_id !== conversationId) {
        return;
      }
      completedTurnIdRef.current = event.turn_id ?? null;
      setStreamState({ conversationId, active: false });
    });

    const disposeListChanged = listChangedEmitter?.on((event) => {
      if (!event || event.conversation_id !== conversationId || event.action !== 'deleted') {
        return;
      }
      clearConversationTurnStepsState(conversationId);
      setStreamState({ conversationId, active: false });
    });

    return () => {
      disposeStream?.();
      disposeTurnCompleted?.();
      disposeListChanged?.();
    };
  }, [conversationId]);

  return streamState.conversationId === conversationId && streamState.active;
};

type CompactAcpToolCallContent = IMessageAcpToolCall['content'] & {
  _compact?: {
    truncated?: boolean;
  };
};

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

const hasRenderableAcpDiff = (message: IMessageAcpToolCall): boolean => {
  const content = message.content as CompactAcpToolCallContent | undefined;
  if (!content?.update) return false;

  // Compact history may truncate either side of a diff, making its line counts unreliable.
  if (content._compact?.truncated === true) return false;

  const updateContent: unknown = content.update.content;
  if (!Array.isArray(updateContent)) return false;

  const contentItems = updateContent.filter(isRecord);
  if (contentItems.length !== updateContent.length) return false;

  const diffItems = contentItems.filter((item) => item.type === 'diff');
  return (
    diffItems.length > 0 &&
    diffItems.every(
      (item) =>
        typeof item.path === 'string' &&
        item.path.trim().length > 0 &&
        (typeof item.old_text === 'string' || typeof item.new_text === 'string')
    )
  );
};

type ConversationLocationState = {
  targetMessageId?: string;
  fromConversationSearch?: boolean;
};

const getProcessedItemSourceMessageIds = (item: IProcessedItem): string[] => {
  if ('type' in item && item.type === 'artifact') {
    return [item.id];
  }
  if ('type' in item && item.type === 'turn_steps') {
    return item.sourceMessageIds;
  }
  if ('type' in item && item.type === 'tool_summary') {
    return item.sourceMessageIds;
  }
  if ('type' in item && item.type === 'file_summary') {
    return item.sourceMessageIds;
  }
  return 'id' in item ? [item.id] : [];
};

const matchesTargetMessage = (item: IProcessedItem, targetMessageId?: string): boolean => {
  if (!targetMessageId) {
    return false;
  }
  return getProcessedItemSourceMessageIds(item).includes(targetMessageId);
};

const matchesJumpDetail = (item: IProcessedItem, detail: ChatMessageJumpDetail): boolean => {
  if ('type' in item && item.type === 'artifact') {
    return false;
  }
  if ('type' in item && item.type === 'turn_steps') {
    return item.steps.some((step) => matchesJumpDetail(step, detail));
  }
  if ('type' in item && item.type === 'tool_summary') {
    if (detail.messageId && item.sourceMessageIds.includes(detail.messageId)) {
      return true;
    }
    if (detail.msgId && item.messages.some((m) => m.msg_id === detail.msgId)) {
      return true;
    }
    return false;
  }
  if ('type' in item && item.type === 'file_summary') {
    return Boolean(detail.messageId && item.sourceMessageIds.includes(detail.messageId));
  }
  const message = item as TMessage;
  if (detail.messageId && message.id === detail.messageId) return true;
  if (detail.msgId && message.msg_id === detail.msgId) return true;
  return false;
};

const expandMatchedTurnSteps = (conversationId: string, item: IProcessedItem): void => {
  if (!conversationId) {
    return;
  }
  if ('type' in item && item.type === 'turn_steps') {
    setTurnStepUserToggled(conversationId, item.turnKey, true);
  } else if ('type' in item && item.type === 'tool_summary' && item.turnKey) {
    setTurnStepUserToggled(conversationId, item.turnKey, true);
  }
};

const resolveScrollerElement = (
  rowEl: HTMLDivElement,
  scrollerRef: React.RefObject<HTMLDivElement | null>
): HTMLDivElement | null => {
  if (scrollerRef.current) {
    return scrollerRef.current;
  }
  const closest = rowEl.closest('[data-testid="message-list-scroller"]');
  return closest instanceof HTMLDivElement ? closest : null;
};

const CollapsibleTurnStepsAnchorRow: React.FC<{
  id: string;
  className: string;
  style?: React.CSSProperties;
  expanded?: boolean;
  scrollerRef: React.RefObject<HTMLDivElement | null>;
  children: React.ReactNode;
}> = ({ id, className, style, expanded, scrollerRef, children }) => {
  const rowRef = useRef<HTMLDivElement | null>(null);
  const wasExpandedRef = useRef<boolean>(Boolean(expanded));
  const lastExpandedHeightRef = useRef<number>(0);

  useLayoutEffect(() => {
    const rowEl = rowRef.current;
    if (!rowEl) {
      wasExpandedRef.current = Boolean(expanded);
      return;
    }

    const measureHeight = (el: HTMLDivElement): number => el.offsetHeight || el.getBoundingClientRect().height || 0;

    if (expanded) {
      const currentHeight = measureHeight(rowEl);
      if (currentHeight > 0) {
        lastExpandedHeightRef.current = currentHeight;
      }
      wasExpandedRef.current = true;
      return;
    }

    if (wasExpandedRef.current && expanded === false) {
      const scroller = resolveScrollerElement(rowEl, scrollerRef);
      const previousHeight = lastExpandedHeightRef.current;
      const collapsedHeight = measureHeight(rowEl);
      const heightDelta = previousHeight - collapsedHeight;

      if (scroller && heightDelta > 0) {
        const scrollerRect = scroller.getBoundingClientRect();
        const rowRect = rowEl.getBoundingClientRect();
        const hasLayoutRect = scrollerRect.height > 0 || rowRect.height > 0 || rowRect.top !== scrollerRect.top;
        const topInScrollSpace = hasLayoutRect ? rowRect.top - scrollerRect.top + scroller.scrollTop : rowEl.offsetTop;
        const currentScrollTop = scroller.scrollTop;
        const maxScrollTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);

        if (currentScrollTop > topInScrollSpace) {
          const anchoredScrollTop = Math.max(topInScrollSpace, currentScrollTop - heightDelta);
          scroller.scrollTop = Math.min(maxScrollTop, Math.max(0, anchoredScrollTop));
        } else if (currentScrollTop > maxScrollTop) {
          scroller.scrollTop = maxScrollTop;
        }
      }
    }

    wasExpandedRef.current = false;
  });

  useEffect(() => {
    const rowEl = rowRef.current;
    if (!expanded || !rowEl || typeof ResizeObserver === 'undefined') {
      return;
    }
    const observer = new ResizeObserver(() => {
      const nextHeight = rowEl.offsetHeight || rowEl.getBoundingClientRect().height || 0;
      if (nextHeight > 0) {
        lastExpandedHeightRef.current = nextHeight;
      }
    });
    observer.observe(rowEl);
    return () => observer.disconnect();
  }, [expanded]);

  return (
    <div ref={rowRef} id={id} className={className} style={style}>
      {children}
    </div>
  );
};

const getProcessedItemAnchorId = (item: IProcessedItem): string => {
  if ('type' in item && item.type === 'turn_steps') {
    return item.id;
  }
  const sourceIds = getProcessedItemSourceMessageIds(item);
  return sourceIds[0] || ('id' in item ? item.id : uuid());
};

const getProcessedItemCreatedAt = (item: IRawProcessedItem | IProcessedItem): number => {
  if ('type' in item && ['file_summary', 'tool_summary', 'turn_steps', 'artifact'].includes(item.type)) {
    return item.created_at;
  }
  return item.created_at ?? 0;
};

const highlightStyle: React.CSSProperties = {
  backgroundColor: 'var(--color-aou-1)',
  boxShadow: '0 0 0 1px var(--color-aou-6-brand) inset',
  borderRadius: '12px',
};

const getUnhandledMessageType = (_message: never): string => 'unknown';

// Image preview context
export const ImagePreviewContext = createContext<{ inPreviewGroup: boolean }>({ inPreviewGroup: false });

const MessageListSkeleton: React.FC<{ rowWidthClass: string }> = ({ rowWidthClass }) => {
  const rows = [
    { align: 'left', bubbleWidth: '100%', lines: [72, 58, 64] },
    { align: 'right', bubbleWidth: '82%', lines: [54, 48] },
    { align: 'left', bubbleWidth: '100%', lines: [68, 76, 44] },
    { align: 'left', bubbleWidth: '100%', lines: [46, 52] },
    { align: 'right', bubbleWidth: '78%', lines: [60, 42, 36] },
    { align: 'left', bubbleWidth: '100%', lines: [74, 62] },
    { align: 'right', bubbleWidth: '84%', lines: [52, 66] },
    { align: 'left', bubbleWidth: '100%', lines: [64, 56, 40] },
    { align: 'right', bubbleWidth: '80%', lines: [58, 46] },
  ] as const;

  return (
    <div
      className='flex-1 h-full overflow-y-auto pb-10px box-border'
      data-testid='message-list-skeleton'
      style={{ minHeight: '100%' }}
    >
      <div className='min-h-full flex flex-col justify-between py-10px box-border'>
        {rows.map((row, index) => (
          <div
            key={index}
            className={classNames(`${rowWidthClass} min-w-0 flex items-start message-item px-8px m-t-10px`, {
              'justify-start': row.align === 'left',
              'justify-end': row.align === 'right',
            })}
          >
            <div
              className='flex-none min-w-0 rd-16px p-14px'
              style={{
                width: row.bubbleWidth,
                maxWidth: '100%',
                background: 'var(--color-fill-1)',
                border: '1px solid var(--color-border-2)',
              }}
            >
              <div className='flex flex-col gap-10px'>
                {row.lines.map((width, lineIndex) => (
                  <div
                    key={lineIndex}
                    className='h-12px rd-999px'
                    style={{
                      width: `${width}%`,
                      background:
                        'linear-gradient(90deg, var(--color-fill-2) 0%, var(--color-fill-3) 50%, var(--color-fill-2) 100%)',
                      backgroundSize: '200% 100%',
                      animation: 'message-list-skeleton-shimmer 1.4s ease-in-out infinite',
                    }}
                  />
                ))}
              </div>
            </div>
          </div>
        ))}
      </div>
      <style>{`
        @keyframes message-list-skeleton-shimmer {
          0% { background-position: 200% 0; }
          100% { background-position: -200% 0; }
        }
      `}</style>
    </div>
  );
};

const MessageItem: React.FC<{
  message: TMessage;
  highlighted?: boolean;
  rowWidthClass: string;
  showCopyRow?: boolean;
  isLastMessage?: boolean;
  hasForkAnchor?: boolean;
  isStepItem?: boolean;
  isActiveTurnText?: boolean;
  turnTexts?: string[];
}> = React.memo(
  HOC((props) => {
    const { message, highlighted, rowWidthClass } = props as {
      message: TMessage;
      highlighted?: boolean;
      rowWidthClass: string;
    };
    return (
      <div
        id={`message-${message.id}`}
        data-testid={`message-${message.type}-${message.position}`}
        data-message-type={message.type}
        data-message-position={message.position}
        className={classNames(
          `${rowWidthClass} min-w-0 flex items-start message-item [&>div]:max-w-full px-8px m-t-10px`,
          message.type,
          {
            'justify-center': message.position === 'center',
            'justify-end': message.position === 'right',
            'justify-start': message.position === 'left',
          }
        )}
        style={highlighted ? highlightStyle : undefined}
      >
        {props.children}
      </div>
    );
  })(
    ({
      message,
      showCopyRow,
      isLastMessage,
      hasForkAnchor,
      isStepItem,
      isActiveTurnText,
      turnTexts,
    }: {
      message: TMessage;
      highlighted?: boolean;
      rowWidthClass: string;
      showCopyRow?: boolean;
      isLastMessage?: boolean;
      hasForkAnchor?: boolean;
      isStepItem?: boolean;
      isActiveTurnText?: boolean;
      turnTexts?: string[];
    }) => {
      const { t } = useTranslation();
      switch (message.type) {
        case 'text':
          return (
            <MessageText
              message={message}
              showCopyRow={showCopyRow}
              isLastMessage={isLastMessage}
              hasForkAnchor={hasForkAnchor}
              isStepItem={isStepItem}
              isActiveTurnText={isActiveTurnText}
              turnTexts={turnTexts}
            ></MessageText>
          );
        case 'tips':
          return <MessageTips message={message}></MessageTips>;
        case 'tool_call':
          return <MessageToolCall message={message}></MessageToolCall>;
        case 'tool_group':
          return <MessageToolGroup message={message}></MessageToolGroup>;
        case 'agent_status':
          return <MessageAgentStatus message={message}></MessageAgentStatus>;
        case 'permission':
          return <MessagePermission message={message}></MessagePermission>;
        case 'acp_permission':
          return <MessageAcpPermission message={message}></MessageAcpPermission>;
        case 'ask':
          return <MessageQuestion message={message}></MessageQuestion>;
        case 'acp_tool_call':
          return <MessageAcpToolCall message={message}></MessageAcpToolCall>;
        case 'acp_terminal_output':
          return <MessageAcpTerminalOutput message={message}></MessageAcpTerminalOutput>;
        case 'thinking':
          return <MessageThinking message={message}></MessageThinking>;
        // Both are filtered out of `processedList` above and never reach this
        // switch. These arms exist only to keep the `default` branch's
        // exhaustiveness check (`getUnhandledMessageType`) satisfied — a plan
        // renders in ConversationPlanBar, not as a stream row.
        case 'available_commands':
        case 'plan':
          return null;
        default:
          return <div>{t('messages.unknownMessageType', { type: getUnhandledMessageType(message) })}</div>;
      }
    }
  ),
  (prev, next) =>
    prev.message.id === next.message.id &&
    prev.message.content === next.message.content &&
    prev.message.position === next.message.position &&
    prev.message.type === next.message.type &&
    prev.message.created_at === next.message.created_at &&
    prev.message.status === next.message.status &&
    prev.highlighted === next.highlighted &&
    prev.rowWidthClass === next.rowWidthClass &&
    prev.showCopyRow === next.showCopyRow &&
    prev.isLastMessage === next.isLastMessage &&
    prev.hasForkAnchor === next.hasForkAnchor &&
    prev.isStepItem === next.isStepItem &&
    prev.isActiveTurnText === next.isActiveTurnText &&
    // Compare by content: the map is rebuilt per render, so reference equality
    // would defeat the memo for the one row that carries the copy button.
    (prev.turnTexts === next.turnTexts ||
      (prev.turnTexts?.length === next.turnTexts?.length &&
        (prev.turnTexts ?? []).every((segment, i) => segment === next.turnTexts?.[i])))
);

const MessageList: React.FC<{ className?: string; emptySlot?: React.ReactNode }> = ({ emptySlot }) => {
  const list = useMessageList();
  const isMessageListLoading = useMessageListLoading();
  const pagination = useMessagePaginationState();
  const artifacts = useConversationArtifacts();
  const conversationContext = useConversationContextSafe();
  const rowWidthClass = getChatSurfaceWidthClass();
  const conversationId = conversationContext?.conversation_id ?? '';
  const loadPreviousMessagePage = useLoadPreviousMessagePage(conversationContext?.conversation_id);
  const loadAnchorMessageWindow = useLoadAnchorMessageWindow(conversationContext?.conversation_id);
  const loadLatestMessagePage = useLoadLatestMessagePage(conversationContext?.conversation_id);
  // While the agent is still streaming, the in-progress turn's last text keeps
  // moving down, so we defer its copy/timestamp row until the turn finishes to
  // avoid the row flashing in and the layout reflowing mid-stream.
  const runtimeViewResult = useConversationRuntimeView(conversationId);
  const isProcessing = runtimeViewResult.isProcessing;
  const hasRuntimePendingConfirmations = (runtimeViewResult.view?.pendingConfirmations ?? 0) > 0;
  const isStreamGenerating = useConversationStreamTurnRunning(conversationId);
  useSyncExternalStore(subscribeTurnStepsState, getTurnStepsStateVersion, getTurnStepsStateVersion);
  const { t } = useTranslation();
  const location = useLocation();
  const locationState = (location.state || {}) as ConversationLocationState;
  const targetMessageId = locationState.targetMessageId;
  const [highlightedMessageId, setHighlightedMessageId] = useState<string | undefined>();
  const handledTargetKeyRef = useRef<string>('');
  const loadingTargetKeyRef = useRef<string>('');
  const scrollerElementRef = useRef<HTMLDivElement | null>(null);
  const contentElementRef = useRef<HTMLDivElement | null>(null);

  // Pre-process message list to group tool outputs into summary cards
  const rawProcessedList = useMemo(() => {
    const result: Array<IMessageVO> = [];
    let diffsChanges: FileChangeInfo[] = [];
    let diffsSourceMessageIds: string[] = [];
    let currentFileSummary: TurnFileSummaryItem | null = null;
    let currentFileSummaryMessages: IMessageToolGroup[] = [];
    let toolList: Array<IMessageToolGroup | IMessageAcpToolCall | IMessageToolCall> = [];
    let toolSourceMessageIds: string[] = [];

    const finalizeCurrentFileSummary = () => {
      if (!currentFileSummary || !currentFileSummaryMessages.length) {
        return;
      }
      const aggregated = aggregateWriteFileToolGroupTiming(currentFileSummaryMessages);
      currentFileSummary.startedAt = aggregated.startedAt;
      currentFileSummary.completedAt = aggregated.completedAt;
      currentFileSummary.durationMs = aggregated.durationMs;
      currentFileSummary.isRunning = aggregated.isRunning;
      if (
        aggregated.startedAt !== undefined &&
        (currentFileSummary.created_at <= 0 || aggregated.startedAt < currentFileSummary.created_at)
      ) {
        currentFileSummary.created_at = aggregated.startedAt;
      }
      currentFileSummary = null;
      currentFileSummaryMessages = [];
    };

    const pushWriteFileToolGroup = (
      message: IMessageToolGroup,
      writeFileEntries: Array<{ result_display: { file_diff: string; file_name: string } }>
    ) => {
      if (!diffsChanges.length || !currentFileSummary) {
        diffsChanges = [];
        diffsSourceMessageIds = [];
        currentFileSummaryMessages = [];
        currentFileSummary = {
          type: 'file_summary',
          id: `summary-${message.id}`,
          diffs: diffsChanges,
          sourceMessageIds: diffsSourceMessageIds,
          created_at: message.created_at ?? 0,
        };
        result.push(currentFileSummary);
      }
      currentFileSummaryMessages.push(message);
      writeFileEntries.forEach(({ result_display }) => {
        diffsChanges.push(parseDiff(result_display.file_diff, result_display.file_name));
        diffsSourceMessageIds.push(message.id);
      });
      toolList = [];
      toolSourceMessageIds = [];
    };
    const pushToolList = (message: IMessageToolGroup | IMessageAcpToolCall | IMessageToolCall) => {
      finalizeCurrentFileSummary();
      if (!toolList.length) {
        toolSourceMessageIds = [];
        result.push({
          type: 'tool_summary',
          id: `tool-summary-${message.id}`,
          messages: toolList,
          sourceMessageIds: toolSourceMessageIds,
          created_at: message.created_at ?? 0,
        });
      }
      toolList.push(message);
      toolSourceMessageIds.push(message.id);
      diffsChanges = [];
      diffsSourceMessageIds = [];
    };
    const pushStandaloneMessage = (message: TMessage) => {
      finalizeCurrentFileSummary();
      toolList = [];
      toolSourceMessageIds = [];
      diffsChanges = [];
      diffsSourceMessageIds = [];
      result.push(message);
    };

    for (let i = 0, len = list.length; i < len; i++) {
      const message = list[i];
      // Skip hidden and available_commands messages
      if (message.hidden) continue;
      if (message.type === 'available_commands') continue;
      // A plan renders in ConversationPlanBar, never in the stream. Filtered
      // here rather than rendered as null: a null row still occupies a slot.
      if (message.type === 'plan') continue;
      if (message.type === 'tool_group') {
        const writeFileEntries = message.content.filter(isWriteFileToolGroupEntry);
        if (writeFileEntries.length > 0 && writeFileEntries.length === message.content.length) {
          pushWriteFileToolGroup(message, writeFileEntries);
          continue;
        }
        pushToolList(message);
        continue;
      }
      if (message.type === 'acp_tool_call') {
        if (hasRenderableAcpDiff(message)) {
          pushStandaloneMessage(message);
          continue;
        }
        pushToolList(message);
        continue;
      }
      if (message.type === 'tool_call') {
        pushToolList(message);
        continue;
      }
      pushStandaloneMessage(message);
    }
    finalizeCurrentFileSummary();
    const visibleArtifacts = artifacts
      .filter((artifact) => {
        if (artifact.kind === 'cron_trigger') return artifact.status === 'active';
        if (artifact.kind === 'skill_suggest') return artifact.status === 'pending';
        return false;
      })
      .map<IArtifactVO>((artifact) => ({
        type: 'artifact',
        id: artifact.id,
        artifact,
        created_at: artifact.created_at,
      }));

    return [...result, ...visibleArtifacts].toSorted(
      (a, b) => getProcessedItemCreatedAt(a) - getProcessedItemCreatedAt(b)
    );
  }, [artifacts, list]);

  const hasTrailingConfirmationPrompt = useMemo(() => {
    for (let i = rawProcessedList.length - 1; i >= 0; i--) {
      const item = rawProcessedList[i];
      if (item.type === 'artifact') {
        continue;
      }
      return isInteractiveConfirmationMessage(item);
    }
    return false;
  }, [rawProcessedList]);

  const isTurnRunning =
    isProcessing || isStreamGenerating || hasRuntimePendingConfirmations || hasTrailingConfirmationPrompt;

  const processedList = useMemo(() => groupTurnSteps(rawProcessedList), [rawProcessedList]);
  const topLevelProgressTextIds = useMemo(() => collectTopLevelProgressTextIds(processedList), [processedList]);
  const activeTurnTextId = useMemo(() => {
    if (!isTurnRunning) {
      return undefined;
    }
    for (let i = rawProcessedList.length - 1; i >= 0; i -= 1) {
      const item = rawProcessedList[i];
      if (item.type === 'artifact') {
        continue;
      }
      if (item.type === 'text' && item.position === 'left' && !isTeammateTextMessage(item)) {
        return item.id;
      }
      return undefined;
    }
    return undefined;
  }, [isTurnRunning, rawProcessedList]);

  // An AI reply can be split into several messages (thinking / multiple text /
  // tool blocks). The hover copy + timestamp row should appear once per turn,
  // after the turn's last text — not under every intermediate text block.
  // Collect the id of the last AI text in each turn; a turn runs until the next
  // user (right) message. Tool/file/artifact items don't end a turn and, per the
  // fallback strategy, the row stays on the turn's last text even when followed
  // by tool blocks. While the conversation is still streaming, the final turn's
  // row is withheld (it would otherwise appear then shift down as more text
  // streams in); earlier, already-finished turns always keep their row.
  const { copyRowIds: aiCopyRowTextIds, turnTextsById: aiTurnTextsById } = useMemo(
    () => collectAiCopyRows(rawProcessedList as TurnCopyItem[], isTurnRunning),
    [rawProcessedList, isTurnRunning]
  );

  // The last REAL message in the visible timeline (pseudo entries like
  // file/tool summaries don't count). HEAD-fork backends (claude/ACP) only
  // show the fork entry point here — see `isForkEnabled`.
  const lastMessageId = useMemo(() => {
    for (let i = rawProcessedList.length - 1; i >= 0; i--) {
      const item = rawProcessedList[i];
      if (
        'type' in item &&
        (item.type === 'file_summary' || item.type === 'tool_summary' || item.type === 'artifact')
      ) {
        continue;
      }
      return (item as TMessage).id;
    }
    return undefined;
  }, [rawProcessedList]);

  // Mirror of the server's fork-anchor resolution ("nearest backend_turn_id at
  // or before the message"): a message is mid-history forkable once ANY message
  // at-or-before it carries a turn anchor. Legacy/copied rows before the first
  // anchor stay un-forkable and their entry is hidden instead of 422-ing.
  const forkAnchoredIds = useMemo(() => {
    const ids = new Set<string>();
    let seenAnchor = false;
    for (const item of rawProcessedList) {
      if (
        'type' in item &&
        (item.type === 'file_summary' || item.type === 'tool_summary' || item.type === 'artifact')
      ) {
        continue;
      }
      const message = item as TMessage;
      if (message.backend_turn_id) seenAnchor = true;
      if (seenAnchor) ids.add(message.id);
    }
    return ids;
  }, [rawProcessedList]);

  // Use auto-scroll hook
  const {
    handleScrollerRef,
    handleContentRef,
    handleScroll,
    handleWheel,
    handlePointerDown,
    showScrollButton,
    scrollToBottom,
    scrollElementIntoView,
    hideScrollButton,
  } = useAutoScroll({
    messages: list,
    itemCount: processedList.length,
  });

  const setScrollerRef = useCallback(
    (element: HTMLDivElement | null) => {
      scrollerElementRef.current = element;
      handleScrollerRef(element);
    },
    [handleScrollerRef]
  );

  const setContentRef = useCallback(
    (element: HTMLDivElement | null) => {
      contentElementRef.current = element;
      handleContentRef(element);
    },
    [handleContentRef]
  );

  const handleMessageListScroll = useCallback(
    (event: React.UIEvent<HTMLDivElement>) => {
      handleScroll(event);
      const scroller = event.currentTarget;
      if (!pagination.hasMoreBefore || pagination.isLoadingBefore || scroller.scrollTop > 160) {
        return;
      }

      const previousHeight = contentElementRef.current?.scrollHeight ?? 0;
      void loadPreviousMessagePage().then((loaded) => {
        if (!loaded) return;
        requestAnimationFrame(() => {
          const nextHeight = contentElementRef.current?.scrollHeight ?? previousHeight;
          scroller.scrollTop += nextHeight - previousHeight;
        });
      });
    },
    [handleScroll, loadPreviousMessagePage, pagination.hasMoreBefore, pagination.isLoadingBefore]
  );

  useEffect(() => {
    if (!targetMessageId || processedList.length === 0) {
      return;
    }

    const targetKey = `${location.key}:${targetMessageId}`;
    if (handledTargetKeyRef.current === targetKey) {
      return;
    }

    const targetIndex = processedList.findIndex((item) => matchesTargetMessage(item, targetMessageId));
    if (targetIndex === -1) {
      if (loadingTargetKeyRef.current !== targetKey) {
        loadingTargetKeyRef.current = targetKey;
        void loadAnchorMessageWindow(targetMessageId).then((loaded) => {
          if (!loaded) {
            loadingTargetKeyRef.current = '';
          }
        });
      }
      return;
    }

    const targetItem = processedList[targetIndex];
    handledTargetKeyRef.current = targetKey;
    loadingTargetKeyRef.current = '';
    expandMatchedTurnSteps(conversationId, targetItem);
    setHighlightedMessageId(targetMessageId);
    hideScrollButton();

    requestAnimationFrame(() => {
      const targetElement =
        document.getElementById(`message-${targetMessageId}`) ??
        document.getElementById(`message-${getProcessedItemAnchorId(targetItem)}`);
      scrollElementIntoView(targetElement, {
        behavior: 'smooth',
        block: 'center',
      });
    });

    const timer = window.setTimeout(() => {
      setHighlightedMessageId((current) => (current === targetMessageId ? undefined : current));
    }, 2400);

    return () => window.clearTimeout(timer);
  }, [
    conversationId,
    hideScrollButton,
    loadAnchorMessageWindow,
    location.key,
    processedList,
    scrollElementIntoView,
    targetMessageId,
  ]);

  useEffect(() => {
    if (!highlightedMessageId || !conversationId) {
      return;
    }
    const matched = processedList.find((item) => matchesTargetMessage(item, highlightedMessageId));
    if (matched) {
      expandMatchedTurnSteps(conversationId, matched);
    }
  }, [conversationId, highlightedMessageId, processedList]);

  useEffect(() => {
    const handleMessageJump = (event: Event) => {
      const detail = (event as CustomEvent<ChatMessageJumpDetail>).detail;
      if (!detail || !detail.conversation_id) return;
      if (!conversationContext?.conversation_id || detail.conversation_id !== conversationContext.conversation_id)
        return;

      const targetIndex = processedList.findIndex((item) => matchesJumpDetail(item, detail));
      if (targetIndex < 0) {
        const anchorMessageId = detail.messageId;
        if (!anchorMessageId) return;
        void loadAnchorMessageWindow(anchorMessageId).then((loaded) => {
          if (!loaded) return;
          setHighlightedMessageId(anchorMessageId);
          requestAnimationFrame(() => {
            requestAnimationFrame(() => {
              const targetElement = document.getElementById(`message-${anchorMessageId}`);
              scrollElementIntoView(targetElement, {
                block: detail.align || 'start',
                behavior: detail.behavior || 'smooth',
              });
            });
          });
        });
        return;
      }

      const targetItem = processedList[targetIndex];
      expandMatchedTurnSteps(conversationContext.conversation_id, targetItem);
      hideScrollButton();
      requestAnimationFrame(() => {
        const targetElement =
          (detail.messageId ? document.getElementById(`message-${detail.messageId}`) : null) ??
          document.getElementById(`message-${getProcessedItemAnchorId(targetItem)}`);
        scrollElementIntoView(targetElement, {
          block: detail.align || 'start',
          behavior: detail.behavior || 'smooth',
        });
      });
    };

    window.addEventListener(CHAT_MESSAGE_JUMP_EVENT, handleMessageJump);
    return () => {
      window.removeEventListener(CHAT_MESSAGE_JUMP_EVENT, handleMessageJump);
    };
  }, [
    conversationContext?.conversation_id,
    hideScrollButton,
    loadAnchorMessageWindow,
    processedList,
    scrollElementIntoView,
  ]);

  // Click scroll button: if detached on an older anchor window (`hasMoreAfter`),
  // reload the latest page cleanly (replacing old hydrated pages) before scrolling.
  const handleScrollButtonClick = () => {
    if (pagination.hasMoreAfter) {
      if (pagination.isLoadingAnchor) return;
      void loadLatestMessagePage().then((loaded) => {
        if (!loaded) return;
        hideScrollButton();
        requestAnimationFrame(() => {
          requestAnimationFrame(() => {
            scrollToBottom('smooth');
          });
        });
      });
      return;
    }
    hideScrollButton();
    scrollToBottom('smooth');
  };

  const shouldShowScrollButton = showScrollButton || pagination.hasMoreAfter;

  const renderStepLeaf = (step: TurnStepLeafItem) => {
    const stepHighlighted = matchesTargetMessage(step, highlightedMessageId);
    if (step.type === 'file_summary' || step.type === 'tool_summary') {
      return (
        <div
          key={step.id}
          id={`message-${getProcessedItemAnchorId(step)}`}
          className={`w-full min-w-0 message-item ${step.type}`}
          style={stepHighlighted ? highlightStyle : undefined}
        >
          {step.type === 'file_summary' && (
            <MessageFileChanges
              diffsChanges={step.diffs}
              startedAt={step.startedAt}
              completedAt={step.completedAt}
              durationMs={step.durationMs}
              isRunning={step.isRunning}
            />
          )}
          {step.type === 'tool_summary' && <MessageToolGroupSummary messages={step.messages} defaultExpanded />}
        </div>
      );
    }
    const showCopyRow = step.position !== 'left' || step.type !== 'text' || aiCopyRowTextIds.has(step.id);
    return (
      <MessageItem
        message={step}
        key={step.id}
        highlighted={stepHighlighted}
        rowWidthClass='w-full'
        showCopyRow={showCopyRow}
        isLastMessage={step.id === lastMessageId}
        hasForkAnchor={forkAnchoredIds.has(step.id)}
        isStepItem
        turnTexts={aiTurnTextsById.get(step.id)}
      />
    );
  };

  const renderItem = (_index: number, item: (typeof processedList)[0]) => {
    const highlighted = matchesTargetMessage(item, highlightedMessageId);
    if ('type' in item && item.type === 'artifact') {
      return (
        <div
          key={item.id}
          id={`message-${getProcessedItemAnchorId(item)}`}
          data-conversation-artifact-kind={item.artifact.kind}
          data-testid={`conversation-artifact-${item.artifact.kind}`}
          className={`${rowWidthClass} min-w-0 message-item px-8px m-t-10px`}
          style={highlighted ? highlightStyle : undefined}
        >
          {item.artifact.kind === 'cron_trigger' ? (
            <MessageCronTrigger artifact={item.artifact} />
          ) : (
            <MessageSkillSuggest artifact={item.artifact} />
          )}
        </div>
      );
    }
    if ('type' in item && item.type === 'turn_steps') {
      const isActiveRunningTurn = item.isLastTurn && (isTurnRunning || item.hasRunningSteps);
      const expanded = resolveTurnStepExpanded({
        conversationId,
        turnKey: item.turnKey,
        isActiveRunningTurn,
      });
      const handleToggle = () => {
        setTurnStepUserToggled(conversationId, item.turnKey, !expanded);
      };
      return (
        <CollapsibleTurnStepsAnchorRow
          key={item.id}
          id={`message-${getProcessedItemAnchorId(item)}`}
          className={`${rowWidthClass} min-w-0 message-item px-8px m-t-10px turn_steps`}
          style={highlighted ? highlightStyle : undefined}
          expanded={expanded}
          scrollerRef={scrollerElementRef}
        >
          <MessageTurnSteps
            stepCount={item.stepCount}
            expanded={expanded}
            isRunning={isActiveRunningTurn || item.hasRunningSteps}
            startedAt={item.startedAt}
            completedAt={item.completedAt}
            durationMs={item.durationMs}
            isTimingRunning={
              item.hasRunningSteps ||
              (isActiveRunningTurn && item.completedAt === undefined && item.durationMs === undefined)
            }
            onToggle={handleToggle}
          >
            {item.steps.map((step) => renderStepLeaf(step))}
          </MessageTurnSteps>
        </CollapsibleTurnStepsAnchorRow>
      );
    }
    if ('type' in item && ['file_summary', 'tool_summary'].includes(item.type)) {
      const toolTurnKey = item.type === 'tool_summary' ? item.turnKey : undefined;
      const isToolTurnActive =
        item.type === 'tool_summary' && Boolean(item.isLastTurn) && (isTurnRunning || Boolean(item.hasRunningSteps));
      const toolExpanded = toolTurnKey
        ? resolveTurnStepExpanded({
            conversationId,
            turnKey: toolTurnKey,
            isActiveRunningTurn: isToolTurnActive,
          })
        : undefined;
      const handleToolToggle = toolTurnKey
        ? () => {
            setTurnStepUserToggled(conversationId, toolTurnKey, !toolExpanded);
          }
        : undefined;
      return (
        <CollapsibleTurnStepsAnchorRow
          key={item.id}
          id={`message-${getProcessedItemAnchorId(item)}`}
          className={`${rowWidthClass} min-w-0 message-item px-8px m-t-10px ${item.type}`}
          style={highlighted ? highlightStyle : undefined}
          expanded={toolExpanded}
          scrollerRef={scrollerElementRef}
        >
          {item.type === 'file_summary' && (
            <MessageFileChanges
              diffsChanges={item.diffs}
              startedAt={item.startedAt}
              completedAt={item.completedAt}
              durationMs={item.durationMs}
              isRunning={item.isRunning}
            />
          )}
          {item.type === 'tool_summary' && (
            <MessageToolGroupSummary messages={item.messages} expanded={toolExpanded} onToggle={handleToolToggle} />
          )}
        </CollapsibleTurnStepsAnchorRow>
      );
    }
    const message = item as TMessage;
    // User messages keep their own copy row; AI text only shows it at the turn end.
    const showCopyRow = message.position !== 'left' || message.type !== 'text' || aiCopyRowTextIds.has(message.id);
    return (
      <MessageItem
        message={message}
        key={message.id}
        highlighted={highlighted}
        rowWidthClass={rowWidthClass}
        showCopyRow={showCopyRow}
        isLastMessage={message.id === lastMessageId}
        hasForkAnchor={forkAnchoredIds.has(message.id)}
        isStepItem={topLevelProgressTextIds.has(message.id)}
        isActiveTurnText={message.id === activeTurnTextId}
        turnTexts={aiTurnTextsById.get(message.id)}
      ></MessageItem>
    );
  };

  if (processedList.length === 0 && isMessageListLoading) {
    return <MessageListSkeleton rowWidthClass={rowWidthClass} />;
  }

  if (processedList.length === 0 && emptySlot) {
    return <div className='relative flex-1 h-full flex items-center justify-center'>{emptySlot}</div>;
  }

  return (
    <div className='relative flex-1 h-full'>
      {/* Use PreviewGroup to wrap all messages for cross-message image preview */}
      <Image.PreviewGroup actionsLayout={['zoomIn', 'zoomOut', 'originalSize', 'rotateLeft', 'rotateRight']}>
        <ImagePreviewContext.Provider value={{ inPreviewGroup: true }}>
          <div
            ref={setScrollerRef}
            data-testid='message-list-scroller'
            // Break out of the parent's 20px horizontal padding so the scrollbar hugs the
            // window edge, while re-applying that padding inside to keep message content inset.
            className='flex-1 h-full overflow-y-auto pb-10px box-border -mx-20px px-20px'
            style={{ overflowAnchor: 'none' }}
            onPointerDown={handlePointerDown}
            onScroll={handleMessageListScroll}
            onWheel={handleWheel}
          >
            <div
              ref={setContentRef}
              data-testid='message-list-content'
              style={{
                overflowAnchor: 'none',
                fontFamily: 'var(--chat-font-family, inherit)',
                fontWeight: 'var(--chat-font-weight, inherit)',
              }}
            >
              <div className='h-10px' />
              {processedList.map((item, index) => (
                <React.Fragment key={getProcessedItemAnchorId(item) || index}>{renderItem(index, item)}</React.Fragment>
              ))}
              <div className='h-20px' />
            </div>
          </div>
        </ImagePreviewContext.Provider>
      </Image.PreviewGroup>

      {shouldShowScrollButton && (
        <>
          {/* Gradient mask */}
          <div className='absolute bottom-0 start-0 end-0 h-100px pointer-events-none' />
          {/* Scroll button */}
          <div className='absolute bottom-20px left-50% transform -translate-x-50% z-100'>
            <div
              data-testid='message-list-scroll-to-bottom'
              className='flex items-center justify-center w-40px h-40px rd-full bg-base shadow-lg cursor-pointer hover:bg-1 transition-all hover:scale-110 border-1 border-solid border-3'
              onClick={handleScrollButtonClick}
              title={t('messages.scrollToBottom')}
              style={{ lineHeight: 0 }}
            >
              <Down theme='filled' size='20' fill={iconColors.secondary} style={{ display: 'block' }} />
            </div>
          </div>
        </>
      )}

      <SelectionReplyButton messages={list} />

      <MessageAnchorRail />
    </div>
  );
};

export default MessageList;
