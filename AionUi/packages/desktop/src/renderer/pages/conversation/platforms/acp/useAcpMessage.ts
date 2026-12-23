/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { ipcBridge } from '@/common';
import {
  isEmptyTextCloseFrame,
  isErrorTipMessage,
  normalizeTextMessageContent,
  transformMessage,
} from '@/common/chat/chatLib';
import type { AvailableCommand, TMessage } from '@/common/chat/chatLib';
import {
  extractAuthoritativeAutoIdleResetReceipt,
  isAuthoritativeTeamSystemMessage,
} from '@/common/chat/teamSystemNotice';
import { mapAcpCommandsToSlashCommands } from '@/common/chat/slash/acpMapping';
import type { SlashCommandItem } from '@/common/chat/slash/types';
import type { IResponseMessage } from '@/common/adapter/ipcBridge';
import type { TokenUsageBreakdown, TokenUsageData } from '@/common/config/storage';
import { useMergeLiveMessage } from '@/renderer/pages/conversation/Messages/hooks';
import { logStreamTerminalObserved } from '@/renderer/pages/conversation/runtime/useConversationRuntimeView';
import { getConversationOrNull } from '@/renderer/pages/conversation/utils/conversationCache';
import { isConversationProcessing } from '@/renderer/pages/conversation/utils/conversationRuntime';
import { beginConversationTurn, endConversationTurn } from '@/renderer/pages/conversation/utils/conversationTurnClock';
import { ensureConversationRuntime } from '@/renderer/pages/conversation/utils/ensureConversationRuntime';
import type { ThoughtData } from '@/renderer/components/chat/ThoughtDisplay';
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';

export type UseAcpMessageReturn = {
  thought: ThoughtData;
  setThought: React.Dispatch<React.SetStateAction<ThoughtData>>;
  running: boolean;
  hasHydratedRunningState: boolean;
  acpStatus: 'connecting' | 'connected' | 'authenticated' | 'session_active' | 'disconnected' | 'error' | null;
  aiProcessing: boolean;
  setAiProcessing: React.Dispatch<React.SetStateAction<boolean>>;
  /**
   * Absolute start timestamp (ms) of the in-flight turn, persisted per
   * conversation so the elapsed indicator survives conversation switches.
   * Null when no turn is running.
   */
  turnStartedAtMs: number | null;
  resetState: () => void;
  tokenUsage: TokenUsageData | null;
  context_limit: number;
  hasThinkingMessage: boolean;
  slashCommands: SlashCommandItem[];
  fetchSlashCommands: () => void;
};

const BREAKDOWN_KEYS = [
  'input_tokens',
  'output_tokens',
  'thought_tokens',
  'cached_read_tokens',
  'cached_write_tokens',
] as const;

/**
 * Convert an ACP UsageUpdate payload (live acp_context_usage frame or
 * GET /usage snapshot — same shape) into TokenUsageData. Per-turn counters
 * ride under `_meta`; cost is the agent's cumulative session cost.
 */
export function tokenUsageFromAcpUsage(data: {
  used: number;
  cost?: { amount: number; currency: string };
  _meta?: Record<string, unknown>;
}): TokenUsageData {
  const usage: TokenUsageData = { total_tokens: data.used };
  if (data.cost && typeof data.cost.amount === 'number' && data.cost.amount > 0) {
    usage.cost = { amount: data.cost.amount, currency: data.cost.currency || 'USD' };
  }
  if (data._meta) {
    const breakdown: TokenUsageBreakdown = {};
    for (const key of BREAKDOWN_KEYS) {
      const value = data._meta[key];
      if (typeof value === 'number' && value >= 0) {
        breakdown[key] = value;
      }
    }
    if (Object.keys(breakdown).length > 0) {
      usage.breakdown = breakdown;
    }
    if (typeof data._meta.source === 'string' && data._meta.source.length > 0) {
      usage.source = data._meta.source;
    }
    if (typeof data._meta.estimated === 'boolean') {
      usage.estimated = data._meta.estimated;
    } else if (usage.source === 'local_projected') {
      usage.estimated = true;
    }
  }
  return usage;
}

const slashCommandsInFlight = new Map<string, Promise<SlashCommandItem[]>>();

function fetchAcpSlashCommands(conversation_id: string): Promise<SlashCommandItem[]> {
  const existing = slashCommandsInFlight.get(conversation_id);
  if (existing) return existing;

  const promise = ipcBridge.conversation.getSlashCommands
    .invoke({ conversation_id })
    .then((result) => {
      if (!result || !Array.isArray(result) || result.length === 0) return [];
      return mapAcpCommandsToSlashCommands(result);
    })
    .finally(() => {
      if (slashCommandsInFlight.get(conversation_id) === promise) {
        slashCommandsInFlight.delete(conversation_id);
      }
    });
  slashCommandsInFlight.set(conversation_id, promise);
  return promise;
}

function readFiniteNonNegativeInt(raw: unknown): number | undefined {
  return typeof raw === 'number' && Number.isFinite(raw) && raw >= 0 ? Math.trunc(raw) : undefined;
}

function readPositiveIntOrNull(raw: unknown): number | null {
  return typeof raw === 'number' && Number.isFinite(raw) && raw > 0 ? Math.trunc(raw) : null;
}

function readOptionalTrimmedString(raw: unknown): string | undefined {
  if (typeof raw !== 'string') return undefined;
  const trimmed = raw.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

type TrackedUsageOwnership = {
  frameEpoch?: number;
  firstCreatedAtMs?: number;
  lastCreatedAtMs?: number;
  reconnectSeq: number;
  observedAfterResetSeq: number;
  finished?: boolean;
};

type LastAcceptedUsageSource = {
  kind: 'live' | 'snapshot';
  turnId?: string;
  sessionId?: string;
  frameEpoch?: number;
  createdAtMs?: number;
  reconnectSeq: number;
  observedAfterResetSeq: number;
};

type UnmatchedLiveReset = {
  seq: number;
  hasResetFrame: boolean;
  matchedAutoIdleMs: number | null;
};

type OwnershipClassification = 'pre_reset' | 'post_reset' | 'ambiguous';

type UsageSnapshotPayload = {
  used?: number;
  size?: number | null;
  reset?: boolean;
  cost?: { amount: number; currency: string };
  _meta?: Record<string, unknown>;
} | null;

function classifyUsageOwnership(
  meta: Pick<
    TrackedUsageOwnership,
    'frameEpoch' | 'firstCreatedAtMs' | 'lastCreatedAtMs' | 'reconnectSeq' | 'observedAfterResetSeq'
  >,
  params: {
    source: 'in_band_reset_frame' | 'team_system_notice' | 'out_of_band_props';
    incomingEpoch?: number;
    boundaryMs: number | null;
    reconnectBoundarySeq: number | null;
    resetSeqBefore?: number;
  }
): OwnershipClassification {
  if (params.incomingEpoch !== undefined && meta.frameEpoch !== undefined) {
    return meta.frameEpoch < params.incomingEpoch ? 'pre_reset' : 'post_reset';
  }
  if (params.boundaryMs !== null) {
    if (meta.lastCreatedAtMs !== undefined && meta.lastCreatedAtMs < params.boundaryMs) {
      return 'pre_reset';
    }
    if (meta.firstCreatedAtMs !== undefined && meta.firstCreatedAtMs >= params.boundaryMs) {
      return 'post_reset';
    }
  }
  if (params.reconnectBoundarySeq !== null && meta.reconnectSeq < params.reconnectBoundarySeq) {
    return 'pre_reset';
  }
  if (params.source === 'in_band_reset_frame') {
    return 'pre_reset';
  }
  if (params.resetSeqBefore !== undefined && meta.observedAfterResetSeq >= params.resetSeqBefore) {
    return 'post_reset';
  }
  return 'ambiguous';
}

function mergeOwnershipMeta(
  existing: TrackedUsageOwnership | undefined,
  update: {
    frameEpoch?: number;
    createdAtMs?: number;
    reconnectSeq: number;
    observedAfterResetSeq: number;
    finished?: boolean;
  }
): TrackedUsageOwnership {
  const createdAt =
    typeof update.createdAtMs === 'number' && Number.isFinite(update.createdAtMs) ? update.createdAtMs : undefined;
  const firstCreatedAtMs =
    existing?.firstCreatedAtMs !== undefined && createdAt !== undefined
      ? Math.min(existing.firstCreatedAtMs, createdAt)
      : (existing?.firstCreatedAtMs ?? createdAt);
  const lastCreatedAtMs =
    existing?.lastCreatedAtMs !== undefined && createdAt !== undefined
      ? Math.max(existing.lastCreatedAtMs, createdAt)
      : (existing?.lastCreatedAtMs ?? createdAt);
  const frameEpoch =
    existing?.frameEpoch !== undefined && update.frameEpoch !== undefined
      ? Math.max(existing.frameEpoch, update.frameEpoch)
      : (update.frameEpoch ?? existing?.frameEpoch);
  return {
    ...(frameEpoch !== undefined ? { frameEpoch } : {}),
    ...(firstCreatedAtMs !== undefined ? { firstCreatedAtMs } : {}),
    ...(lastCreatedAtMs !== undefined ? { lastCreatedAtMs } : {}),
    // Keep the earliest reconnect generation at which this turn/session was observed:
    // a pre-disconnect turn cannot become post-reset via a late frame after reconnect.
    reconnectSeq: existing ? Math.min(existing.reconnectSeq, update.reconnectSeq) : update.reconnectSeq,
    observedAfterResetSeq: existing
      ? Math.max(existing.observedAfterResetSeq, update.observedAfterResetSeq)
      : update.observedAfterResetSeq,
    finished: existing?.finished || update.finished || undefined,
  };
}

export const useAcpMessage = (
  conversation_id: string,
  options?: {
    skipWarmup?: boolean;
    prepareRuntime?: () => Promise<void>;
    contextResetEpoch?: number;
    lastAutoIdleResetAtMs?: number | null;
    teamSnapshotSeq?: number;
  }
): UseAcpMessageReturn => {
  const mergeLiveMessage = useMergeLiveMessage();
  const [running, setRunning] = useState(false);
  const [hasHydratedRunningState, setHasHydratedRunningState] = useState(false);
  const [thought, setThought] = useState<ThoughtData>({
    description: '',
    subject: '',
  });
  const [acpStatus, setAcpStatus] = useState<
    'connecting' | 'connected' | 'authenticated' | 'session_active' | 'disconnected' | 'error' | null
  >(null);
  const [aiProcessing, setAiProcessing] = useState(false); // New loading state for AI response
  // Turn start origin for the elapsed indicator; backed by the module-level
  // conversation turn clock so it survives unmount on conversation switches.
  const [turnStartedAtMs, setTurnStartedAtMs] = useState<number | null>(null);
  // Monotonic counters guarding usage hydration against out-of-order responses:
  // - `liveUsageSeqRef` bumps on every live `acp_context_usage` WS frame;
  // - `usageResetSeqRef` bumps on every reset (`{ reset: true }`) so no request
  //   started before a reset can backfill stale `used`, `size`, `breakdown`, or `cost`;
  // - `usageStateSeqRef` bumps on both live frames and accepted `getUsage`
  //   resolutions so slower `getConversation` snapshots never clobber fresher state.
  const liveUsageSeqRef = useRef(0);
  const usageResetSeqRef = useRef(0);
  const usageStateSeqRef = useRef(0);
  const resetEventSeqRef = useRef(0);
  const latestLiveResetSeqRef = useRef(0);
  const latestStreamActivitySeqRef = useRef(0);
  const reconnectSeqRef = useRef(0);
  // First WS reconnect generation whose team snapshot / reset confirmation has not yet
  // been consumed. Subsequent consecutive reconnects before confirmation do NOT advance
  // this boundary, so live turns observed after reconnect #1 are classified as ambiguous
  // (reconciled via /usage) instead of being misclassified as pre-reset and blacklisted.
  const pendingReconnectBoundaryGenRef = useRef<number | null>(null);
  const unmountedRef = useRef(false);
  const trackedUsageConversationIdRef = useRef(conversation_id);
  const currentContextResetEpochRef = useRef<number | undefined>(readFiniteNonNegativeInt(options?.contextResetEpoch));
  const currentTeamSnapshotSeqRef = useRef<number | undefined>(readFiniteNonNegativeInt(options?.teamSnapshotSeq));
  const initialAutoIdleResetAtMs = readPositiveIntOrNull(options?.lastAutoIdleResetAtMs);
  const lastAutoIdleResetAtMsRef = useRef<number | null>(initialAutoIdleResetAtMs);
  const handledAutoIdleResetAtMsRef = useRef<number | null>(initialAutoIdleResetAtMs);
  const resetBoundaryMsRef = useRef<number | null>(initialAutoIdleResetAtMs);
  const activeTurnsRef = useRef<Map<string, TrackedUsageOwnership>>(new Map());
  const staleEpochTurnIdsRef = useRef<Set<string>>(new Set());
  const activeSessionsRef = useRef<Map<string, TrackedUsageOwnership>>(new Map());
  const staleEpochSessionIdsRef = useRef<Set<string>>(new Set());
  const unmatchedLiveResetsRef = useRef<UnmatchedLiveReset[]>([]);
  const lastOutOfBandResetRef = useRef<{ seq: number; activitySeq: number; hasResetFrame: boolean } | null>(null);
  const lastAcceptedUsageRef = useRef<LastAcceptedUsageSource | null>(null);
  const [tokenUsage, setTokenUsage] = useState<TokenUsageData | null>(null);
  const [context_limit, setContextLimit] = useState<number>(0);

  useEffect(() => {
    unmountedRef.current = false;
    return () => {
      unmountedRef.current = true;
    };
  }, []);

  useEffect(() => {
    const unsub = ipcBridge.realtime?.reconnected?.on(() => {
      const nextGen = reconnectSeqRef.current + 1;
      reconnectSeqRef.current = nextGen;
      if (pendingReconnectBoundaryGenRef.current === null) {
        pendingReconnectBoundaryGenRef.current = nextGen;
      }
    });
    return () => {
      unsub?.();
    };
  }, []);

  const recordActiveTurn = useCallback(
    (
      turnId: string | undefined,
      update: {
        frameEpoch?: number;
        createdAtMs?: number;
        finished?: boolean;
      }
    ) => {
      if (!turnId || staleEpochTurnIdsRef.current.has(turnId)) return;
      const prev = activeTurnsRef.current.get(turnId);
      activeTurnsRef.current.set(
        turnId,
        mergeOwnershipMeta(prev, {
          ...update,
          reconnectSeq: reconnectSeqRef.current,
          observedAfterResetSeq: latestLiveResetSeqRef.current,
        })
      );
    },
    []
  );

  const recordActiveSession = useCallback(
    (
      sessionId: string | undefined,
      update: {
        frameEpoch?: number;
        createdAtMs?: number;
      }
    ) => {
      if (!sessionId || staleEpochSessionIdsRef.current.has(sessionId)) return;
      const prev = activeSessionsRef.current.get(sessionId);
      activeSessionsRef.current.set(
        sessionId,
        mergeOwnershipMeta(prev, {
          ...update,
          reconnectSeq: reconnectSeqRef.current,
          observedAfterResetSeq: latestLiveResetSeqRef.current,
        })
      );
    },
    []
  );

  const advanceResetBoundaryMs = useCallback((boundaryMs: number | null | undefined) => {
    const normalizedBoundary = readPositiveIntOrNull(boundaryMs);
    if (normalizedBoundary !== null) {
      resetBoundaryMsRef.current =
        resetBoundaryMsRef.current === null
          ? normalizedBoundary
          : Math.max(resetBoundaryMsRef.current, normalizedBoundary);
    }
  }, []);

  const applyUsageSnapshot = useCallback(
    (
      usage: UsageSnapshotPayload,
      context: {
        targetConversationId: string;
        liveUsageSeqAtStart: number;
        resetSeqAtStart: number;
        allowResetTrigger: boolean;
      }
    ) => {
      if (unmountedRef.current || trackedUsageConversationIdRef.current !== context.targetConversationId) {
        return;
      }
      // Reject ALL backfill (including `size`, `breakdown`, `cost`) if a
      // context reset occurred after this request was initiated.
      if (usageResetSeqRef.current !== context.resetSeqAtStart) {
        return;
      }
      const usageMeta = usage?._meta;
      const snapshotEpoch = readFiniteNonNegativeInt(usageMeta?.context_reset_epoch);
      if (
        snapshotEpoch !== undefined &&
        currentContextResetEpochRef.current !== undefined &&
        snapshotEpoch < currentContextResetEpochRef.current
      ) {
        return;
      }
      const snapshotSessionId =
        readOptionalTrimmedString(usageMeta?.session_id) ?? readOptionalTrimmedString(usageMeta?.backend_session_id);
      if (snapshotSessionId && staleEpochSessionIdsRef.current.has(snapshotSessionId)) {
        return;
      }
      const size = usage && typeof usage.size === 'number' && usage.size > 0 && !usage.reset ? usage.size : 0;
      if (liveUsageSeqRef.current !== context.liveUsageSeqAtStart) {
        if (size > 0) {
          setContextLimit((prev) => (prev > 0 ? prev : size));
        }
        return;
      }
      usageStateSeqRef.current += 1;
      if (usage?.reset === true) {
        if (context.allowResetTrigger) {
          liveUsageSeqRef.current += 1;
          usageResetSeqRef.current += 1;
          lastAcceptedUsageRef.current = null;
          setTokenUsage(null);
          setContextLimit(0);
        }
        return;
      }
      if (!usage) {
        lastAcceptedUsageRef.current = null;
        setTokenUsage(null);
        setContextLimit(size);
        return;
      }
      if (snapshotSessionId) {
        recordActiveSession(snapshotSessionId, { frameEpoch: snapshotEpoch });
      }
      lastAcceptedUsageRef.current = {
        kind: 'snapshot',
        sessionId: snapshotSessionId,
        frameEpoch: snapshotEpoch,
        reconnectSeq: reconnectSeqRef.current,
        observedAfterResetSeq: latestLiveResetSeqRef.current,
      };
      if (typeof usage.used !== 'number' || usage.used <= 0) {
        const meta = tokenUsageFromAcpUsage({
          used: 0,
          cost: usage.cost,
          _meta: usage._meta,
        });
        setTokenUsage(
          meta.breakdown || meta.cost || meta.source !== undefined || meta.estimated !== undefined ? meta : null
        );
        setContextLimit(size);
        return;
      }
      setTokenUsage(tokenUsageFromAcpUsage({ ...usage, used: usage.used }));
      setContextLimit(size);
    },
    [recordActiveSession]
  );

  const refetchAuthoritativeUsage = useCallback(
    (targetConversationId: string) => {
      const getter = ipcBridge.conversation?.getUsage?.invoke;
      if (!getter) return;
      const liveUsageSeqAtStart = liveUsageSeqRef.current;
      const resetSeqAtStart = usageResetSeqRef.current;
      void getter({ conversation_id: targetConversationId })
        .then((usage) => {
          applyUsageSnapshot(usage, {
            targetConversationId,
            liveUsageSeqAtStart,
            resetSeqAtStart,
            allowResetTrigger: false,
          });
        })
        .catch(() => {});
    },
    [applyUsageSnapshot]
  );

  const applyContextReset = useCallback(
    (params: {
      source: 'in_band_reset_frame' | 'team_system_notice' | 'out_of_band_props';
      incomingEpoch?: number;
      boundaryMs?: number | null;
      resetSeqBefore?: number;
    }) => {
      const normalizedBoundary = readPositiveIntOrNull(params.boundaryMs);
      advanceResetBoundaryMs(normalizedBoundary);

      const effectiveBoundary = normalizedBoundary ?? resetBoundaryMsRef.current;
      const reconnectBoundarySeq = pendingReconnectBoundaryGenRef.current;
      const classifyParams = {
        source: params.source,
        incomingEpoch: params.incomingEpoch,
        boundaryMs: effectiveBoundary,
        reconnectBoundarySeq,
        resetSeqBefore: params.resetSeqBefore,
      };

      let hasAmbiguousActive = false;
      for (const [turnId, meta] of Array.from(activeTurnsRef.current.entries())) {
        const verdict = classifyUsageOwnership(meta, classifyParams);
        if (verdict === 'pre_reset') {
          staleEpochTurnIdsRef.current.add(turnId);
          activeTurnsRef.current.delete(turnId);
        } else if (verdict === 'ambiguous') {
          hasAmbiguousActive = true;
        }
      }

      for (const [sessionId, meta] of Array.from(activeSessionsRef.current.entries())) {
        const verdict = classifyUsageOwnership(meta, classifyParams);
        if (verdict === 'pre_reset') {
          staleEpochSessionIdsRef.current.add(sessionId);
          activeSessionsRef.current.delete(sessionId);
        } else if (verdict === 'ambiguous') {
          hasAmbiguousActive = true;
        }
      }

      const lastUsage = lastAcceptedUsageRef.current;
      let lastUsageVerdict: OwnershipClassification = 'pre_reset';
      if (lastUsage) {
        const turnMeta = lastUsage.turnId ? activeTurnsRef.current.get(lastUsage.turnId) : undefined;
        const sessionMeta = lastUsage.sessionId ? activeSessionsRef.current.get(lastUsage.sessionId) : undefined;
        const combinedReconnectSeq = Math.min(
          lastUsage.reconnectSeq,
          turnMeta?.reconnectSeq ?? lastUsage.reconnectSeq,
          sessionMeta?.reconnectSeq ?? lastUsage.reconnectSeq
        );
        const combinedMeta: TrackedUsageOwnership = {
          frameEpoch: lastUsage.frameEpoch ?? turnMeta?.frameEpoch ?? sessionMeta?.frameEpoch,
          firstCreatedAtMs: turnMeta?.firstCreatedAtMs ?? sessionMeta?.firstCreatedAtMs ?? lastUsage.createdAtMs,
          lastCreatedAtMs: turnMeta?.lastCreatedAtMs ?? sessionMeta?.lastCreatedAtMs ?? lastUsage.createdAtMs,
          reconnectSeq: combinedReconnectSeq,
          observedAfterResetSeq: Math.max(
            lastUsage.observedAfterResetSeq,
            turnMeta?.observedAfterResetSeq ?? 0,
            sessionMeta?.observedAfterResetSeq ?? 0
          ),
        };
        if (
          (lastUsage.turnId && staleEpochTurnIdsRef.current.has(lastUsage.turnId)) ||
          (lastUsage.sessionId && staleEpochSessionIdsRef.current.has(lastUsage.sessionId))
        ) {
          lastUsageVerdict = 'pre_reset';
        } else {
          lastUsageVerdict = classifyUsageOwnership(combinedMeta, classifyParams);
        }
        if (lastUsageVerdict === 'ambiguous' && lastUsage.kind === 'live') {
          hasAmbiguousActive = true;
        }
      }

      if (params.source !== 'in_band_reset_frame') {
        pendingReconnectBoundaryGenRef.current = null;
      }

      // Always bump usageResetSeqRef so in-flight pre-reset HTTP fetches cannot backfill.
      usageResetSeqRef.current += 1;

      if (lastUsage && lastUsageVerdict === 'post_reset') {
        // Usage currently displayed already belongs to the post-reset epoch; keep it intact.
        return;
      }

      liveUsageSeqRef.current += 1;
      usageStateSeqRef.current += 1;
      lastAcceptedUsageRef.current = null;
      setTokenUsage(null);
      setContextLimit(0);

      if (params.source !== 'in_band_reset_frame' && hasAmbiguousActive) {
        // Ownership of an in-flight turn (e.g. real stream_relay.rs frame arriving
        // after reconnect before delayed GET /teams/{id} resolved) could not be
        // uniquely proven pre-reset. We intentionally did NOT blacklist it and now
        // reconcile against the backend's authoritative /usage endpoint.
        refetchAuthoritativeUsage(trackedUsageConversationIdRef.current);
      }
    },
    [advanceResetBoundaryMs, refetchAuthoritativeUsage]
  );

  const handleAuthoritativeAutoIdleNotice = useCallback(
    (resetAtMs: number) => {
      const normalizedMs = readPositiveIntOrNull(resetAtMs);
      if (normalizedMs === null) return;
      if (handledAutoIdleResetAtMsRef.current !== null && normalizedMs <= handledAutoIdleResetAtMsRef.current) {
        // Duplicate or older auto-idle notice for an already-handled reset — do NOT clobber active turn.
        return;
      }

      handledAutoIdleResetAtMsRef.current = normalizedMs;
      advanceResetBoundaryMs(normalizedMs);

      // Coalesce with an already-applied in-band `acp_context_usage { reset: true }`
      // for the same reset so a new turn started immediately after `reset: true` is
      // never wiped or blacklisted.
      const pendingWithoutAutoIdle = unmatchedLiveResetsRef.current.find((entry) => entry.matchedAutoIdleMs === null);
      if (pendingWithoutAutoIdle) {
        pendingWithoutAutoIdle.matchedAutoIdleMs = normalizedMs;
        // Still retire any explicitly pre-boundary turns/sessions without touching post-reset turns.
        for (const [turnId, meta] of Array.from(activeTurnsRef.current.entries())) {
          if (meta.lastCreatedAtMs !== undefined && meta.lastCreatedAtMs < normalizedMs) {
            staleEpochTurnIdsRef.current.add(turnId);
            activeTurnsRef.current.delete(turnId);
          }
        }
        for (const [sessionId, meta] of Array.from(activeSessionsRef.current.entries())) {
          if (meta.lastCreatedAtMs !== undefined && meta.lastCreatedAtMs < normalizedMs) {
            staleEpochSessionIdsRef.current.add(sessionId);
            activeSessionsRef.current.delete(sessionId);
          }
        }
        return;
      }

      const seq = ++resetEventSeqRef.current;
      latestLiveResetSeqRef.current = seq;
      unmatchedLiveResetsRef.current.push({
        seq,
        hasResetFrame: false,
        matchedAutoIdleMs: normalizedMs,
      });
      applyContextReset({
        source: 'team_system_notice',
        boundaryMs: normalizedMs,
      });
    },
    [advanceResetBoundaryMs, applyContextReset]
  );

  useEffect(() => {
    const incomingEpoch = readFiniteNonNegativeInt(options?.contextResetEpoch);
    const incomingAutoIdleMs = readPositiveIntOrNull(options?.lastAutoIdleResetAtMs);
    const incomingSnapshotSeq = readFiniteNonNegativeInt(options?.teamSnapshotSeq);

    if (trackedUsageConversationIdRef.current !== conversation_id) {
      trackedUsageConversationIdRef.current = conversation_id;
      currentContextResetEpochRef.current = incomingEpoch;
      currentTeamSnapshotSeqRef.current = incomingSnapshotSeq;
      lastAutoIdleResetAtMsRef.current = incomingAutoIdleMs;
      handledAutoIdleResetAtMsRef.current = incomingAutoIdleMs;
      resetBoundaryMsRef.current = incomingAutoIdleMs;
      pendingReconnectBoundaryGenRef.current = null;
      activeTurnsRef.current.clear();
      staleEpochTurnIdsRef.current.clear();
      activeSessionsRef.current.clear();
      staleEpochSessionIdsRef.current.clear();
      unmatchedLiveResetsRef.current = [];
      lastOutOfBandResetRef.current = null;
      lastAcceptedUsageRef.current = null;
      latestLiveResetSeqRef.current = 0;
      latestStreamActivitySeqRef.current = 0;
      return;
    }

    let snapshotAdvanced = false;
    if (incomingSnapshotSeq !== undefined) {
      const prevSnapshotSeq = currentTeamSnapshotSeqRef.current;
      if (prevSnapshotSeq === undefined) {
        currentTeamSnapshotSeqRef.current = incomingSnapshotSeq;
        if (incomingSnapshotSeq > 0) {
          snapshotAdvanced = true;
        }
      } else if (incomingSnapshotSeq > prevSnapshotSeq) {
        currentTeamSnapshotSeqRef.current = incomingSnapshotSeq;
        snapshotAdvanced = true;
      } else if (incomingSnapshotSeq < prevSnapshotSeq) {
        currentTeamSnapshotSeqRef.current = incomingSnapshotSeq;
      }
    }

    let epochAdvancedBy = 0;
    if (incomingEpoch !== undefined) {
      const prevEpoch = currentContextResetEpochRef.current;
      if (prevEpoch === undefined) {
        currentContextResetEpochRef.current = incomingEpoch;
        if (incomingEpoch > 0) {
          epochAdvancedBy = incomingEpoch;
        }
      } else if (incomingEpoch > prevEpoch) {
        epochAdvancedBy = incomingEpoch - prevEpoch;
        currentContextResetEpochRef.current = incomingEpoch;
      }
    }

    const alreadyHandledAutoIdle =
      incomingAutoIdleMs !== null &&
      handledAutoIdleResetAtMsRef.current !== null &&
      incomingAutoIdleMs <= handledAutoIdleResetAtMsRef.current;
    let autoIdleAdvanced = incomingAutoIdleMs !== null && !alreadyHandledAutoIdle;
    const snapshotConfirmedReset = epochAdvancedBy > 0 || autoIdleAdvanced;

    if (incomingAutoIdleMs !== null) {
      lastAutoIdleResetAtMsRef.current = incomingAutoIdleMs;
    } else if (options?.lastAutoIdleResetAtMs === null) {
      lastAutoIdleResetAtMsRef.current = null;
    }

    // Deduplicate against already-applied in-band live reset signals (acp_context_usage{reset:true}
    // and/or team_system context_reset notice) for the same reset event.
    if (incomingAutoIdleMs !== null && alreadyHandledAutoIdle) {
      const matchIdx = unmatchedLiveResetsRef.current.findIndex(
        (entry) => entry.matchedAutoIdleMs === incomingAutoIdleMs
      );
      if (matchIdx >= 0) {
        unmatchedLiveResetsRef.current.splice(matchIdx, 1);
        if (epochAdvancedBy > 0) {
          epochAdvancedBy -= 1;
        }
      }
    }

    while (epochAdvancedBy > 0 && unmatchedLiveResetsRef.current.length > 0) {
      const consumed = unmatchedLiveResetsRef.current.shift()!;
      epochAdvancedBy -= 1;
      if (autoIdleAdvanced && incomingAutoIdleMs !== null && consumed.matchedAutoIdleMs === null) {
        handledAutoIdleResetAtMsRef.current = incomingAutoIdleMs;
        advanceResetBoundaryMs(incomingAutoIdleMs);
        autoIdleAdvanced = false;
      }
    }

    if (autoIdleAdvanced && incomingAutoIdleMs !== null && incomingEpoch === undefined) {
      const idx = unmatchedLiveResetsRef.current.findIndex((entry) => entry.matchedAutoIdleMs === null);
      if (idx >= 0) {
        unmatchedLiveResetsRef.current.splice(idx, 1);
        handledAutoIdleResetAtMsRef.current = incomingAutoIdleMs;
        advanceResetBoundaryMs(incomingAutoIdleMs);
        autoIdleAdvanced = false;
      }
    }

    if (epochAdvancedBy > 0 || autoIdleAdvanced) {
      if (incomingAutoIdleMs !== null) {
        handledAutoIdleResetAtMsRef.current =
          handledAutoIdleResetAtMsRef.current === null
            ? incomingAutoIdleMs
            : Math.max(handledAutoIdleResetAtMsRef.current, incomingAutoIdleMs);
      }
      const seq = ++resetEventSeqRef.current;
      lastOutOfBandResetRef.current = {
        seq,
        activitySeq: latestStreamActivitySeqRef.current,
        hasResetFrame: false,
      };
      applyContextReset({
        source: 'out_of_band_props',
        incomingEpoch,
        boundaryMs: incomingAutoIdleMs,
      });
    } else if (snapshotConfirmedReset || snapshotAdvanced) {
      // Either a deduplicated reset signal or a freshly fetched team snapshot
      // (`teamSnapshotSeq` advanced, even with the same epoch) has confirmed the
      // server state after any prior reconnect, so clear the pending boundary.
      pendingReconnectBoundaryGenRef.current = null;
    }
  }, [
    advanceResetBoundaryMs,
    applyContextReset,
    conversation_id,
    options?.contextResetEpoch,
    options?.lastAutoIdleResetAtMs,
    options?.teamSnapshotSeq,
  ]);
  const [slashCommands, setSlashCommands] = useState<SlashCommandItem[]>([]);

  // Use refs to sync state for immediate access in event handlers
  const runningRef = useRef(running);
  const aiProcessingRef = useRef(aiProcessing);

  // Track whether current turn has content output
  const hasContentInTurnRef = useRef(false);

  // Guard: after finish arrives, prevent auto-recover from setting running=true
  // until a new 'start' signal arrives for the next turn
  const turnFinishedRef = useRef(false);

  // Track whether current turn has a thinking message in the conversation
  const hasThinkingMessageRef = useRef(false);
  const [hasThinkingMessage, setHasThinkingMessage] = useState(false);
  const activeThinkingRef = useRef<{ msgId: string; startedAt: number } | null>(null);

  // Track request trace state for displaying complete request lifecycle
  const requestTraceRef = useRef<{
    startTime: number;
    backend: string;
    model_id: string;
    session_mode?: string;
  } | null>(null);

  // Throttle thought updates to reduce render frequency
  const thoughtThrottleRef = useRef<{
    lastUpdate: number;
    pending: ThoughtData | null;
    timer: ReturnType<typeof setTimeout> | null;
  }>({ lastUpdate: 0, pending: null, timer: null });

  const throttledSetThought = useMemo(() => {
    const THROTTLE_MS = 50;
    return (data: ThoughtData) => {
      const now = Date.now();
      const ref = thoughtThrottleRef.current;
      if (now - ref.lastUpdate >= THROTTLE_MS) {
        ref.lastUpdate = now;
        ref.pending = null;
        if (ref.timer) {
          clearTimeout(ref.timer);
          ref.timer = null;
        }
        setThought(data);
      } else {
        ref.pending = data;
        if (!ref.timer) {
          ref.timer = setTimeout(
            () => {
              ref.lastUpdate = Date.now();
              ref.timer = null;
              if (ref.pending) {
                setThought(ref.pending);
                ref.pending = null;
              }
            },
            THROTTLE_MS - (now - ref.lastUpdate)
          );
        }
      }
    };
  }, []);

  // Clean up throttle timer
  useEffect(() => {
    return () => {
      if (thoughtThrottleRef.current.timer) {
        clearTimeout(thoughtThrottleRef.current.timer);
      }
    };
  }, []);

  const completeActiveThinking = useCallback(
    (
      boundaryMessage: Pick<IResponseMessage, 'conversation_id' | 'created_at'>,
      completeOptions?: {
        duration?: number;
        startedAt?: number;
        completedAt?: number;
      }
    ) => {
      const activeThinking = activeThinkingRef.current;
      if (!activeThinking) return;

      const startedAt =
        typeof completeOptions?.startedAt === 'number' &&
        Number.isFinite(completeOptions.startedAt) &&
        completeOptions.startedAt > 0
          ? completeOptions.startedAt
          : activeThinking.startedAt;
      const endTime =
        typeof completeOptions?.completedAt === 'number' &&
        Number.isFinite(completeOptions.completedAt) &&
        completeOptions.completedAt > 0
          ? completeOptions.completedAt
          : (boundaryMessage.created_at ?? Date.now());
      const duration = completeOptions?.duration ?? Math.max(0, endTime - startedAt);

      mergeLiveMessage({
        id: `${activeThinking.msgId}-thinking-done`,
        type: 'thinking',
        msg_id: activeThinking.msgId,
        conversation_id: boundaryMessage.conversation_id,
        position: 'left',
        created_at: startedAt,
        content: {
          content: '',
          duration,
          started_at: startedAt,
          completed_at: endTime,
          status: 'done',
        },
      });

      activeThinkingRef.current = null;
    },
    [mergeLiveMessage]
  );

  // Drop the persisted turn origin once the turn truly terminates (finish,
  // error, stop). NOT called on the conversation-switch reset, which must keep
  // the origin alive for re-entry hydration.
  const markTurnEnded = useCallback(() => {
    endConversationTurn(conversation_id);
    setTurnStartedAtMs(null);
  }, [conversation_id]);

  // Exported setter: the send box flips this on send / send-failure, so track
  // the turn origin alongside the processing flag.
  const setAiProcessingTracked = useCallback<React.Dispatch<React.SetStateAction<boolean>>>(
    (action) => {
      const next = typeof action === 'function' ? action(aiProcessingRef.current) : action;
      if (next) {
        setTurnStartedAtMs(beginConversationTurn(conversation_id));
      } else {
        endConversationTurn(conversation_id);
        setTurnStartedAtMs(null);
      }
      aiProcessingRef.current = next;
      setAiProcessing(next);
    },
    [conversation_id]
  );

  const handleResponseMessage = useCallback(
    (message: IResponseMessage) => {
      if (conversation_id !== message.conversation_id) {
        return;
      }

      if (message.type === 'skill_suggest' || message.type === 'cron_trigger') {
        return;
      }

      const isTextOrContent = message.type === 'text' || message.type === 'content';
      const isAuthoritativeSystemText =
        isTextOrContent && isAuthoritativeTeamSystemMessage(message.data, message.position);
      const isProjectedTeamText =
        isAuthoritativeSystemText ||
        (isTextOrContent &&
          (message.position === undefined || message.position === 'left') &&
          normalizeTextMessageContent(message.data).teammateMessage === true);

      if (message.type !== 'acp_context_usage' && message.type !== 'teammate_message' && !isProjectedTeamText) {
        const activeTurnId = readOptionalTrimmedString(message.turn_id);
        const isTerminal = message.type === 'finish' || message.type === 'error' || isErrorTipMessage(message);
        if (!isTerminal && message.type !== 'tips') {
          latestStreamActivitySeqRef.current += 1;
        }
        if (activeTurnId) {
          recordActiveTurn(activeTurnId, {
            createdAtMs: message.created_at,
            finished: isTerminal,
          });
        }
      }

      if (isErrorTipMessage(message)) {
        turnFinishedRef.current = true;
        setRunning(false);
        runningRef.current = false;
        setAiProcessing(false);
        aiProcessingRef.current = false;
        markTurnEnded();
        setThought({ subject: '', description: '' });
        hasContentInTurnRef.current = false;
        hasThinkingMessageRef.current = false;
        activeThinkingRef.current = null;
        setHasThinkingMessage(false);
        const transformedMessage = transformMessage(message);
        if (transformedMessage) {
          mergeLiveMessage(transformedMessage);
        }
        return;
      }

      const transformedMessage = transformMessage(message);
      const isEmptyTextClose = transformedMessage?.type === 'text' && isEmptyTextCloseFrame(transformedMessage);
      // Match Core StreamRelay's real thinking segment boundaries: only content/text,
      // tool frames, or turn terminal frames close an active thinking segment if the
      // server did not emit an explicit thinking done frame. Side-channel updates
      // such as `plan`, `tips`, permissions, and metadata never freeze thinking early.
      const shouldCompleteThinking =
        Boolean(activeThinkingRef.current) &&
        !isProjectedTeamText &&
        !isEmptyTextClose &&
        (message.type === 'text' ||
          message.type === 'content' ||
          message.type === 'tool_call' ||
          message.type === 'acp_tool_call' ||
          message.type === 'tool_group' ||
          message.type === 'finish' ||
          message.type === 'error');

      if (shouldCompleteThinking) {
        completeActiveThinking(message);
      }
      switch (message.type) {
        case 'thought':
          // Thought events are now handled by AcpAgentManager (converted to thinking messages)
          // Only auto-recover running state if turn hasn't finished
          if (!runningRef.current && !turnFinishedRef.current) {
            setRunning(true);
            runningRef.current = true;
          }
          break;
        case 'thinking': {
          const thinkingData = message.data as {
            status?: string;
            duration?: number;
            duration_ms?: number;
            started_at?: number;
            completed_at?: number;
          };
          if (thinkingData?.status === 'done') {
            if (activeThinkingRef.current?.msgId === message.msg_id) {
              completeActiveThinking(message, {
                duration: thinkingData.duration ?? thinkingData.duration_ms,
                startedAt: thinkingData.started_at,
                completedAt: thinkingData.completed_at,
              });
            } else if (transformedMessage) {
              mergeLiveMessage(transformedMessage);
            }
            break;
          }

          // Only set running for active thinking, not for done signal
          if (!runningRef.current && !turnFinishedRef.current) {
            setRunning(true);
            runningRef.current = true;
          }
          const thinkingStartedAt =
            (typeof thinkingData?.started_at === 'number' &&
            Number.isFinite(thinkingData.started_at) &&
            thinkingData.started_at > 0
              ? thinkingData.started_at
              : undefined) ??
            (typeof message.created_at === 'number' && Number.isFinite(message.created_at) && message.created_at > 0
              ? message.created_at
              : Date.now());
          if (!activeThinkingRef.current) {
            activeThinkingRef.current = {
              msgId: message.msg_id,
              startedAt: thinkingStartedAt,
            };
          } else if (activeThinkingRef.current.msgId !== message.msg_id) {
            activeThinkingRef.current = {
              msgId: message.msg_id,
              startedAt: thinkingStartedAt,
            };
          }
          hasThinkingMessageRef.current = true;
          setHasThinkingMessage(true);
          mergeLiveMessage(transformedMessage);
          break;
        }
        case 'start':
          // New turn starting — clear the finished guard and content flag
          turnFinishedRef.current = false;
          hasContentInTurnRef.current = false;
          setRunning(true);
          runningRef.current = true;
          // Record the turn origin (keeps the earlier send-time origin if the
          // send box already recorded one for this turn).
          setTurnStartedAtMs(beginConversationTurn(conversation_id, message.created_at ?? Date.now()));
          // Don't reset aiProcessing here - let content arrival handle it
          break;
        case 'finish':
          {
            logStreamTerminalObserved(conversation_id, message.turn_id, 'acp', message.type);
            // Mark turn as finished to prevent auto-recover from late messages
            turnFinishedRef.current = true;
            // Immediate state reset (notification is handled by centralized hook)
            setRunning(false);
            runningRef.current = false;
            setAiProcessing(false);
            aiProcessingRef.current = false;
            markTurnEnded();
            setThought({ subject: '', description: '' });
            hasContentInTurnRef.current = false;
            hasThinkingMessageRef.current = false;
            activeThinkingRef.current = null;
            setHasThinkingMessage(false);
            // Log request completion
            if (requestTraceRef.current) {
              const duration = Date.now() - requestTraceRef.current.startTime;
              console.log(
                `%c[RequestTrace]%c FINISH | ${requestTraceRef.current.backend} → ${requestTraceRef.current.model_id} | ${duration}ms | ${new Date().toISOString()}`,
                'color: #52c41a; font-weight: bold',
                'color: inherit'
              );
              requestTraceRef.current = null;
            }
          }
          break;
        case 'text':
        case 'content': {
          if (isProjectedTeamText) {
            if (isAuthoritativeSystemText) {
              const receipt = extractAuthoritativeAutoIdleResetReceipt(message.data, message.position);
              if (receipt) {
                handleAuthoritativeAutoIdleNotice(receipt.reset_at_ms);
              }
            }
            // Out-of-turn projected team_system / teammate `type="text"` bubbles
            // (broadcast by AionCore `insert_raw_message`) must NEVER flip `running`
            // from false to true or mutate active turn/thought state.
            if (transformedMessage) {
              mergeLiveMessage(transformedMessage);
            }
            break;
          }
          if (transformedMessage?.type === 'text' && isEmptyTextCloseFrame(transformedMessage)) {
            mergeLiveMessage(transformedMessage);
            break;
          }
          // First content token — AI has started responding, clear processing indicator
          if (!hasContentInTurnRef.current) {
            hasContentInTurnRef.current = true;
            setAiProcessing(false);
            aiProcessingRef.current = false;
          }
          // Auto-recover running state only if turn hasn't finished
          if (!runningRef.current && !turnFinishedRef.current) {
            setRunning(true);
            runningRef.current = true;
          }
          // Clear thought when final answer arrives
          setThought({ subject: '', description: '' });
          mergeLiveMessage(transformedMessage);
          break;
        }
        case 'agent_status': {
          // Auto-recover running state only if turn hasn't finished
          if (!runningRef.current && !turnFinishedRef.current) {
            setRunning(true);
            runningRef.current = true;
          }
          // Update ACP/Agent status
          const agentData = message.data as {
            status?: 'connecting' | 'connected' | 'authenticated' | 'session_active' | 'disconnected' | 'error';
            backend?: string;
          };
          if (agentData?.status) {
            setAcpStatus(agentData.status);
            // Reset running state when authentication is complete
            if (['authenticated', 'session_active'].includes(agentData.status)) {
              setRunning(false);
              runningRef.current = false;
            }
            // Reset all loading states on error or disconnect so UI doesn't stay stuck
            if (['error', 'disconnected'].includes(agentData.status)) {
              setRunning(false);
              runningRef.current = false;
              setAiProcessing(false);
              aiProcessingRef.current = false;
              markTurnEnded();
            }
          }
          mergeLiveMessage(transformedMessage);
          break;
        }
        case 'user_content':
          mergeLiveMessage(transformedMessage);
          break;
        case 'teammate_message': {
          const tmMsg = message.data as TMessage;
          if (tmMsg && tmMsg.conversation_id === conversation_id) {
            if (tmMsg.type === 'text') {
              const receipt = extractAuthoritativeAutoIdleResetReceipt(tmMsg.content, tmMsg.position);
              if (receipt) {
                handleAuthoritativeAutoIdleNotice(receipt.reset_at_ms);
              }
            }
            mergeLiveMessage(
              tmMsg.type === 'text'
                ? {
                    ...tmMsg,
                    content: normalizeTextMessageContent(tmMsg.content),
                  }
                : tmMsg
            );
          }
          break;
        }
        case 'acp_permission':
          // Auto-recover running state only if turn hasn't finished
          if (!runningRef.current && !turnFinishedRef.current) {
            setRunning(true);
            runningRef.current = true;
          }
          mergeLiveMessage(transformedMessage);
          break;
        case 'acp_model_info':
          // Model info updates are handled by AcpModelSelector, no action needed here
          break;
        case 'acp_config_option':
          // Config-options catalog updates (async model/mode discovery for the
          // direct-CLI backends) are consumed by useAcpConfigOptions to re-project
          // the picker. No turn-state change here — must NOT fall through to the
          // default arm, which would setRunning(true) and light a spurious timer bar.
          break;
        case 'slash_commands_updated':
          // Slash commands became available (often during bootstrap when
          // agent_status events are suppressed). Update acpStatus so
          // useSlashCommands re-fetches.
          setAcpStatus((prev) => prev ?? 'session_active');
          break;
        case 'available_commands': {
          const cmdData = message.data as { commands?: AvailableCommand[] };
          if (cmdData?.commands && Array.isArray(cmdData.commands)) {
            setSlashCommands(mapAcpCommandsToSlashCommands(cmdData.commands));
          }
          break;
        }
        case 'acp_terminal_output':
          // Live client-hosted terminal snapshot. Merge the card only — the
          // frame can trail the turn's Finish (final exit snapshot), so it
          // must not re-light turn state like the default arm does.
          mergeLiveMessage(transformedMessage);
          break;
        case 'acp_context_usage': {
          const usageData = message.data as {
            used?: number | null;
            size?: number | null;
            reset?: boolean;
            context_reset_epoch?: number;
            session_id?: string;
            backend_session_id?: string;
            cost?: { amount: number; currency: string };
            _meta?: Record<string, unknown>;
          };
          if (!usageData || typeof usageData !== 'object') {
            break;
          }
          const frameEpoch =
            readFiniteNonNegativeInt(usageData.context_reset_epoch) ??
            readFiniteNonNegativeInt(usageData._meta?.context_reset_epoch);
          const frameSessionId =
            readOptionalTrimmedString(usageData.session_id) ??
            readOptionalTrimmedString(usageData.backend_session_id) ??
            readOptionalTrimmedString(usageData._meta?.session_id) ??
            readOptionalTrimmedString(usageData._meta?.backend_session_id);
          const frameTurnId = readOptionalTrimmedString(message.turn_id);
          if (usageData.reset === true) {
            if (frameEpoch !== undefined) {
              if (
                currentContextResetEpochRef.current !== undefined &&
                frameEpoch < currentContextResetEpochRef.current
              ) {
                break;
              }
              if (
                currentContextResetEpochRef.current === undefined ||
                frameEpoch > currentContextResetEpochRef.current
              ) {
                currentContextResetEpochRef.current = frameEpoch;
                const seq = ++resetEventSeqRef.current;
                latestLiveResetSeqRef.current = seq;
                applyContextReset({
                  source: 'in_band_reset_frame',
                  incomingEpoch: frameEpoch,
                  boundaryMs: message.created_at ?? null,
                });
              } else if (!lastAcceptedUsageRef.current) {
                applyContextReset({
                  source: 'in_band_reset_frame',
                  incomingEpoch: frameEpoch,
                  boundaryMs: message.created_at ?? null,
                });
              }
              break;
            }

            const lastOob = lastOutOfBandResetRef.current;
            if (lastOob && !lastOob.hasResetFrame && latestStreamActivitySeqRef.current === lastOob.activitySeq) {
              lastOob.hasResetFrame = true;
              advanceResetBoundaryMs(message.created_at ?? null);
              break;
            }

            const pendingWithoutResetFrame = unmatchedLiveResetsRef.current.find((entry) => !entry.hasResetFrame);
            if (pendingWithoutResetFrame && !lastAcceptedUsageRef.current) {
              pendingWithoutResetFrame.hasResetFrame = true;
              advanceResetBoundaryMs(message.created_at ?? null);
              break;
            }

            const seq = ++resetEventSeqRef.current;
            latestLiveResetSeqRef.current = seq;
            unmatchedLiveResetsRef.current.push({
              seq,
              hasResetFrame: true,
              matchedAutoIdleMs: null,
            });
            applyContextReset({
              source: 'in_band_reset_frame',
              boundaryMs: message.created_at ?? null,
            });
            break;
          }
          if (
            frameEpoch !== undefined &&
            currentContextResetEpochRef.current !== undefined &&
            frameEpoch < currentContextResetEpochRef.current
          ) {
            break;
          }
          if (frameSessionId && staleEpochSessionIdsRef.current.has(frameSessionId)) {
            break;
          }
          if (frameTurnId && staleEpochTurnIdsRef.current.has(frameTurnId)) {
            break;
          }
          if (
            typeof message.created_at === 'number' &&
            Number.isFinite(message.created_at) &&
            resetBoundaryMsRef.current !== null &&
            message.created_at < resetBoundaryMsRef.current
          ) {
            break;
          }
          latestStreamActivitySeqRef.current += 1;
          if (frameTurnId) {
            recordActiveTurn(frameTurnId, { frameEpoch, createdAtMs: message.created_at });
          }
          if (frameSessionId) {
            recordActiveSession(frameSessionId, { frameEpoch, createdAtMs: message.created_at });
          }
          lastAcceptedUsageRef.current = {
            kind: 'live',
            turnId: frameTurnId,
            sessionId: frameSessionId,
            frameEpoch,
            createdAtMs:
              typeof message.created_at === 'number' && Number.isFinite(message.created_at)
                ? message.created_at
                : undefined,
            reconnectSeq: reconnectSeqRef.current,
            observedAfterResetSeq: latestLiveResetSeqRef.current,
          };
          liveUsageSeqRef.current += 1;
          usageStateSeqRef.current += 1;
          if (typeof usageData.size === 'number' && usageData.size > 0) {
            setContextLimit(usageData.size);
          }
          if (typeof usageData.used === 'number' && usageData.used > 0) {
            // Do not carry forward prev.breakdown / prev.cost onto a new occupancy
            // reading: otherwise compaction or a new turn displays stale details.
            setTokenUsage(
              tokenUsageFromAcpUsage({
                used: usageData.used,
                cost: usageData.cost,
                _meta: usageData._meta,
              })
            );
          } else {
            // Metadata-only frame (e.g. ACP result.usage after authoritative
            // usage_update, or Turn 1 startup { used: 0, size }): merge cost/breakdown
            // onto an existing non-zero reading without overwriting occupancy.
            const meta = tokenUsageFromAcpUsage({
              used: 0,
              cost: usageData.cost,
              _meta: usageData._meta,
            });
            if (meta.breakdown || meta.cost || meta.source !== undefined || meta.estimated !== undefined) {
              setTokenUsage((prev) => ({
                total_tokens: prev?.total_tokens ?? 0,
                ...(prev?.breakdown ? { breakdown: prev.breakdown } : {}),
                ...(prev?.cost ? { cost: prev.cost } : {}),
                ...(prev?.source !== undefined ? { source: prev.source } : {}),
                ...(prev?.estimated !== undefined ? { estimated: prev.estimated } : {}),
                ...(meta.breakdown ? { breakdown: meta.breakdown } : {}),
                ...(meta.cost ? { cost: meta.cost } : {}),
                ...(meta.source !== undefined ? { source: meta.source } : {}),
                ...(meta.estimated !== undefined ? { estimated: meta.estimated } : {}),
              }));
            }
          }
          break;
        }
        case 'tips':
          // Advisory tips (backend `Notice`: a rejected mode/model/effort switch, or a
          // codex out-of-turn warning/deprecation). Render the advisory but do NOT touch
          // turn state — a config-reject Notice can arrive while idle (dispatched by the
          // PUT /config-options path, not a turn), so falling through to the `default`
          // arm's setRunning(true) would light a spurious timer bar with no terminal to
          // clear it (the same regression the `acp_config_option` case guards against).
          // Error-severity tips are handled earlier by isErrorTipMessage; only info/
          // warning advisories reach here.
          mergeLiveMessage(transformedMessage);
          break;
        case 'request_trace':
          {
            const trace = message.data as Record<string, unknown>;
            requestTraceRef.current = {
              startTime: Number(trace.timestamp) || Date.now(),
              backend: String(trace.backend || 'unknown'),
              model_id: String(trace.model_id || 'unknown'),
              session_mode: trace.session_mode as string | undefined,
            };
            console.log(
              `%c[RequestTrace]%c START | ${trace.backend} → ${trace.model_id} | ${new Date().toISOString()}`,
              'color: #1890ff; font-weight: bold',
              'color: inherit',
              trace
            );
          }
          break;
        case 'error':
          logStreamTerminalObserved(conversation_id, message.turn_id, 'acp', message.type);
          // Stop all loading states when error occurs
          turnFinishedRef.current = true;
          setRunning(false);
          runningRef.current = false;
          setAiProcessing(false);
          aiProcessingRef.current = false;
          markTurnEnded();
          activeThinkingRef.current = null;
          mergeLiveMessage(transformedMessage);
          // Log request error
          if (requestTraceRef.current) {
            const duration = Date.now() - requestTraceRef.current.startTime;
            console.log(
              `%c[RequestTrace]%c ERROR | ${requestTraceRef.current.backend} → ${requestTraceRef.current.model_id} | ${duration}ms | ${new Date().toISOString()}`,
              'color: #ff4d4f; font-weight: bold',
              'color: inherit',
              message.data
            );
            requestTraceRef.current = null;
          }
          break;
        default:
          // Auto-recover running state only if turn hasn't finished
          if (!runningRef.current && !turnFinishedRef.current) {
            setRunning(true);
            runningRef.current = true;
          }
          mergeLiveMessage(transformedMessage);
          break;
      }
    },
    [
      conversation_id,
      advanceResetBoundaryMs,
      applyContextReset,
      handleAuthoritativeAutoIdleNotice,
      recordActiveTurn,
      recordActiveSession,
      mergeLiveMessage,
      completeActiveThinking,
      markTurnEnded,
      throttledSetThought,
      setThought,
      setRunning,
      setAiProcessing,
      setAcpStatus,
    ]
  );

  useEffect(() => {
    return ipcBridge.acpConversation.responseStream.on(handleResponseMessage);
  }, [handleResponseMessage]);

  // Reset state when conversation changes and restore actual running status
  useEffect(() => {
    let cancelled = false;

    setThought({ subject: '', description: '' });
    setAcpStatus(null);
    setTokenUsage(null);
    setContextLimit(0);
    setSlashCommands([]);
    hasContentInTurnRef.current = false;
    turnFinishedRef.current = false;
    hasThinkingMessageRef.current = false;
    activeThinkingRef.current = null;
    setHasThinkingMessage(false);
    setHasHydratedRunningState(false);

    // Clear running/processing immediately for the new conversation. Hydration only
    // turns these back on when the backend reports runtime processing state. Otherwise
    // conversation.get's idle branch raced with useAcpInitialMessage's
    // setAiProcessing(true) and hid ThoughtDisplay until the first stream event.
    // Note: only the local state is cleared here — the persisted turn clock entry
    // must survive so re-entry hydration can restore the original start time.
    setRunning(false);
    runningRef.current = false;
    setAiProcessing(false);
    aiProcessingRef.current = false;
    setTurnStartedAtMs(null);

    const convUsageStateSeqAtStart = usageStateSeqRef.current;
    const convUsageResetSeqAtStart = usageResetSeqRef.current;
    void getConversationOrNull(conversation_id)
      .then((res) => {
        if (cancelled) {
          return;
        }

        if (!res) {
          setRunning(false);
          runningRef.current = false;
          setAiProcessing(false);
          aiProcessingRef.current = false;
          endConversationTurn(conversation_id);
          setHasHydratedRunningState(true);
          return;
        }
        const isRunning = isConversationProcessing(res);
        setRunning(isRunning);
        runningRef.current = isRunning;
        if (isRunning) {
          setAiProcessing(true);
          aiProcessingRef.current = true;
          // Restore the persisted origin (fall back to now if the app was
          // relaunched mid-turn and no origin was recorded this session).
          setTurnStartedAtMs(beginConversationTurn(conversation_id));
        } else {
          // Turn ended while this conversation was in the background — drop
          // the stale origin so the next turn starts from its own send time.
          endConversationTurn(conversation_id);
        }
        setHasHydratedRunningState(true);

        // Restore persisted context usage data only if neither a live usage
        // frame, an authoritative getUsage response, nor a context reset has
        // landed since this fetch started.
        // Antigravity persists the same usage fields through this surface, so
        // gating on `acp` alone loses its context meter on reload.
        if (
          usageStateSeqRef.current === convUsageStateSeqAtStart &&
          usageResetSeqRef.current === convUsageResetSeqAtStart &&
          (res.type === 'acp' || res.type === 'antigravity') &&
          res.extra?.last_token_usage
        ) {
          const { last_token_usage, last_context_limit } = res.extra;
          if (last_token_usage.total_tokens > 0) {
            setTokenUsage(last_token_usage);
            lastAcceptedUsageRef.current = {
              kind: 'snapshot',
              reconnectSeq: reconnectSeqRef.current,
              observedAfterResetSeq: latestLiveResetSeqRef.current,
            };
          }
          if (last_context_limit && last_context_limit > 0) {
            setContextLimit(last_context_limit);
          }
        }
      })
      .catch((error: unknown) => {
        if (cancelled) return;
        setRunning(false);
        runningRef.current = false;
        setAiProcessing(false);
        aiProcessingRef.current = false;
        setHasHydratedRunningState(true);

        if (error instanceof TypeError && error.message.includes('Failed to fetch')) {
          console.warn('[useAcpMessage] Failed to hydrate conversation state:', error);
          return;
        }

        throw error;
      });

    return () => {
      cancelled = true;
    };
  }, [conversation_id]);

  // Fetch slash commands via HTTP after runtime ensure completes.
  // WebSocket push of available_commands arrives during warmup when no
  // StreamRelay is listening, so the initial load must come from HTTP.
  // In team mode, runtime preparation is coordinated by the team send box.
  useEffect(() => {
    if (options?.skipWarmup && !options.prepareRuntime) return;
    let cancelled = false;
    const runtimeReady = options?.prepareRuntime?.() ?? ensureConversationRuntime(conversation_id);
    void runtimeReady
      .then(() => {
        if (cancelled) return;
        return fetchAcpSlashCommands(conversation_id);
      })
      .then((commands) => {
        if (cancelled) return;
        if (!commands?.length) return;
        setSlashCommands(commands);
      })
      .catch(() => {});
    // Hydrate the context-usage indicator from the backend snapshot. Live
    // acp_context_usage stream events arriving after this fetch started take
    // precedence; otherwise the snapshot is authoritative (including clearing
    // stale state when a context reset returned `null`/empty).
    const usageSeqAtStart = liveUsageSeqRef.current;
    const resetSeqAtStart = usageResetSeqRef.current;
    void runtimeReady
      .then(() => ipcBridge.conversation.getUsage.invoke({ conversation_id }))
      .then((usage) => {
        if (cancelled) return;
        applyUsageSnapshot(usage, {
          targetConversationId: conversation_id,
          liveUsageSeqAtStart: usageSeqAtStart,
          resetSeqAtStart,
          allowResetTrigger: true,
        });
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [applyUsageSnapshot, conversation_id, options?.prepareRuntime, options?.skipWarmup]);

  const resetState = useCallback(() => {
    turnFinishedRef.current = true;
    setRunning(false);
    runningRef.current = false;
    setAiProcessing(false);
    aiProcessingRef.current = false;
    markTurnEnded();
    setThought({ subject: '', description: '' });
    hasContentInTurnRef.current = false;
    hasThinkingMessageRef.current = false;
    activeThinkingRef.current = null;
    setHasThinkingMessage(false);
  }, [markTurnEnded]);

  const fetchSlashCommands = useCallback(() => {
    const runtimeReady = options?.prepareRuntime?.() ?? ensureConversationRuntime(conversation_id);
    void runtimeReady
      .then(() => fetchAcpSlashCommands(conversation_id))
      .then((commands) => {
        if (!commands.length) return;
        setSlashCommands(commands);
      })
      .catch(() => {});
  }, [conversation_id, options?.prepareRuntime]);

  return {
    thought,
    setThought,
    running,
    hasHydratedRunningState,
    acpStatus,
    aiProcessing,
    setAiProcessing: setAiProcessingTracked,
    turnStartedAtMs,
    resetState,
    tokenUsage,
    context_limit,
    hasThinkingMessage,
    slashCommands,
    fetchSlashCommands,
  };
};
