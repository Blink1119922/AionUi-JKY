/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

/**
 * Electron main-process single polling exit point for the 033 Cross-Team Inbox.
 *
 * In desktop mode, the main process owns the ONLY 15-second poller against
 * `GET /api/cross-team-inbox` so background/tray windows still receive timely
 * native notifications and the renderer never creates a second polling loop.
 *
 * Notifications carry ONLY a generic localized summary (never raw untrusted
 * notice text), reuse `showNotification` (focus/setting gates + kind-scoped
 * dedupe + `/team/<id>` click navigation), and isolate failures so badges and
 * activity cards are never blocked.
 */

import { ipcBridge } from '@/common';
import type {
  CrossTeamInboxSnapshot,
  CrossTeamInboxState,
  CrossTeamNotificationEvent,
  CrossTeamNotificationTrigger,
  CrossTeamRefreshOptions,
} from '@/common/types/team/crossTeamInbox';
import {
  CROSS_TEAM_POLL_INTERVAL_MS,
  createCrossTeamInboxPoller,
  type CrossTeamInboxPoller,
} from '@/common/utils/crossTeamInboxCore';
import i18n from '@process/services/i18n';
import { showNotification } from './notificationBridge';

const DESKTOP_LOCAL_USER_KEY = 'local';

export const formatDesktopCrossTeamNotificationBody = (trigger: CrossTeamNotificationTrigger): string => {
  if (trigger === 'failed') {
    return i18n.t('team.crossTeam.notification.failed', {
      defaultValue: 'A cross-team notice failed to deliver',
    });
  }
  return i18n.t('team.crossTeam.notification.pending', {
    defaultValue: 'New cross-team notice waiting for delivery',
  });
};

export type CrossTeamInboxBridgeDeps = {
  fetchSnapshot?: () => Promise<CrossTeamInboxSnapshot>;
  markReadRequest?: (noticeId: string) => Promise<CrossTeamInboxSnapshot>;
  emitStateChanged?: (state: CrossTeamInboxState) => void;
  notify?: (options: { title: string; body: string; team_id: string; dedupe_key: string }) => Promise<void>;
  pollIntervalMs?: number;
  now?: () => number;
};

export const createCrossTeamInboxBridgeController = (deps: CrossTeamInboxBridgeDeps = {}) => {
  const fetchSnapshot = deps.fetchSnapshot ?? (() => ipcBridge.crossTeamInbox.getSnapshot.invoke());
  const markReadRequest =
    deps.markReadRequest ?? ((noticeId: string) => ipcBridge.crossTeamInbox.markRead.invoke({ notice_id: noticeId }));
  const emitStateChanged =
    deps.emitStateChanged ?? ((state: CrossTeamInboxState) => ipcBridge.crossTeamInbox.desktopStateChanged.emit(state));
  const notify = deps.notify ?? ((options) => showNotification(options));

  const handleNotifications = async (events: CrossTeamNotificationEvent[]): Promise<void> => {
    await Promise.all(
      events.map(async (event) => {
        try {
          await notify({
            title: 'AionUi',
            body: formatDesktopCrossTeamNotificationBody(event.trigger),
            team_id: event.targetTeamId,
            dedupe_key: event.dedupeKey,
          });
        } catch (error) {
          console.error('[CrossTeamInboxBridge] Failed to deliver desktop notification:', error);
        }
      })
    );
  };

  const poller: CrossTeamInboxPoller = createCrossTeamInboxPoller({
    initialUserKey: DESKTOP_LOCAL_USER_KEY,
    pollIntervalMs: deps.pollIntervalMs ?? CROSS_TEAM_POLL_INTERVAL_MS,
    fetchSnapshot,
    markReadRequest,
    onStateChange: emitStateChanged,
    onNotifications: handleNotifications,
    now: deps.now,
  });

  return {
    start: () => poller.start(),
    stop: () => poller.stop(),
    isRunning: () => poller.isRunning(),
    getState: () => poller.getState(),
    refresh: (options?: CrossTeamRefreshOptions) => poller.refresh(options),
    markRead: (noticeId: string) => poller.markRead(noticeId),
  };
};

let singletonController: ReturnType<typeof createCrossTeamInboxBridgeController> | null = null;

const getController = () => {
  if (!singletonController) {
    singletonController = createCrossTeamInboxBridgeController();
  }
  return singletonController;
};

export function initCrossTeamInboxBridge(): void {
  const controller = getController();
  ipcBridge.crossTeamInbox.desktopGetState.provider(async () => controller.getState());
  ipcBridge.crossTeamInbox.desktopRefresh.provider(async (options) =>
    controller.refresh(typeof options === 'object' && options !== null ? options : undefined)
  );
  ipcBridge.crossTeamInbox.desktopMarkRead.provider(async ({ notice_id }) => controller.markRead(notice_id));
}

export function startCrossTeamInboxPolling(): void {
  getController().start();
}

export function stopCrossTeamInboxPolling(): void {
  singletonController?.stop();
}

export function resetCrossTeamInboxBridgeForTest(): void {
  singletonController?.stop();
  singletonController = null;
}
