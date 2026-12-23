/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { normalizeLeaderAutoIdleResetReceipt } from '@/common/adapter/teamMapper';
import { normalizeTextMessageContent } from '@/common/chat/chatLib';
import type { LeaderAutoIdleResetReceipt } from '@/common/types/team/teamTypes';

export const TEAM_SYSTEM_SENDER_NAME = 'team_system';

export type TeamContextResetNotice = {
  kind: 'context_reset';
  member_name: string;
  runtime_status: 'ready' | 'dormant' | 'failed';
  last_auto_idle_reset?: LeaderAutoIdleResetReceipt;
};

function hasNonEmptyString(value: unknown): boolean {
  return typeof value === 'string' && value.trim().length > 0;
}

/**
 * Ordinary teammate projections (see AionCore `session.rs` / `message_projection.rs`)
 * carry member identity fields (`sender_backend` / `sender_conversation_id`, or a
 * non-`team_system` `from_slot_id`), whereas authoritative `TeamProjectionSource::TeamSystem`
 * projections leave them null/absent. Rejecting any payload with member identity
 * prevents a teammate named `"team_system"` from spoofing system notices or ring resets.
 */
function hasRegularMemberIdentityFields(raw: unknown): boolean {
  if (typeof raw !== 'object' || raw === null || Array.isArray(raw)) {
    return false;
  }
  const obj = raw as Record<string, unknown>;
  if (
    hasNonEmptyString(obj.senderAgentType) ||
    hasNonEmptyString(obj.sender_backend) ||
    hasNonEmptyString(obj.senderBackend) ||
    hasNonEmptyString(obj.senderConversationId) ||
    hasNonEmptyString(obj.sender_conversation_id) ||
    hasNonEmptyString(obj.senderConversationID)
  ) {
    return true;
  }
  for (const slotKey of ['from_slot_id', 'fromSlotId', 'sender_slot_id', 'senderSlotId'] as const) {
    const slotVal = obj[slotKey];
    if (hasNonEmptyString(slotVal) && (slotVal as string).trim() !== TEAM_SYSTEM_SENDER_NAME) {
      return true;
    }
  }
  return false;
}

/**
 * Returns true only when `rawContent` (normalized `IMessageText['content']`,
 * raw `message.stream` `data` object, or serialized JSON string) comes from the
 * authoritative `team_system` projection and carries no ordinary teammate
 * identity fields (`sender_backend` / `sender_conversation_id` / member slot id).
 */
export function isAuthoritativeTeamSystemMessage(rawContent: unknown, position?: string): boolean {
  if (position !== undefined && position !== 'left') {
    return false;
  }
  if (hasRegularMemberIdentityFields(rawContent)) {
    return false;
  }
  if (typeof rawContent === 'string') {
    try {
      const parsed = JSON.parse(rawContent) as unknown;
      if (hasRegularMemberIdentityFields(parsed)) {
        return false;
      }
    } catch {
      return false;
    }
  }
  const normalized = normalizeTextMessageContent(rawContent);
  if (normalized.teammateMessage !== true || normalized.senderName !== TEAM_SYSTEM_SENDER_NAME) {
    return false;
  }
  if (hasRegularMemberIdentityFields(normalized)) {
    return false;
  }
  return true;
}

export function parseTeamContextResetNotice(content: string): TeamContextResetNotice | null {
  try {
    const value = JSON.parse(content) as Record<string, unknown>;
    if (
      value.kind === 'context_reset' &&
      typeof value.member_name === 'string' &&
      (value.runtime_status === 'ready' || value.runtime_status === 'dormant' || value.runtime_status === 'failed')
    ) {
      const receipt = normalizeLeaderAutoIdleResetReceipt(value.last_auto_idle_reset);
      return {
        kind: 'context_reset',
        member_name: value.member_name,
        runtime_status: value.runtime_status,
        ...(receipt ? { last_auto_idle_reset: receipt } : {}),
      };
    }
  } catch {
    // Ordinary teammate/system text is not a semantic notice.
  }
  return null;
}

export function extractAuthoritativeTeamContextResetNotice(
  rawContent: unknown,
  position?: string
): TeamContextResetNotice | null {
  if (!isAuthoritativeTeamSystemMessage(rawContent, position)) {
    return null;
  }
  const normalized = normalizeTextMessageContent(rawContent);
  if (typeof normalized.content !== 'string') {
    return null;
  }
  return parseTeamContextResetNotice(normalized.content);
}

export function extractAuthoritativeAutoIdleResetReceipt(
  rawContent: unknown,
  position?: string
): LeaderAutoIdleResetReceipt | null {
  const notice = extractAuthoritativeTeamContextResetNotice(rawContent, position);
  return notice?.last_auto_idle_reset ?? null;
}
