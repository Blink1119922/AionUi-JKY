/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

/**
 * Framework-free core for WebUI browser notifications: pure gating and a
 * controller that turns conversation events into notification payloads.
 * Kept free of React / DOM globals so it is unit-testable in the node project.
 */

export type NotificationPermissionState = 'default' | 'granted' | 'denied';

export type NotificationGate = {
  isElectron: boolean;
  hasNotificationApi: boolean;
  isSecureContext: boolean;
  permission: NotificationPermissionState;
  settingEnabled: boolean;
  documentHidden: boolean;
  allowWhenFocused?: boolean;
};

export const shouldShowNotification = (gate: NotificationGate): boolean =>
  !gate.isElectron &&
  gate.hasNotificationApi &&
  gate.isSecureContext &&
  gate.permission === 'granted' &&
  gate.settingEnabled &&
  (gate.documentHidden || gate.allowWhenFocused === true);

/**
 * Max length of a conversation name embedded in a turn-completed notification.
 * The name sits at the front of the body, so anything longer is truncated with
 * a trailing ellipsis (keep the beginning, where the title's meaning is). Kept
 * as a constant so it is easy to tune in one place.
 */
export const CONVERSATION_NAME_MAX_LENGTH = 20;

/**
 * Trim a conversation name and cap it at `maxLength`, appending an ellipsis when
 * it overflows. Keeps the leading characters (front-loaded titles read best).
 */
export const truncateConversationName = (name: string, maxLength: number = CONVERSATION_NAME_MAX_LENGTH): string => {
  const trimmed = name.trim();
  if (trimmed.length <= maxLength) return trimmed;
  return `${trimmed.slice(0, maxLength)}…`;
};

export type NotificationKind = 'confirmation' | 'turnCompleted';

export type NotificationDedupeKind =
  | 'team-completion'
  | 'team-backlog'
  | 'cross-team'
  | 'turn-completed'
  | 'confirmation';

/**
 * Builds a kind-scoped deduplication identifier so distinct notification
 * categories (e.g. team completion vs. cross-team alerts) never suppress each
 * other even when targeting the same team or event id.
 */
export const buildNotificationDedupeKey = (kind: NotificationDedupeKind | string, id: string): string =>
  `${kind}:${id}`;

export type NotificationPayload = {
  body: string;
  conversationId?: string;
  kind: NotificationKind;
};

export type BrowserNotificationDeps = {
  /**
   * Whether a notification may be shown right now. The WebUI path derives this
   * from the browser gate (`shouldShowNotification`); the desktop path uses its
   * own condition (window focus is checked in the main process). Injecting the
   * predicate keeps this controller — and its turn-finish detection / dedup —
   * shared across both paths.
   */
  shouldShow: () => boolean;
  show: (payload: NotificationPayload) => void;
  /**
   * Build the notification body for a given kind. `conversationId` is provided
   * so the turn-completed body can name the originating conversation; the
   * confirmation body ignores it.
   */
  bodyFor: (kind: NotificationKind, conversationId?: string) => string;
  /**
   * Returns true when `conversationId` belongs to a team member session.
   * Per-member `finish` frames are suppressed so whole-team completion
   * notifications fire once via the team run lifecycle instead of once per
   * member turn; confirmation frames (`acp_permission`/`permission`/`ask`)
   * remain unaffected.
   */
  isTeamMemberConversation?: (conversationId: string) => boolean | Promise<boolean>;
};

/**
 * Shape of a conversation response-stream message (`message.stream`). Both the
 * turn-finish and permission-request signals ride this single channel, keyed
 * by `type` — there is no separate `confirmation.add` / `turn.completed`
 * channel in a real conversation.
 */
export type StreamMessage = {
  type?: string;
  conversation_id?: string;
  turn_id?: string;
  /** Stable per-message id, used to dedup repeated confirmation frames
   *  (e.g. a reconnect replay re-delivering the same permission request). */
  msg_id?: string;
};

// Stream `type` values that represent the agent blocking on the user: a tool
// permission request (`acp_permission` from ACP; `permission` too from aionrs)
// or a structured question (`ask`, AskUserQuestion). All surface the same
// "needs your input" notification.
const CONFIRMATION_TYPES = new Set(['acp_permission', 'permission', 'ask']);

export const createBrowserNotificationController = (deps: BrowserNotificationDeps) => {
  // Track the last turn we actually notified for, so repeated finish events
  // for the same turn don't fire duplicate notifications.
  let lastNotifiedTurnId: string | null = null;
  // Confirmation frames we have already notified for (keyed by
  // conversation_id + msg_id), so a reconnect replay of the same request does
  // not fire a duplicate. Best-effort per controller lifetime, mirroring the
  // turn dedup above.
  const notifiedConfirmationKeys = new Set<string>();

  let disposed = false;
  const showFinish = (message: StreamMessage) => {
    if (disposed) return;
    if (message.turn_id && message.turn_id === lastNotifiedTurnId) return;
    if (!deps.shouldShow()) return;
    lastNotifiedTurnId = message.turn_id ?? null;
    deps.show({
      body: deps.bodyFor('turnCompleted', message.conversation_id),
      conversationId: message.conversation_id,
      kind: 'turnCompleted',
    });
  };
  const onStreamMessage = (message: StreamMessage): void => {
    if (!message?.type) return;

    if (CONFIRMATION_TYPES.has(message.type)) {
      const dedupKey = message.msg_id ? `${message.conversation_id ?? ''}:${message.msg_id}` : null;
      if (dedupKey && notifiedConfirmationKeys.has(dedupKey)) return;
      if (!deps.shouldShow()) return;
      if (dedupKey) notifiedConfirmationKeys.add(dedupKey);
      deps.show({
        body: deps.bodyFor('confirmation', message.conversation_id),
        conversationId: message.conversation_id,
        kind: 'confirmation',
      });
      return;
    }

    if (message.type === 'finish') {
      if (!deps.shouldShow()) return;
      const member = message.conversation_id ? deps.isTeamMemberConversation?.(message.conversation_id) : false;
      if (!member) showFinish(message);
      else if (member !== true)
        void member.then(
          (isMember) => {
            if (!isMember) showFinish(message);
          },
          () => showFinish(message)
        );
    }
  };

  return {
    onStreamMessage,
    dispose: () => {
      disposed = true;
    },
  };
};
