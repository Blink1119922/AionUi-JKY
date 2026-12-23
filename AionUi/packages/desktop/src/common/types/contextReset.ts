/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { isBackendHttpError } from '@/common/adapter/httpBridge';
import { uuid } from '@/common/utils';

export type ContextResetBindingState = 'anchor_cleared_awaiting_first_turn' | 'backend_bound';

export type ContextResetHandoffState =
  | 'none'
  | 'dispatched'
  | 'version_read'
  | 'pending_probe_confirmation'
  | 'failed_awaiting_retry'
  | 'skipped';

export type ContextResetState = {
  binding_state: ContextResetBindingState;
  new_backend_session_id?: string | null;
  handoff_state: ContextResetHandoffState;
  handoff_path?: string | null;
  preserved_unread_count?: number;
  request_id?: string | null;
  boot_generation?: number | string | null;
  state_version?: number | null;
  failure_reason?: string | null;
  reset_status?: 'completed' | 'not_applied';
  runtime_status?: 'ready' | 'dormant' | 'failed';
};

export type IContextResetOptionalBodyParams = {
  handoff_path?: string;
  idempotency_key?: string;
};

export type ITeamSlotContextResetParams = IContextResetOptionalBodyParams & {
  team_id: string;
  slot_id: string;
};

export type ITeamSlotHandoffRetryParams = IContextResetOptionalBodyParams & {
  team_id: string;
  slot_id: string;
};

export type ITeamSlotHandoffSkipParams = {
  team_id: string;
  slot_id: string;
  idempotency_key?: string;
};

export type IConversationContextResetParams = IContextResetOptionalBodyParams & {
  id: string;
};

export type IConversationContextResetStatusParams = {
  id: string;
};

export type IConversationHandoffRetryParams = IContextResetOptionalBodyParams & {
  id: string;
};

export type IConversationHandoffSkipParams = {
  id: string;
  idempotency_key?: string;
};

export type HonestBindingView = { kind: 'bound'; sessionId: string } | { kind: 'awaiting_first_turn' };

const VALID_BINDING_STATES = new Set<ContextResetBindingState>(['anchor_cleared_awaiting_first_turn', 'backend_bound']);

const VALID_HANDOFF_STATES = new Set<ContextResetHandoffState>([
  'none',
  'dispatched',
  'version_read',
  'pending_probe_confirmation',
  'failed_awaiting_retry',
  'skipped',
]);

const CONFIRMED_PRE_CLEAR_DIAGNOSTIC_CODES = new Set<string>([
  'unsupported_agent_type',
  'missing_acp_session_row',
  'legacy_fallback_unsupported_config',
  'handoff_path_outside_allowed_roots',
  'handoff_path_reparse_point',
  'handoff_path_unavailable',
  'handoff_not_regular_file',
  'handoff_multiple_links',
  'handoff_invalid_utf8',
  'handoff_sensitive_path',
  'handoff_file_owned_by_another_conversation',
  'handoff_too_large',
  'guard_failed_rules_unavailable',
  'guard_failed_rules_changed',
  'TEAM_MEMBER_BUSY',
  'TEAM_MEMBER_RUNTIME_STARTING',
  'TEAM_MEMBER_DORMANT',
  'TEAM_MEMBER_RUNTIME_FAILED',
  'TEAM_MEMBER_REMOVING',
  'TEAM_SESSION_STOPPED',
  'TEAM_MEMBER_UNSUPPORTED',
  'TEAM_CONTEXT_RESET_LEADER_NOT_TARGETABLE',
  'CONVERSATION_BUSY',
  'active_turn',
  'turn_in_progress',
  'helper_forbidden_on_owner_route',
]);

const CONFIRMED_BUSY_PRE_CLEAR_CODES = new Set<string>([
  'TEAM_MEMBER_BUSY',
  'CONVERSATION_BUSY',
  'active_turn',
  'turn_in_progress',
]);

/**
 * Returns `true` ONLY when an error deterministically proves the backend rejected
 * the context-reset request BEFORE clearing the session anchor (`🔴 6` / `🔴 D`).
 * Network failures, timeouts, ALL `5xx` responses (even if code contains `BUSY`),
 * `anchor_cas_conflict`, and in-flight idempotency conflicts return `false`
 * because the server may have already cleared or re-bound the anchor.
 */
export function isConfirmedPreClearRejection(error: unknown): boolean {
  if (!isBackendHttpError(error)) {
    return false;
  }
  if (error.status < 400 || error.status >= 500) {
    return false;
  }
  const code = error.code.trim();
  const lowerCode = code.toLowerCase();
  if (
    code === 'anchor_cas_conflict' ||
    lowerCode.includes('cas_conflict') ||
    lowerCode.includes('in_flight') ||
    lowerCode.includes('idempotency')
  ) {
    return false;
  }
  if (CONFIRMED_PRE_CLEAR_DIAGNOSTIC_CODES.has(code)) {
    return true;
  }
  if (error.status === 400 || error.status === 403 || error.status === 404) {
    return true;
  }
  if ((error.status === 409 || error.status === 422) && code.length > 0) {
    return CONFIRMED_PRE_CLEAR_DIAGNOSTIC_CODES.has(code);
  }
  return false;
}

export function isConfirmedBusyPreClearRejection(error: unknown): boolean {
  return (
    isConfirmedPreClearRejection(error) &&
    isBackendHttpError(error) &&
    CONFIRMED_BUSY_PRE_CLEAR_CODES.has(error.code.trim())
  );
}

export type PendingResetKeyBaseline = {
  hydrated: boolean;
  existed: boolean;
  requestId: string | null;
  sessionId: string | null;
  bindingState: ContextResetBindingState | null;
};

export function capturePendingResetKeyBaseline(
  observed: ContextResetState | null | undefined,
  hydrated: boolean
): PendingResetKeyBaseline {
  if (!hydrated || !observed) {
    return {
      hydrated,
      existed: false,
      requestId: null,
      sessionId: null,
      bindingState: null,
    };
  }
  const reqId =
    typeof observed.request_id === 'string' && observed.request_id.trim().length > 0
      ? observed.request_id.trim()
      : null;
  const sesId =
    typeof observed.new_backend_session_id === 'string' && observed.new_backend_session_id.trim().length > 0
      ? observed.new_backend_session_id.trim()
      : null;
  return {
    hydrated: true,
    existed: true,
    requestId: reqId,
    sessionId: sesId,
    bindingState: observed.binding_state,
  };
}

/** The reset already cleared its old anchor and can resume under the same request key. */
export function getUnboundContextResetFailure(state: ContextResetState | null | undefined): string | undefined {
  if (
    state?.binding_state !== 'anchor_cleared_awaiting_first_turn' ||
    state.new_backend_session_id?.trim() ||
    state.reset_status === 'not_applied'
  ) {
    return undefined;
  }
  return state.failure_reason?.trim() || undefined;
}

/**
 * Evaluates whether an observed server state proves that a pending reset key
 * (`pendingKey`) has already taken effect (`🔴 A`):
 * - Never rotates when the same pre-existing `request_id` advances its own
 *   `handoff_state` (e.g. `dispatched -> version_read`) or binds its first turn.
 * - Never rotates when an initially unhydrated mount query brings back a
 *   pre-existing receipt (`!baseline.hydrated`); instead returns `'hydrate_baseline'`
 *   so the pending key stays intact while anchoring to that baseline.
 */
export function evaluatePendingResetKeyAgainstObservedState(
  baseline: PendingResetKeyBaseline,
  pendingKey: string,
  observed: ContextResetState | null | undefined,
  isScopeHydrated: boolean
): 'confirmed' | 'hydrate_baseline' | 'unchanged' {
  const obsReqId =
    observed && typeof observed.request_id === 'string' && observed.request_id.trim().length > 0
      ? observed.request_id.trim()
      : null;
  if (obsReqId !== null && obsReqId === pendingKey) {
    return getUnboundContextResetFailure(observed) ? 'unchanged' : 'confirmed';
  }
  if (!baseline.hydrated) {
    if (observed != null || isScopeHydrated) {
      return 'hydrate_baseline';
    }
    return 'unchanged';
  }
  if (!observed) {
    return 'unchanged';
  }
  if (!baseline.existed) {
    return 'confirmed';
  }
  if (baseline.requestId !== null && obsReqId !== null) {
    return obsReqId !== baseline.requestId ? 'confirmed' : 'unchanged';
  }
  if (baseline.requestId !== obsReqId) {
    return 'confirmed';
  }
  const obsSesId =
    typeof observed.new_backend_session_id === 'string' && observed.new_backend_session_id.trim().length > 0
      ? observed.new_backend_session_id.trim()
      : null;
  if (baseline.bindingState === 'backend_bound' && observed.binding_state === 'anchor_cleared_awaiting_first_turn') {
    return 'confirmed';
  }
  if (baseline.sessionId !== null && obsSesId !== null && obsSesId !== baseline.sessionId) {
    return 'confirmed';
  }
  return 'unchanged';
}

export function formatContextResetStateIdentity(state: ContextResetState | null | undefined): string {
  if (!state) return 'null';
  return [
    state.request_id ?? '',
    String(state.boot_generation ?? ''),
    String(state.state_version ?? ''),
    state.binding_state,
    state.handoff_state,
    state.new_backend_session_id ?? '',
    state.handoff_path ?? '',
    String(state.preserved_unread_count ?? ''),
    state.runtime_status ?? '',
  ].join('|');
}

export function createContextResetIdempotencyKey(): string {
  return `ctxreset-${uuid(16)}`;
}

export function buildContextResetRequestBody(params?: IContextResetOptionalBodyParams): {
  handoff_path?: string;
  idempotency_key: string;
} {
  const handoffPath = typeof params?.handoff_path === 'string' ? params.handoff_path.trim() : '';
  const idempotencyKey = typeof params?.idempotency_key === 'string' ? params.idempotency_key.trim() : '';
  return {
    ...(handoffPath.length > 0 ? { handoff_path: handoffPath } : {}),
    idempotency_key: idempotencyKey.length > 0 ? idempotencyKey : createContextResetIdempotencyKey(),
  };
}

export function buildHandoffSkipRequestBody(params?: { idempotency_key?: string }): {
  idempotency_key: string;
} {
  const idempotencyKey = typeof params?.idempotency_key === 'string' ? params.idempotency_key.trim() : '';
  return {
    idempotency_key: idempotencyKey.length > 0 ? idempotencyKey : createContextResetIdempotencyKey(),
  };
}

/**
 * Honest binding display resolver (`R4` / `AC-1.4` / `AC-1.7`):
 * NEVER claim a new backend session is bound unless `binding_state === 'backend_bound'`
 * AND `new_backend_session_id` is a non-empty string.
 */
export function resolveHonestBindingView(
  state: Pick<ContextResetState, 'binding_state' | 'new_backend_session_id'>
): HonestBindingView {
  const trimmedSessionId = typeof state.new_backend_session_id === 'string' ? state.new_backend_session_id.trim() : '';
  if (state.binding_state === 'backend_bound' && trimmedSessionId.length > 0) {
    return { kind: 'bound', sessionId: trimmedSessionId };
  }
  return { kind: 'awaiting_first_turn' };
}

function readOptionalStringOrNull(value: unknown, fieldName: string): string | null | undefined {
  if (value === undefined) return undefined;
  if (value === null) return null;
  if (typeof value !== 'string') {
    throw new Error(`Invalid context-reset state: ${fieldName} must be string or null`);
  }
  return value;
}

function readOptionalNumberOrNull(value: unknown, fieldName: string): number | null | undefined {
  if (value === undefined) return undefined;
  if (value === null) return null;
  if (typeof value !== 'number' || !Number.isFinite(value)) {
    throw new Error(`Invalid context-reset state: ${fieldName} must be finite number or null`);
  }
  return value;
}

function readOptionalBootGeneration(value: unknown): number | string | null | undefined {
  if (value === undefined) return undefined;
  if (value === null) return null;
  if (typeof value === 'number') {
    if (!Number.isFinite(value)) {
      throw new Error('Invalid context-reset state: boot_generation must be finite');
    }
    return value;
  }
  if (typeof value === 'string') {
    return value;
  }
  throw new Error('Invalid context-reset state: boot_generation must be string, number, or null');
}

export function parseContextResetState(raw: unknown): ContextResetState {
  if (typeof raw !== 'object' || raw === null || Array.isArray(raw)) {
    throw new Error('Invalid context-reset state');
  }
  const r = raw as Record<string, unknown>;
  if (!VALID_BINDING_STATES.has(r.binding_state as ContextResetBindingState)) {
    throw new Error('Invalid context-reset state: invalid binding_state');
  }
  if (!VALID_HANDOFF_STATES.has(r.handoff_state as ContextResetHandoffState)) {
    throw new Error('Invalid context-reset state: invalid handoff_state');
  }

  const preservedUnread = readOptionalNumberOrNull(r.preserved_unread_count, 'preserved_unread_count');
  const stateVersion = readOptionalNumberOrNull(r.state_version, 'state_version');
  const failureReasonRaw = r.failure_reason ?? r.handoff_error ?? r.error;
  const failureReason = readOptionalStringOrNull(failureReasonRaw, 'failure_reason');

  const resetStatus = r.reset_status === 'completed' || r.reset_status === 'not_applied' ? r.reset_status : undefined;
  const runtimeStatus =
    r.runtime_status === 'ready' || r.runtime_status === 'dormant' || r.runtime_status === 'failed'
      ? r.runtime_status
      : undefined;

  return {
    binding_state: r.binding_state as ContextResetBindingState,
    new_backend_session_id: readOptionalStringOrNull(r.new_backend_session_id, 'new_backend_session_id'),
    handoff_state: r.handoff_state as ContextResetHandoffState,
    handoff_path: readOptionalStringOrNull(r.handoff_path, 'handoff_path'),
    ...(typeof preservedUnread === 'number' ? { preserved_unread_count: preservedUnread } : {}),
    request_id: readOptionalStringOrNull(r.request_id, 'request_id'),
    boot_generation: readOptionalBootGeneration(r.boot_generation),
    state_version: stateVersion,
    failure_reason: failureReason,
    ...(resetStatus ? { reset_status: resetStatus } : {}),
    ...(runtimeStatus ? { runtime_status: runtimeStatus } : {}),
  };
}

export function fromOptionalContextResetState(raw: unknown): ContextResetState | null {
  if (raw === undefined || raw === null) return null;
  if (typeof raw === 'object' && !Array.isArray(raw)) {
    const r = raw as Record<string, unknown>;
    if ('context_reset_state' in r) {
      return r.context_reset_state == null ? null : parseContextResetState(r.context_reset_state);
    }
    if (!('binding_state' in r) && Object.keys(r).length === 0) {
      return null;
    }
  }
  return parseContextResetState(raw);
}

/**
 * Extracts `ContextResetState` from a mutation response (`reset`, `self-reset`,
 * `handoff/retry`, `handoff/skip`), remaining compatible with legacy
 * `{ reset_status, runtime_status, preserved_unread_count }` responses that omit
 * `binding_state`.
 */
export function extractContextResetStateFromOutcome(raw: unknown): ContextResetState | null {
  if (typeof raw !== 'object' || raw === null || Array.isArray(raw)) return null;
  const r = raw as Record<string, unknown>;
  if (r.reset_status === 'not_applied') {
    return null;
  }
  if (r.context_reset_state != null) {
    return parseContextResetState(r.context_reset_state);
  }
  if ('binding_state' in r && r.binding_state !== undefined) {
    return parseContextResetState(r);
  }
  return null;
}

export type ContextResetSnapshot = {
  state: ContextResetState | null;
  supersededGenerations: string[];
  lastAcceptedRequestSeq?: number;
};

export type MergeContextResetOptions = {
  /**
   * When true (e.g., WS reconnect refresh or fresh action response), an unseen
   * opaque string `boot_generation` is allowed to supersede the previous
   * generation even if `state_version` resets to a lower integer (`F8`).
   * Defaults to true unless `incoming.boot_generation` was already superseded.
   */
  allowGenerationChange?: boolean;
  /**
   * When true (e.g., reconnect status check returns `null`), clear existing state.
   */
  clearOnNull?: boolean;
  /**
   * Monotonic request sequence assigned when a query/mutation starts (`🔴 4`).
   * Older out-of-order responses (`requestSeq < prev.lastAcceptedRequestSeq`)
   * can never clear state on `null` or overwrite a newer generation with an
   * unseen old string generation.
   */
  requestSeq?: number;
};

export function createEmptyContextResetSnapshot(initial?: ContextResetState | null): ContextResetSnapshot {
  return {
    state: initial ?? null,
    supersededGenerations: [],
  };
}

function parseIntegerGeneration(gen: number | string | null | undefined): bigint | null {
  if (typeof gen === 'number' && Number.isFinite(gen) && Number.isInteger(gen)) {
    return BigInt(gen);
  }
  if (typeof gen === 'string') {
    const trimmed = gen.trim();
    if (/^\d+$/.test(trimmed)) {
      return BigInt(trimmed);
    }
  }
  return null;
}

/**
 * Monotonic `(boot_generation, state_version)` state merger (`需求1-设计.md` §2.2 / §4.1 / `F8`):
 * - Within the same `boot_generation`, rejects out-of-order snapshots with lower `state_version`.
 * - Across backend restarts (`boot_generation` changed):
 *   - Numeric generations reject `incoming < current` and accept `incoming > current`
 *     even when `state_version` resets (e.g. `v9 -> v1`), recording the old generation
 *     as superseded.
 *   - Opaque string generations reject any generation previously recorded in
 *     `supersededGenerations`, reject older out-of-order `requestSeq` responses
 *     (recording their unseen generation as superseded), and accept a new unseen
 *     generation when `allowGenerationChange !== false`.
 */
export function mergeContextResetSnapshot(
  prev: ContextResetSnapshot,
  incoming: ContextResetState | null | undefined,
  options?: MergeContextResetOptions
): ContextResetSnapshot {
  const reqSeq = typeof options?.requestSeq === 'number' ? options.requestSeq : undefined;
  const prevSeq = prev.lastAcceptedRequestSeq;
  const isOlderRequest = reqSeq !== undefined && prevSeq !== undefined && reqSeq < prevSeq;
  const nextAcceptedSeq = reqSeq !== undefined ? (prevSeq !== undefined ? Math.max(prevSeq, reqSeq) : reqSeq) : prevSeq;
  const withSeq = (snap: ContextResetSnapshot): ContextResetSnapshot =>
    nextAcceptedSeq !== undefined && snap.lastAcceptedRequestSeq !== nextAcceptedSeq
      ? { ...snap, lastAcceptedRequestSeq: nextAcceptedSeq }
      : snap;

  if (incoming === undefined) {
    return prev;
  }
  if (incoming === null) {
    if (options?.clearOnNull && !isOlderRequest) {
      return withSeq({ state: null, supersededGenerations: prev.supersededGenerations });
    }
    return prev;
  }

  const superseded = new Set(prev.supersededGenerations);
  const incGen = incoming.boot_generation;
  if (incGen != null && superseded.has(String(incGen))) {
    return prev;
  }

  const current = prev.state;
  if (!current) {
    if (isOlderRequest) {
      return prev;
    }
    return withSeq({
      state: incoming,
      supersededGenerations: prev.supersededGenerations,
    });
  }

  const curGen = current.boot_generation;
  const curVer = typeof current.state_version === 'number' ? current.state_version : null;
  const incVer = typeof incoming.state_version === 'number' ? incoming.state_version : null;

  if (curGen != null && incGen != null) {
    const curGenKey = String(curGen);
    const incGenKey = String(incGen);
    if (curGenKey === incGenKey) {
      if (curVer !== null && incVer !== null && incVer < curVer) {
        return prev;
      }
      if (isOlderRequest && curVer !== null && incVer !== null && incVer <= curVer) {
        return prev;
      }
      const mergedIncoming: ContextResetState =
        curVer !== null &&
        incVer !== null &&
        incVer === curVer &&
        incoming.runtime_status === undefined &&
        current.runtime_status !== undefined &&
        incoming.binding_state === current.binding_state
          ? { ...incoming, runtime_status: current.runtime_status }
          : incoming;
      return withSeq({
        state: mergedIncoming,
        supersededGenerations: prev.supersededGenerations,
      });
    }

    const curNum = parseIntegerGeneration(curGen);
    const incNum = parseIntegerGeneration(incGen);
    if (curNum !== null && incNum !== null) {
      if (incNum < curNum) {
        superseded.add(incGenKey);
        return {
          ...prev,
          state: current,
          supersededGenerations: Array.from(superseded),
        };
      }
      superseded.add(curGenKey);
      return withSeq({
        state: incoming,
        supersededGenerations: Array.from(superseded),
      });
    }

    if (isOlderRequest) {
      return prev;
    }

    if (options?.allowGenerationChange === false) {
      return prev;
    }

    superseded.add(curGenKey);
    return withSeq({
      state: incoming,
      supersededGenerations: Array.from(superseded),
    });
  }

  // If current already carries `(boot_generation, state_version)` and incoming is unversioned,
  // do not overwrite authoritative versioned state unless explicitly forced.
  if (curGen != null && incGen == null && incVer === null) {
    return prev;
  }

  if (curGen == null && incGen == null && curVer !== null && incVer !== null && incVer < curVer) {
    return prev;
  }

  if (isOlderRequest) {
    return prev;
  }

  return withSeq({
    state: incoming,
    supersededGenerations: prev.supersededGenerations,
  });
}

export function mergeContextResetState(
  current: ContextResetState | null | undefined,
  incoming: ContextResetState | null | undefined,
  options?: MergeContextResetOptions
): ContextResetState | null {
  return mergeContextResetSnapshot(createEmptyContextResetSnapshot(current ?? null), incoming, options).state;
}
