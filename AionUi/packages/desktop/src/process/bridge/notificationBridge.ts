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
import type { INotificationOptions } from '@/common/adapter/ipcBridge';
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

export const resetNotificationDedupeForTest = (): void => {
  seenDedupeKeys.clear();
};

const rememberDedupeKey = (dedupeKey: string): boolean => {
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

  if (dedupe_key && !rememberDedupeKey(dedupe_key)) {
    console.log(`[Notification] Skipped duplicate dedupe_key=${dedupe_key}`);
    return;
  }

  const iconPath = getNotificationIcon();
  const clickPayload: { conversation_id?: string; team_id?: string } = {};
  if (team_id) clickPayload.team_id = team_id;
  if (conversation_id) clickPayload.conversation_id = conversation_id;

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
