/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { parseContextResetState } from '../types/contextReset';
import {
  DEFAULT_LEADER_IDLE_RESET_HOURS,
  MAX_LEADER_IDLE_RESET_HOURS,
  MIN_LEADER_IDLE_RESET_HOURS,
  type BackendTeammateStatus,
  type ContextResetState,
  type LeaderAutoIdleResetReceipt,
  type LeaderIdleResetGlobalPolicy,
  type TeamAssistant,
  type TeamAutoResetBlockedReason,
  type TeamContextResetAvailability,
  type TeamContextResetCapability,
  type TeamContextWarningLevel,
  type TeamLeaderIdleResetPolicy,
  type TeammateRole,
  type TeammateStatus,
  type TTeam,
  type WorkspaceMode,
} from '../types/team/teamTypes';

// ── Parameter types for team API calls ─────────────────────────────────

/**
 * Fields the backend actually consumes when creating a team member. The
 * runtime backend / conversation type are derived server-side from the
 * assistant unless an explicit per-slot `backend` override is supplied.
 */
export type TeamAssistantInput = Pick<TeamAssistant, 'role' | 'assistant_name' | 'assistant_id' | 'model'> & {
  backend?: string;
};

export type ICreateTeamParams = {
  user_id: string;
  name: string;
  workspace: string;
  workspace_mode: WorkspaceMode;
  agents: TeamAssistantInput[];
};

export type IAddTeamAssistantParams = {
  team_id: string;
  assistant: TeamAssistantInput;
};

// ── Backend → Frontend ─────────────────────────────────────────────────

const VALID_ROLES = new Set<TeammateRole>(['leader', 'teammate']);
const VALID_WORKSPACE_MODES = new Set<WorkspaceMode>(['shared', 'isolated']);
const VALID_CONTEXT_RESET_AVAILABILITY = new Set<TeamContextResetAvailability>([
  'ready',
  'initializing',
  'busy',
  'dormant',
  'failed',
  'removing',
  'session_stopped',
  'unsupported',
  'leader_not_targetable',
]);

function toRole(raw: string | undefined): TeammateRole {
  if (raw === 'lead') return 'leader';
  return VALID_ROLES.has(raw as TeammateRole) ? (raw as TeammateRole) : 'teammate';
}

export function normalizeTeamStatus(raw: BackendTeammateStatus | undefined): TeammateStatus {
  const statusMap: Record<string, TeammateStatus> = {
    pending: 'pending',
    idle: 'idle',
    working: 'active',
    thinking: 'active',
    tool_use: 'active',
    completed: 'completed',
    error: 'failed',
    // Dormant (leader-only warmup): pass through so the badge can render an
    // asleep state distinct from idle, instead of collapsing to idle.
    dormant: 'dormant',
  };
  return statusMap[raw ?? ''] ?? 'idle';
}

function toWorkspaceMode(raw: string | undefined): WorkspaceMode {
  return VALID_WORKSPACE_MODES.has(raw as WorkspaceMode) ? (raw as WorkspaceMode) : 'shared';
}

function toContextResetCapability(raw: unknown): TeamContextResetCapability {
  if (typeof raw !== 'object' || raw === null) {
    throw new Error('Invalid team context-reset capability');
  }
  const capability = raw as Record<string, unknown>;
  if (
    typeof capability.supported !== 'boolean' ||
    !VALID_CONTEXT_RESET_AVAILABILITY.has(capability.availability as TeamContextResetAvailability)
  ) {
    throw new Error('Invalid team context-reset capability');
  }
  return {
    supported: capability.supported,
    availability: capability.availability as TeamContextResetAvailability,
  };
}

const LEADER_CONTEXT_RESET_WHITELIST = new Set(['antigravity', 'codex', 'claude']);

export function isLeaderIdleResetSupportedBackend(backend: string | undefined | null): boolean {
  if (typeof backend !== 'string') return false;
  return LEADER_CONTEXT_RESET_WHITELIST.has(backend.trim().toLowerCase());
}

export function clampLeaderIdleResetHours(raw: unknown, fallback = DEFAULT_LEADER_IDLE_RESET_HOURS): number {
  if (typeof raw !== 'number' || !Number.isFinite(raw)) return fallback;
  return Math.max(MIN_LEADER_IDLE_RESET_HOURS, Math.min(MAX_LEADER_IDLE_RESET_HOURS, Math.trunc(raw)));
}

export function normalizeLeaderAutoIdleResetReceipt(raw: unknown): LeaderAutoIdleResetReceipt | null {
  if (typeof raw !== 'object' || raw === null || Array.isArray(raw)) return null;
  const r = raw as Record<string, unknown>;
  if (
    typeof r.reset_at_ms !== 'number' ||
    !Number.isFinite(r.reset_at_ms) ||
    r.reset_at_ms <= 0 ||
    typeof r.idle_hours !== 'number' ||
    !Number.isInteger(r.idle_hours) ||
    r.idle_hours < MIN_LEADER_IDLE_RESET_HOURS ||
    r.idle_hours > MAX_LEADER_IDLE_RESET_HOURS ||
    r.reason !== 'idle_timeout'
  ) {
    return null;
  }
  return {
    reset_at_ms: Math.trunc(r.reset_at_ms),
    idle_hours: r.idle_hours,
    reason: 'idle_timeout',
  };
}

export function normalizeLeaderIdleResetGlobalPolicy(raw: unknown): LeaderIdleResetGlobalPolicy {
  const r = typeof raw === 'object' && raw !== null && !Array.isArray(raw) ? (raw as Record<string, unknown>) : {};
  return {
    enabled: typeof r.enabled === 'boolean' ? r.enabled : false,
    idle_hours: clampLeaderIdleResetHours(r.idle_hours, DEFAULT_LEADER_IDLE_RESET_HOURS),
    require_no_active_tasks: typeof r.require_no_active_tasks === 'boolean' ? r.require_no_active_tasks : true,
  };
}

export function buildLeaderIdleResetGlobalPolicyBody(policy: LeaderIdleResetGlobalPolicy): LeaderIdleResetGlobalPolicy {
  return {
    enabled: Boolean(policy.enabled),
    idle_hours: clampLeaderIdleResetHours(policy.idle_hours, DEFAULT_LEADER_IDLE_RESET_HOURS),
    require_no_active_tasks: Boolean(policy.require_no_active_tasks),
  };
}

export function normalizeTeamLeaderIdleResetPolicy(raw: unknown): TeamLeaderIdleResetPolicy {
  const r = typeof raw === 'object' && raw !== null && !Array.isArray(raw) ? (raw as Record<string, unknown>) : {};
  if (r.mode === 'disabled') {
    return { mode: 'disabled' };
  }
  if (r.mode === 'custom') {
    return {
      mode: 'custom',
      idle_hours: clampLeaderIdleResetHours(r.idle_hours, DEFAULT_LEADER_IDLE_RESET_HOURS),
      require_no_active_tasks: typeof r.require_no_active_tasks === 'boolean' ? r.require_no_active_tasks : true,
    };
  }
  return { mode: 'inherit' };
}

export function buildTeamLeaderIdleResetPolicyBody(policy: TeamLeaderIdleResetPolicy): TeamLeaderIdleResetPolicy {
  if (policy.mode === 'disabled') {
    return { mode: 'disabled' };
  }
  if (policy.mode === 'custom') {
    return {
      mode: 'custom',
      idle_hours: clampLeaderIdleResetHours(policy.idle_hours, DEFAULT_LEADER_IDLE_RESET_HOURS),
      require_no_active_tasks: Boolean(policy.require_no_active_tasks),
    };
  }
  return { mode: 'inherit' };
}

function toLeaderContextResetCapability(raw: unknown, role: TeammateRole, backend: string): TeamContextResetCapability {
  if (raw === undefined || raw === null) {
    return {
      supported: false,
      availability: role === 'leader' ? 'unsupported' : 'leader_not_targetable',
    };
  }
  if (typeof raw !== 'object' || Array.isArray(raw)) {
    throw new Error('Invalid team leader context-reset capability');
  }
  const capability = raw as Record<string, unknown>;
  if (
    typeof capability.supported !== 'boolean' ||
    !VALID_CONTEXT_RESET_AVAILABILITY.has(capability.availability as TeamContextResetAvailability)
  ) {
    throw new Error('Invalid team leader context-reset capability');
  }
  // Defense-in-depth (`ADR-0004`): non-leader slots and non-whitelisted leader
  // backends (e.g. `aionrs` or unverified custom ACP backends) must never be
  // unlocked via `leader_context_reset`.
  if (role !== 'leader') {
    return {
      supported: false,
      availability: 'leader_not_targetable',
    };
  }
  if (!LEADER_CONTEXT_RESET_WHITELIST.has(backend.trim().toLowerCase())) {
    return {
      supported: false,
      availability: 'unsupported',
    };
  }
  return {
    supported: capability.supported,
    availability: capability.availability as TeamContextResetAvailability,
  };
}

function toSlotContextResetState(raw: unknown): ContextResetState | null | undefined {
  if (raw === undefined) return undefined;
  if (raw === null) return null;
  return parseContextResetState(raw);
}

function toContextWarning(raw: unknown): TeamContextWarningLevel {
  return raw === 'yellow' ? 'yellow' : 'none';
}

function toNonNegativeInt(raw: unknown): number {
  return typeof raw === 'number' && Number.isFinite(raw) && raw >= 0 ? Math.trunc(raw) : 0;
}

export function toOptionalNonNegativeInt(raw: unknown): number | null {
  return typeof raw === 'number' && Number.isFinite(raw) && raw >= 0 ? Math.trunc(raw) : null;
}

export function normalizeAutoResetBlockedReason(raw: unknown): TeamAutoResetBlockedReason | null {
  switch (raw) {
    case 'missing_path':
    case 'MissingPath':
      return 'missing_path';
    case 'ambiguous_paths':
    case 'AmbiguousPaths':
      return 'ambiguous_paths';
    case 'unreadable_file':
    case 'UnreadableFile':
      return 'unreadable_file';
    default:
      return null;
  }
}

export function normalizeAutoResetCandidatePaths(raw: unknown): string[] {
  if (!Array.isArray(raw)) return [];
  const result: string[] = [];
  for (const item of raw) {
    if (typeof item !== 'string') continue;
    const trimmed = item.trim();
    if (trimmed.length > 0) {
      result.push(trimmed);
    }
  }
  return result;
}

function toOptionalNonEmptyString(raw: unknown): string | null {
  return typeof raw === 'string' && raw.length > 0 ? raw : null;
}

function toOptionalTrimmedString(raw: unknown): string | null {
  if (typeof raw !== 'string') return null;
  const trimmed = raw.trim();
  return trimmed.length > 0 ? trimmed : null;
}

export function fromBackendAssistant(raw: unknown): TeamAssistant {
  const r = (raw ?? {}) as Record<string, unknown>;
  const agentType = (r.agent_type as string | undefined) ?? (r.backend as string | undefined) ?? '';
  const backend = (r.assistant_backend as string | undefined) ?? (r.backend as string | undefined) ?? agentType;
  const role = toRole(r.role as string | undefined);
  const contextResetState = toSlotContextResetState(r.context_reset_state);
  return {
    slot_id: (r.slot_id as string | undefined) ?? '',
    conversation_id: (r.conversation_id as string | undefined) ?? '',
    role,
    deputy: role !== 'leader' && r.deputy === true,
    assistant_backend: backend,
    icon: r.icon as string | undefined,
    assistant_name:
      (r.assistant_name as string | undefined) ??
      (r.agent_name as string | undefined) ??
      (r.name as string | undefined) ??
      '',
    status: normalizeTeamStatus(r.status as BackendTeammateStatus | undefined),
    cli_path: r.cli_path as string | undefined,
    assistant_id: r.assistant_id as string | undefined,
    model: r.model as string | undefined,
    pending_confirmations: (r.pending_confirmations ?? r.pendingConfirmations ?? 0) as number,
    context_reset: toContextResetCapability(r.context_reset),
    leader_context_reset: toLeaderContextResetCapability(r.leader_context_reset, role, backend),
    ...(contextResetState !== undefined ? { context_reset_state: contextResetState } : {}),
    awaiting_context_reset: typeof r.awaiting_context_reset === 'boolean' ? r.awaiting_context_reset : false,
    compaction_count: toNonNegativeInt(r.compaction_count),
    context_warning: toContextWarning(r.context_warning),
    completed_module_task_id: toOptionalNonEmptyString(r.completed_module_task_id),
    completed_module_subject: toOptionalTrimmedString(r.completed_module_subject),
    context_reset_epoch: toNonNegativeInt(r.context_reset_epoch),
    auto_reset_attempted_epoch: toOptionalNonNegativeInt(r.auto_reset_attempted_epoch),
    auto_reset_blocked_reason: normalizeAutoResetBlockedReason(r.auto_reset_blocked_reason),
    auto_reset_candidate_paths: normalizeAutoResetCandidatePaths(r.auto_reset_candidate_paths),
    last_auto_idle_reset: role === 'leader' ? normalizeLeaderAutoIdleResetReceipt(r.last_auto_idle_reset) : null,
  };
}

export function fromBackendTeam(raw: unknown): TTeam {
  const r = (raw ?? {}) as Record<string, unknown>;
  const rawAssistants = Array.isArray(r.assistants)
    ? (r.assistants as unknown[])
    : Array.isArray(r.agents)
      ? (r.agents as unknown[])
      : [];
  const assistants = rawAssistants.map(fromBackendAssistant);
  const leaderAssistantId =
    (r.leader_assistant_id as string | undefined) ?? (r.leader_agent_id as string | undefined) ?? '';
  return {
    id: (r.id as string | undefined) ?? '',
    user_id: (r.user_id as string | undefined) ?? '',
    name: (r.name as string | undefined) ?? '',
    workspace: (r.workspace as string | undefined) ?? '',
    workspace_mode: toWorkspaceMode(r.workspace_mode as string | undefined),
    leader_assistant_id: leaderAssistantId,
    assistants,
    leader_agent_id: leaderAssistantId,
    agents: assistants,
    session_mode: r.session_mode as string | undefined,
    created_at: (r.created_at as number | undefined) ?? 0,
    updated_at: (r.updated_at as number | undefined) ?? 0,
  };
}

export function fromBackendTeamList(raw: unknown): TTeam[] {
  return Array.isArray(raw) ? (raw as unknown[]).map(fromBackendTeam) : [];
}

export function fromBackendTeamOptional(raw: unknown): TTeam | null {
  return raw == null ? null : fromBackendTeam(raw);
}

// ── Frontend → Backend ─────────────────────────────────────────────────

export function toBackendAssistant(a: TeamAssistantInput): Record<string, unknown> {
  if (!a.assistant_id) {
    throw new Error('assistant_id is required');
  }

  const backend = a.backend?.trim();
  const model = a.model?.trim();
  return {
    name: a.assistant_name,
    role: a.role === 'leader' ? 'lead' : a.role,
    ...(model ? { model } : {}),
    assistant_id: a.assistant_id,
    ...(backend ? { backend } : {}),
  };
}
