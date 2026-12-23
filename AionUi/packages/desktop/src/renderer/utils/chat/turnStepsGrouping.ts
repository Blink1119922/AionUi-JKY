/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type { IConversationArtifact } from '@/common/adapter/ipcBridge';
import type { TMessage } from '@/common/chat/chatLib';
import { hasRunningToolMessages, normalizeToolMessages, type ToolMessage } from '@/common/chat/normalizeToolCall';
import type { FileChangeInfo } from '@/renderer/pages/conversation/Messages/MessageFileChanges';
import {
  aggregateStepTimings,
  getMessageTiming,
  getNormalizedToolTiming,
  resolveValidTimestampMs,
  type StepTimingInfo,
} from './messageTime';
import { hasSkillSuggest, stripSkillSuggest } from './skillSuggestParser';
import { hasThinkTags, stripThinkTags } from './thinkTagFilter';

export type TurnFileSummaryItem = {
  type: 'file_summary';
  id: string;
  diffs: FileChangeInfo[];
  sourceMessageIds: string[];
  created_at: number;
  startedAt?: number;
  completedAt?: number;
  durationMs?: number;
  isRunning?: boolean;
};

export type TurnToolSummaryItem = {
  type: 'tool_summary';
  id: string;
  messages: ToolMessage[];
  sourceMessageIds: string[];
  created_at: number;
  turnKey?: string;
  isLastTurn?: boolean;
  hasRunningSteps?: boolean;
  finalAnswerId?: string;
  startedAt?: number;
  completedAt?: number;
  durationMs?: number;
};

export type TurnArtifactItem = {
  type: 'artifact';
  id: string;
  artifact: IConversationArtifact;
  created_at: number;
};

export type TurnGroupableItem = TMessage | TurnFileSummaryItem | TurnToolSummaryItem | TurnArtifactItem;

export type TurnStepLeafItem = TMessage | TurnFileSummaryItem | TurnToolSummaryItem;

export type TurnStepsItem = {
  type: 'turn_steps';
  id: string;
  turnKey: string;
  steps: TurnStepLeafItem[];
  stepCount: number;
  hasRunningSteps: boolean;
  sourceMessageIds: string[];
  created_at: number;
  isLastTurn: boolean;
  finalAnswerId?: string;
  startedAt?: number;
  completedAt?: number;
  durationMs?: number;
};

export type TurnGroupedItem = TurnGroupableItem | TurnStepsItem;

type TurnSubsegment = {
  pendingTurnKey?: string;
  teammateBoundary?: TurnGroupableItem;
  items: TurnGroupableItem[];
};

export const SUBSTANTIVE_ANSWER_LENGTH_THRESHOLD = 400;

type StepSubSlice = {
  teammateBoundary?: TurnGroupableItem;
  rawItems: TurnGroupableItem[];
  steps: TurnStepLeafItem[];
  artifacts: TurnArtifactItem[];
};

type ClosedAnswerSpan = {
  subSlices: StepSubSlice[];
  answer: Extract<TMessage, { type: 'text' }>;
};

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

const isUserBoundaryItem = (item: TurnGroupableItem): boolean => 'position' in item && item.position === 'right';

export const isTeammateTextMessage = (item: TurnGroupableItem): boolean => {
  if (item.type !== 'text' || !('position' in item) || item.position !== 'left') {
    return false;
  }
  if (!isRecord(item.content)) {
    return false;
  }
  const content = item.content as Record<string, unknown>;
  return Boolean(content.teammateMessage) || Boolean(content.teammate_message);
};

export const isTurnBoundaryItem = (item: TurnGroupableItem): boolean =>
  isUserBoundaryItem(item) || isTeammateTextMessage(item);

const getCleanedAssistantText = (item: TurnGroupableItem): string | undefined => {
  if (item.type !== 'text' || !('position' in item) || item.position !== 'left' || isTeammateTextMessage(item)) {
    return undefined;
  }
  const raw = isRecord(item.content) && typeof item.content.content === 'string' ? item.content.content : '';
  let cleaned = raw;
  if (hasThinkTags(cleaned)) {
    cleaned = stripThinkTags(cleaned);
  }
  if (hasSkillSuggest(cleaned)) {
    cleaned = stripSkillSuggest(cleaned);
  }
  return cleaned;
};

const hasVisibleAssistantText = (item: TurnStepLeafItem): item is Extract<TMessage, { type: 'text' }> => {
  const cleaned = getCleanedAssistantText(item);
  return cleaned !== undefined && cleaned.trim().length > 0;
};

type FenceMarker = {
  char: '`' | '~';
  length: number;
};

const parseFenceOpening = (line: string): FenceMarker | null => {
  const match = line.match(/^ {0,3}(`{3,}|~{3,})(.*)$/);
  if (!match) {
    return null;
  }
  const fence = match[1]!;
  const info = match[2] ?? '';
  const char = fence[0] as '`' | '~';
  if (char === '`' && info.includes('`')) {
    return null;
  }
  return { char, length: fence.length };
};

const isFenceClosing = (line: string, fence: FenceMarker): boolean => {
  const match = line.match(/^ {0,3}(`+|~+)[ \t]*$/);
  if (!match) {
    return false;
  }
  const closing = match[1]!;
  return closing[0] === fence.char && closing.length >= fence.length;
};

const isAtxHeadingLine = (line: string): boolean => {
  const match = line.match(/^ {0,3}#{1,6}[ \t]+(.*)$/);
  if (!match) {
    return false;
  }
  const title = match[1]!.replace(/(?:^|[ \t]+)#+[ \t]*$/, '').trim();
  return title.length > 0;
};

const isEscapedAt = (text: string, index: number): boolean => {
  let backslashes = 0;
  for (let i = index - 1; i >= 0 && text[i] === '\\'; i -= 1) {
    backslashes += 1;
  }
  return backslashes % 2 === 1;
};

const splitTableRowCells = (line: string): string[] | null => {
  if (/^(?: {4}|\t)/.test(line)) {
    return null;
  }
  const trimmed = line.trim();
  if (!trimmed) {
    return null;
  }

  let hasUnescapedPipe = false;
  for (let i = 0; i < trimmed.length; i += 1) {
    if (trimmed[i] === '|' && !isEscapedAt(trimmed, i)) {
      hasUnescapedPipe = true;
      break;
    }
  }
  if (!hasUnescapedPipe) {
    return null;
  }

  let start = trimmed.startsWith('|') ? 1 : 0;
  let end = trimmed.length;
  if (end > start && trimmed[end - 1] === '|' && !isEscapedAt(trimmed, end - 1)) {
    end -= 1;
  }

  const cells: string[] = [];
  let cellStart = start;
  for (let i = start; i < end; i += 1) {
    if (trimmed[i] === '|' && !isEscapedAt(trimmed, i)) {
      cells.push(trimmed.slice(cellStart, i));
      cellStart = i + 1;
    }
  }
  cells.push(trimmed.slice(cellStart, end));
  return cells;
};

const getGfmTableDelimiterColumnCount = (line: string): number | null => {
  const cells = splitTableRowCells(line);
  if (!cells || cells.length === 0) {
    return null;
  }
  for (const cell of cells) {
    if (!/^:?-{1,}:?$/.test(cell.trim())) {
      return null;
    }
  }
  return cells.length;
};

const isSetextHeading = (title: string, underline: string): boolean => {
  if (!/^ {0,3}(?:=+|-+)[ \t]*$/.test(underline) || !title.trim()) {
    return false;
  }
  // Only paragraph text can be promoted to a heading, not another block marker.
  if (/^(?: {4}| {0,3}\t)/.test(title) || /^ {0,3}(?:>|(?:[-+*]|\d{1,9}[.)])(?:[ \t]|$))/.test(title)) {
    return false;
  }
  return !/^(?:[- \t]+|[* \t]+|[_ \t]+)$/.test(title) && splitTableRowCells(title) === null;
};

const hasMarkdownHeadingOrTableOutsideFences = (text: string): boolean => {
  const lines = text.replace(/\r\n?/g, '\n').split('\n');
  let activeFence: FenceMarker | null = null;
  let prevOutsideLine: string | null = null;

  for (const line of lines) {
    if (activeFence) {
      if (isFenceClosing(line, activeFence)) {
        activeFence = null;
      }
      prevOutsideLine = null;
      continue;
    }

    const opening = parseFenceOpening(line);
    if (opening) {
      activeFence = opening;
      prevOutsideLine = null;
      continue;
    }

    if (isAtxHeadingLine(line)) {
      return true;
    }

    if (prevOutsideLine !== null) {
      if (isSetextHeading(prevOutsideLine, line)) {
        return true;
      }
      const delimiterCols = getGfmTableDelimiterColumnCount(line);
      if (delimiterCols !== null) {
        const headerCells = splitTableRowCells(prevOutsideLine);
        if (headerCells && headerCells.length === delimiterCols && headerCells.some((cell) => cell.trim().length > 0)) {
          return true;
        }
      }
    }

    prevOutsideLine = line;
  }

  return false;
};

/**
 * Determine whether a visible assistant text message is a substantive answer that
 * must stay visible outside collapsed step groups instead of being folded as an
 * intermediate progress note.
 */
export function isSubstantiveAssistantAnswer(item: TurnGroupableItem): boolean {
  const cleaned = getCleanedAssistantText(item);
  if (cleaned === undefined) {
    return false;
  }
  const trimmedLength = cleaned.trim().length;
  if (trimmedLength === 0) {
    return false;
  }
  if (trimmedLength >= SUBSTANTIVE_ANSWER_LENGTH_THRESHOLD) {
    return true;
  }
  return hasMarkdownHeadingOrTableOutsideFences(cleaned);
}

const isNonTextStepItem = (item: TurnStepLeafItem): boolean => {
  if (item.type === 'tool_summary' || item.type === 'file_summary') {
    return true;
  }
  return (
    item.type === 'thinking' ||
    item.type === 'tool_call' ||
    item.type === 'tool_group' ||
    item.type === 'acp_tool_call' ||
    item.type === 'acp_terminal_output' ||
    item.type === 'agent_status'
  );
};

const getLeafSourceMessageIds = (item: TurnStepLeafItem): string[] => {
  if (item.type === 'tool_summary' || item.type === 'file_summary') {
    return item.sourceMessageIds;
  }
  return [item.id];
};

const getLeafAnchorId = (item: TurnStepLeafItem): string => {
  const sourceIds = getLeafSourceMessageIds(item);
  return sourceIds[0] || item.id;
};

const getLeafCreatedAt = (item: TurnStepLeafItem): number => item.created_at ?? 0;

const countStepUnits = (item: TurnStepLeafItem): number => {
  if (item.type === 'tool_summary') {
    return Math.max(1, normalizeToolMessages(item.messages).length);
  }
  return 1;
};

const isLeafRunning = (item: TurnStepLeafItem): boolean => {
  if (item.type === 'tool_summary') {
    return hasRunningToolMessages(item.messages);
  }
  if (item.type === 'thinking') {
    return item.content?.status !== 'done';
  }
  if (item.type === 'file_summary') {
    return Boolean(item.isRunning);
  }
  if (item.type === 'tool_call') {
    return item.content?.status === 'running';
  }
  if (item.type === 'acp_tool_call') {
    return item.content?.update?.status === 'in_progress';
  }
  if (item.type === 'tool_group') {
    return (
      Array.isArray(item.content) && item.content.some((t) => t.status === 'Executing' || t.status === 'Confirming')
    );
  }
  if (item.type === 'text') {
    return item.status === 'work';
  }
  return false;
};

const getLeafTiming = (item: TurnStepLeafItem): StepTimingInfo => {
  if (item.type === 'file_summary') {
    const startedAt = resolveValidTimestampMs(item.startedAt) ?? resolveValidTimestampMs(item.created_at);
    const completedAt = resolveValidTimestampMs(item.completedAt);
    const durationMs =
      typeof item.durationMs === 'number' && Number.isFinite(item.durationMs) && item.durationMs >= 0
        ? item.durationMs
        : startedAt !== undefined && completedAt !== undefined
          ? Math.max(0, completedAt - startedAt)
          : undefined;
    return {
      startedAt,
      completedAt: item.isRunning ? undefined : completedAt,
      durationMs: item.isRunning ? undefined : durationMs,
      isRunning: Boolean(item.isRunning),
    };
  }
  if (item.type === 'tool_summary') {
    const normalized = normalizeToolMessages(item.messages);
    if (normalized.length > 0) {
      return aggregateStepTimings(normalized.map(getNormalizedToolTiming));
    }
    return {
      startedAt: resolveValidTimestampMs(item.startedAt) ?? resolveValidTimestampMs(item.created_at),
      completedAt: resolveValidTimestampMs(item.completedAt),
      durationMs: item.durationMs,
      isRunning: hasRunningToolMessages(item.messages),
    };
  }
  return getMessageTiming(item);
};

const getItemBackendTurnId = (item: TurnGroupableItem): string | undefined => {
  if (item.type === 'tool_summary') {
    for (const msg of item.messages) {
      if (typeof msg.backend_turn_id === 'string' && msg.backend_turn_id.length > 0) {
        return msg.backend_turn_id;
      }
    }
    return undefined;
  }
  if ('backend_turn_id' in item && typeof item.backend_turn_id === 'string' && item.backend_turn_id.length > 0) {
    return item.backend_turn_id;
  }
  return undefined;
};

const getFirstBackendTurnId = (segment: TurnGroupableItem[]): string | undefined => {
  for (const item of segment) {
    const id = getItemBackendTurnId(item);
    if (id) return id;
  }
  return undefined;
};

const getLastBackendTurnId = (parts: TurnSubsegment[]): string | undefined => {
  for (let p = parts.length - 1; p >= 0; p -= 1) {
    const segment = parts[p]!.items;
    for (let i = segment.length - 1; i >= 0; i -= 1) {
      const id = getItemBackendTurnId(segment[i]!);
      if (id) return id;
    }
  }
  return undefined;
};

const splitSegmentCoreAndTips = (segment: TurnGroupableItem[]) => {
  const artifacts = segment.filter((item): item is TurnArtifactItem => item.type === 'artifact');
  const leafItems = segment.filter((item): item is TurnStepLeafItem => item.type !== 'artifact');
  let trailingTipsStart = leafItems.length;
  while (trailingTipsStart > 0 && leafItems[trailingTipsStart - 1]!.type === 'tips') {
    trailingTipsStart -= 1;
  }
  return {
    artifacts,
    leafItems,
    coreLeafItems: leafItems.slice(0, trailingTipsStart),
    trailingTips: leafItems.slice(trailingTipsStart),
  };
};

const endsWithDoubleAssistantText = (coreLeafItems: TurnStepLeafItem[]): boolean =>
  coreLeafItems.length >= 2 &&
  hasVisibleAssistantText(coreLeafItems[coreLeafItems.length - 1]!) &&
  hasVisibleAssistantText(coreLeafItems[coreLeafItems.length - 2]!);

const formatStepsSlice = ({
  steps,
  turnKey,
  isLastTurn,
  hasRunningSteps,
  finalAnswerId,
}: {
  steps: TurnStepLeafItem[];
  turnKey: string;
  isLastTurn: boolean;
  hasRunningSteps: boolean;
  finalAnswerId: string;
}): TurnGroupedItem | undefined => {
  if (steps.length === 0) {
    return undefined;
  }
  const sliceAnchorId = getLeafAnchorId(steps[0]!);
  const aggregatedTiming = aggregateStepTimings(steps.map(getLeafTiming));
  const sliceTimingProps = {
    ...(aggregatedTiming.startedAt !== undefined ? { startedAt: aggregatedTiming.startedAt } : {}),
    ...(aggregatedTiming.completedAt !== undefined ? { completedAt: aggregatedTiming.completedAt } : {}),
    ...(aggregatedTiming.durationMs !== undefined ? { durationMs: aggregatedTiming.durationMs } : {}),
  };
  if (steps.length === 1 && steps[0]!.type === 'tool_summary') {
    return {
      ...steps[0]!,
      turnKey,
      isLastTurn,
      hasRunningSteps,
      finalAnswerId,
      ...sliceTimingProps,
    };
  }
  return {
    type: 'turn_steps',
    id: `turn-steps-${sliceAnchorId}`,
    turnKey,
    steps,
    stepCount: steps.reduce((sum, step) => sum + countStepUnits(step), 0),
    hasRunningSteps,
    sourceMessageIds: steps.flatMap(getLeafSourceMessageIds),
    created_at: getLeafCreatedAt(steps[0]!),
    isLastTurn,
    finalAnswerId,
    ...sliceTimingProps,
  };
};

// Open cards and closed slices share one toggle per answer interval, even across teammates.
const getSpanTurnKey = (slices: StepSubSlice[]): string | undefined => {
  for (const slice of slices) {
    const anchor = slice.steps.find(isNonTextStepItem);
    if (anchor) return getLeafAnchorId(anchor);
  }
  return undefined;
};

const decorateStandaloneToolSummary = (
  item: TurnToolSummaryItem,
  isLastTurn: boolean,
  turnKey: string
): TurnToolSummaryItem => {
  const timing = getLeafTiming(item);
  return {
    ...item,
    turnKey,
    isLastTurn,
    hasRunningSteps: isLeafRunning(item),
    ...(timing.startedAt !== undefined ? { startedAt: timing.startedAt } : {}),
    ...(timing.completedAt !== undefined ? { completedAt: timing.completedAt } : {}),
    ...(timing.durationMs !== undefined ? { durationMs: timing.durationMs } : {}),
  };
};

function processTurnParts(parts: TurnSubsegment[], isLastTurn: boolean): TurnGroupedItem[] {
  if (parts.length === 0) {
    return [];
  }

  const lastPartIndex = parts.length - 1;
  const lastSplit = splitSegmentCoreAndTips(parts[lastPartIndex]!.items);
  const trailingTipsSet = new Set<TurnGroupableItem>(lastSplit.trailingTips);
  const lastCoreLeaf = lastSplit.coreLeafItems[lastSplit.coreLeafItems.length - 1];
  const trailingFinalAnswer = lastCoreLeaf && hasVisibleAssistantText(lastCoreLeaf) ? lastCoreLeaf : undefined;

  const closedSpans: ClosedAnswerSpan[] = [];
  let currentSlices: StepSubSlice[] = [];

  for (let partIdx = 0; partIdx <= lastPartIndex; partIdx += 1) {
    const part = parts[partIdx]!;
    let activeSlice: StepSubSlice = {
      teammateBoundary: part.teammateBoundary,
      rawItems: [],
      steps: [],
      artifacts: [],
    };
    currentSlices.push(activeSlice);

    for (const item of part.items) {
      if (partIdx === lastPartIndex && trailingTipsSet.has(item)) {
        continue;
      }
      if (item.type === 'artifact') {
        activeSlice.rawItems.push(item);
        activeSlice.artifacts.push(item);
        continue;
      }
      if (hasVisibleAssistantText(item) && (item === trailingFinalAnswer || isSubstantiveAssistantAnswer(item))) {
        closedSpans.push({
          subSlices: currentSlices,
          answer: item,
        });
        activeSlice = {
          rawItems: [],
          steps: [],
          artifacts: [],
        };
        currentSlices = [activeSlice];
        continue;
      }
      activeSlice.rawItems.push(item);
      activeSlice.steps.push(item);
    }
  }

  const tailHasActiveContent = currentSlices.some(
    (slice) => Boolean(slice.teammateBoundary) || slice.steps.some(isNonTextStepItem)
  );
  const output: TurnGroupedItem[] = [];

  for (let spanIdx = 0; spanIdx < closedSpans.length; spanIdx += 1) {
    const span = closedSpans[spanIdx]!;
    const spanIsLastTurn = isLastTurn && !tailHasActiveContent && spanIdx === closedSpans.length - 1;
    const spanTurnKey = getSpanTurnKey(span.subSlices);

    for (const slice of span.subSlices) {
      if (slice.teammateBoundary) {
        output.push(slice.teammateBoundary);
      }
      if (
        spanTurnKey !== undefined &&
        slice.steps.some((step) => isNonTextStepItem(step) || hasVisibleAssistantText(step))
      ) {
        const stepItem = formatStepsSlice({
          steps: slice.steps,
          turnKey: spanTurnKey,
          isLastTurn: spanIsLastTurn,
          hasRunningSteps: slice.steps.some(isLeafRunning),
          finalAnswerId: span.answer.id,
        });
        if (stepItem) {
          output.push(stepItem);
        }
        output.push(...slice.artifacts);
      } else {
        output.push(...slice.rawItems);
      }
    }

    output.push(span.answer);
  }

  // A substantive answer starts a new interval, even in an unfinished continuation.
  const pendingTurnKey = closedSpans.length === 0 ? parts[0]!.pendingTurnKey : undefined;
  const tailTurnKey = pendingTurnKey ?? getSpanTurnKey(currentSlices);
  for (const slice of currentSlices) {
    if (slice.teammateBoundary) {
      output.push(slice.teammateBoundary);
    }
    for (const item of slice.rawItems) {
      if (item.type === 'tool_summary') {
        output.push(decorateStandaloneToolSummary(item, isLastTurn, tailTurnKey ?? getLeafAnchorId(item)));
      } else {
        output.push(item);
      }
    }
  }

  output.push(...lastSplit.trailingTips);
  return output;
}

function groupSubsegmentsWithinUserSpan(spanItems: TurnGroupableItem[]): TurnSubsegment[][] {
  const subsegments: TurnSubsegment[] = [{ items: [] }];
  for (const item of spanItems) {
    if (isTeammateTextMessage(item)) {
      subsegments.push({ teammateBoundary: item, items: [] });
      continue;
    }
    subsegments[subsegments.length - 1]!.items.push(item);
  }

  // Drop empty leading subsegment if the span began directly with a teammateMessage
  const normalized =
    subsegments.length > 1 && !subsegments[0]!.teammateBoundary && subsegments[0]!.items.length === 0
      ? subsegments.slice(1)
      : subsegments;

  const logicalTurns: TurnSubsegment[][] = [];
  let index = 0;

  while (index < normalized.length) {
    let matchedEnd = index;
    let candidateEnd = index;

    for (let nextIndex = index + 1; nextIndex < normalized.length; nextIndex += 1) {
      const prefixChain = normalized.slice(index, nextIndex);
      const prevSub = normalized[nextIndex - 1]!;
      const nextSub = normalized[nextIndex]!;

      const prevTurnId = getLastBackendTurnId(prefixChain);
      const nextTurnId = getFirstBackendTurnId(nextSub.items);
      if (prevTurnId && nextTurnId && prevTurnId !== nextTurnId) {
        break;
      }

      const explicitSameTurn = Boolean(prevTurnId && nextTurnId && prevTurnId === nextTurnId);
      const prevCore = splitSegmentCoreAndTips(prevSub.items).coreLeafItems;
      if (prevCore.length === 0 || (!explicitSameTurn && !prevCore.some(isNonTextStepItem))) {
        break;
      }
      if (!explicitSameTurn && endsWithDoubleAssistantText(prevCore)) {
        break;
      }

      const nextCore = splitSegmentCoreAndTips(nextSub.items).coreLeafItems;
      if (nextCore.length === 0) {
        break;
      }
      if (!explicitSameTurn && !nextCore.some(isNonTextStepItem)) {
        break;
      }

      candidateEnd = nextIndex;
      if (hasVisibleAssistantText(nextCore[nextCore.length - 1]!)) {
        matchedEnd = nextIndex;
      }
    }

    const parts = normalized.slice(index, matchedEnd + 1);
    logicalTurns.push(parts);
    index = matchedEnd + 1;

    // Until the follow-up has an answer, preserve the preceding group's layout.
    // Only its toggle key crosses the boundary, stopping at substantive answers.
    if (candidateEnd > matchedEnd) {
      let key = parts[0]!.pendingTurnKey;
      for (const part of parts) {
        for (const item of part.items) {
          if (item.type === 'artifact') continue;
          if (isSubstantiveAssistantAnswer(item)) key = undefined;
          else if (key === undefined && isNonTextStepItem(item)) key = getLeafAnchorId(item);
        }
      }
      normalized[index]!.pendingTurnKey = key;
    }
  }

  return logicalTurns;
}

export function groupTurnSteps(items: TurnGroupableItem[]): TurnGroupedItem[] {
  if (items.length === 0) {
    return [];
  }

  const userSpans: Array<{ userBoundary?: TurnGroupableItem; spanItems: TurnGroupableItem[] }> = [{ spanItems: [] }];
  for (const item of items) {
    if (isUserBoundaryItem(item)) {
      userSpans.push({ userBoundary: item, spanItems: [] });
      continue;
    }
    userSpans[userSpans.length - 1]!.spanItems.push(item);
  }

  const allLogicalTurns: Array<{ userBoundary?: TurnGroupableItem; parts: TurnSubsegment[] }> = [];
  for (const span of userSpans) {
    if (!span.userBoundary && span.spanItems.length === 0 && userSpans.length > 1) {
      continue;
    }
    if (span.spanItems.length === 0) {
      allLogicalTurns.push({ userBoundary: span.userBoundary, parts: [{ items: [] }] });
      continue;
    }
    const turnsInSpan = groupSubsegmentsWithinUserSpan(span.spanItems);
    turnsInSpan.forEach((parts, idx) => {
      allLogicalTurns.push({
        userBoundary: idx === 0 ? span.userBoundary : undefined,
        parts,
      });
    });
  }

  const lastTurnIndex = allLogicalTurns.length - 1;
  const output: TurnGroupedItem[] = [];

  for (let i = 0; i < allLogicalTurns.length; i += 1) {
    const { userBoundary, parts } = allLogicalTurns[i]!;
    const isLastTurn = i === lastTurnIndex;
    if (userBoundary) {
      output.push(userBoundary);
    }
    output.push(...processTurnParts(parts, isLastTurn));
  }

  return output;
}

/**
 * Collect IDs of top-level assistant text items that are followed by at least one
 * non-text step (tool/thinking/file summary/turn_steps) in the same turn segment.
 * These are intermediate progress texts not yet folded into a `turn_steps` container
 * (e.g. while a following tool is still executing before any final answer arrives).
 */
export function collectTopLevelProgressTextIds(items: readonly TurnGroupedItem[]): Set<string> {
  const ids = new Set<string>();
  let sawLaterStepInTurn = false;

  for (let i = items.length - 1; i >= 0; i -= 1) {
    const item = items[i]!;
    if (item.type === 'artifact' || item.type === 'tips') {
      continue;
    }
    if (item.type === 'turn_steps') {
      sawLaterStepInTurn = true;
      continue;
    }
    if (isTurnBoundaryItem(item)) {
      sawLaterStepInTurn = false;
      continue;
    }
    if (isNonTextStepItem(item)) {
      sawLaterStepInTurn = true;
      continue;
    }
    if (isSubstantiveAssistantAnswer(item)) {
      sawLaterStepInTurn = false;
      continue;
    }
    if (sawLaterStepInTurn && hasVisibleAssistantText(item)) {
      ids.add(item.id);
    }
  }

  return ids;
}

// ---------------------------------------------------------------------------
// Per-conversation user toggle memory store (M5-003 simplified state machine)
// ---------------------------------------------------------------------------

const userToggledByConversation = new Map<string, Map<string, boolean>>();
const turnStepsListeners = new Set<() => void>();
let turnStepsStateVersion = 0;

const notifyTurnStepsListeners = (): void => {
  turnStepsStateVersion += 1;
  turnStepsListeners.forEach((listener) => listener());
};

export const subscribeTurnStepsState = (listener: () => void): (() => void) => {
  turnStepsListeners.add(listener);
  return () => {
    turnStepsListeners.delete(listener);
  };
};

export const getTurnStepsStateVersion = (): number => turnStepsStateVersion;

export function resolveTurnStepExpanded({
  conversationId,
  turnKey,
  isActiveRunningTurn,
}: {
  conversationId?: string;
  turnKey?: string;
  isActiveRunningTurn: boolean;
}): boolean {
  if (isActiveRunningTurn) {
    return true;
  }
  if (!conversationId || !turnKey) {
    return false;
  }
  return userToggledByConversation.get(conversationId)?.get(turnKey) === true;
}

export function setTurnStepUserToggled(conversationId: string, turnKey: string, expanded: boolean): void {
  if (!conversationId || !turnKey) {
    return;
  }
  let turnMap = userToggledByConversation.get(conversationId);
  if (!turnMap) {
    turnMap = new Map<string, boolean>();
    userToggledByConversation.set(conversationId, turnMap);
  }
  if (turnMap.get(turnKey) === expanded) {
    return;
  }
  turnMap.set(turnKey, expanded);
  notifyTurnStepsListeners();
}

export function clearConversationTurnStepsState(conversationId: string): void {
  if (!conversationId) {
    return;
  }
  if (userToggledByConversation.delete(conversationId)) {
    notifyTurnStepsListeners();
  }
}

export function resetTurnStepsStateForTests(): void {
  userToggledByConversation.clear();
  notifyTurnStepsListeners();
}
