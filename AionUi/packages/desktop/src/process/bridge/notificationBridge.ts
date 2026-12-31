/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

/**
 * System Notification Module
 *
 * Provides showNotification() for direct use in main process,
 * and registers an IPC provider so renderer can invoke it cross-process.
 */

import { getPlatformServices } from '@/common/platform';
import type {
  INotificationOptions,
  NotificationClickKind,
  NotificationNavigationTarget,
} from '@/common/adapter/ipcBridge';
import { ipcBridge } from '@/common';
import { electronNotification } from '@/common/electronSafe';
import { ProcessConfig } from '@process/utils/initStorage';
import type { BrowserWindow } from 'electron';
import path from 'path';
import fs from 'fs';

// Main window reference, used to gate on focus and to focus + navigate on click.
let mainWindowRef: BrowserWindow | null = null;

// Bounded set of seen kind-scoped dedupe keys so duplicate deliveries of the
// same event never trigger repeated OS notifications while distinct notification
// kinds (e.g. `team-completion:*` vs `cross-team:*`) never suppress each other.
const MAX_NOTIFICATION_DEDUPE_KEYS = 200;
const seenDedupeKeys = new Set<string>();

// Per-team active-turn dedupe map for leader backlog notifications (`team_id -> turn_id`),
// kept separate from the global 200-entry FIFO so heavy activity on other teams or
// unrelated notification kinds never evicts an active team's notified backlog turn.
const TEAM_BACKLOG_DEDUPE_PREFIX = 'team-backlog:';
const seenTeamBacklogTurnByTeam = new Map<string, string>();

export const resetNotificationDedupeForTest = (): void => {
  seenDedupeKeys.clear();
  seenTeamBacklogTurnByTeam.clear();
};

const parseTeamBacklogDedupe = (
  dedupeKey: string,
  explicitTeamId?: string
): { teamId: string; turnId: string } | null => {
  if (!dedupeKey.startsWith(TEAM_BACKLOG_DEDUPE_PREFIX)) {
    return null;
  }
  const rest = dedupeKey.slice(TEAM_BACKLOG_DEDUPE_PREFIX.length);
  if (explicitTeamId) {
    const expectedPrefix = `${explicitTeamId}:`;
    if (rest.startsWith(expectedPrefix) && rest.length > expectedPrefix.length) {
      return { teamId: explicitTeamId, turnId: rest.slice(expectedPrefix.length) };
    }
  }
  const sep = rest.indexOf(':');
  if (sep <= 0 || sep >= rest.length - 1) {
    return null;
  }
  return { teamId: rest.slice(0, sep), turnId: rest.slice(sep + 1) };
};

const resolveNotificationClickKind = (
  kind: NotificationClickKind | undefined,
  dedupeKey?: string
): NotificationClickKind | undefined => {
  if (kind) return kind;
  if (dedupeKey?.startsWith(TEAM_BACKLOG_DEDUPE_PREFIX)) {
    return 'team_backlog';
  }
  return undefined;
};

const rememberDedupeKey = (dedupeKey: string, teamId?: string): boolean => {
  const backlog = parseTeamBacklogDedupe(dedupeKey, teamId);
  if (backlog) {
    if (seenTeamBacklogTurnByTeam.get(backlog.teamId) === backlog.turnId) {
      return false;
    }
    seenTeamBacklogTurnByTeam.set(backlog.teamId, backlog.turnId);
    return true;
  }

  if (seenDedupeKeys.has(dedupeKey)) {
    return false;
  }
  seenDedupeKeys.add(dedupeKey);
  if (seenDedupeKeys.size > MAX_NOTIFICATION_DEDUPE_KEYS) {
    const oldest = seenDedupeKeys.values().next().value;
    if (oldest !== undefined) {
      seenDedupeKeys.delete(oldest);
    }
  }
  return true;
};

export const setNotificationMainWindow = (win: BrowserWindow): void => {
  mainWindowRef = win;
};

/**
 * Get app icon path for notifications
 */
const getNotificationIcon = (): string | undefined => {
  try {
    const resourcesPath = getPlatformServices().paths.isPackaged()
      ? process.resourcesPath
      : path.join(process.cwd(), 'resources');
    const iconPath = path.join(resourcesPath, 'app.png');
    if (fs.existsSync(iconPath)) {
      return iconPath;
    }
  } catch {
    // Ignore icon error, notification will still show
  }
  return undefined;
};

/**
 * Show a system notification.
 * Can be called directly from main process or via IPC from renderer.
 *
 * Skips when `system.notificationEnabled` is off, or when the main window is
 * already focused without an explicit foreground opt-in. When a real Electron notification is available,
 * clicking it focuses the main window and emits `notification.clicked` so the
 * renderer can navigate to the originating conversation.
 *
 * In non-Electron mode this falls back to the platform service, which is a no-op.
 */
export async function showNotification({
  title,
  body,
  conversation_id,
  team_id,
  dedupe_key,
  kind,
  allow_when_focused,
}: INotificationOptions): Promise<void> {
  // Check if notification is enabled
  const notificationEnabled = await ProcessConfig.get('system.notificationEnabled');
  if (notificationEnabled === false) {
    console.log('[Notification] Skipped: notifications are disabled in settings');
    return;
  }

  if (allow_when_focused !== true && mainWindowRef && !mainWindowRef.isDestroyed() && mainWindowRef.isFocused()) {
    console.log('[Notification] Skipped: main window is focused');
    return;
  }

  if (dedupe_key && !rememberDedupeKey(dedupe_key, team_id)) {
    console.log(`[Notification] Skipped duplicate dedupe_key=${dedupe_key}`);
    return;
  }

  const iconPath = getNotificationIcon();
  const clickPayload: NotificationNavigationTarget = {};
  if (team_id) clickPayload.team_id = team_id;
  if (conversation_id) clickPayload.conversation_id = conversation_id;
  const clickKind = resolveNotificationClickKind(kind, dedupe_key);
  if (clickKind) clickPayload.kind = clickKind;

  // Prefer a real Electron notification so the click can focus + navigate.
  if (electronNotification) {
    try {
      const notification = new electronNotification({ title, body, ...(iconPath ? { icon: iconPath } : {}) });
      notification.on('click', () => {
        const win = mainWindowRef;
        if (win && !win.isDestroyed()) {
          if (win.isMinimized()) win.restore();
          win.show();
          win.focus();
        }
        ipcBridge.notification.clicked.emit(clickPayload);
      });
      notification.show();
      console.log(`[Notification] show() called (isSupported=${electronNotification.isSupported()})`);
    } catch (error) {
      console.error('[Notification] Error creating notification:', error);
    }
    return;
  }

  // Non-Electron fallback (no-op in node mode).
  try {
    getPlatformServices().notification.send({ title, body, icon: iconPath });
  } catch (error) {
    console.error('[Notification] Error creating notification:', error);
  }
}

/**
 * Register IPC provider so renderer can trigger notifications cross-process.
 */
export function initNotificationBridge(): void {
  ipcBridge.notification.show.provider(async (options) => {
    await showNotification(options);
  });
}
