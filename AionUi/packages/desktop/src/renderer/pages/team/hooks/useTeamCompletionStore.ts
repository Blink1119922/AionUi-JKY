/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { ipcBridge } from '@/common';
import { ORPHAN_RECONCILE_DELAY_MS } from './useTeamRunView';
import * as AuthContextModule from '@renderer/hooks/context/AuthContext';
import { configService } from '@/common/config/configService';
import type {
  ITeamAgentSpawnedEvent,
  ITeamChildTurnEvent,
  ITeamCreatedEvent,
  ITeamRemovedEvent,
  ITeamRenamedEvent,
  ITeamRunEvent,
  ITeamSlotWork,
  ITeamSlotWorkChangedEvent,
  TTeam,
} from '@/common/types/team/teamTypes';
import {
  shouldShowNotification,
  truncateConversationName,
  type NotificationPermissionState,
} from '@/renderer/hooks/system/notification/browserNotificationCore';
import { isElectronDesktop } from '@/renderer/utils/platform';
import type { TFunction } from 'i18next';
import { useCallback, useEffect, useLayoutEffect, useRef, useSyncExternalStore } from 'react';
import { useTranslation } from 'react-i18next';
import { useLocation, useNavigate } from 'react-router-dom';
import {
  createInitialTeamCompletionState,
  extractActiveTeamId,
  isTeamActivelyViewed,
  markAllTeamCompletionsViewed,
  markTeamCompletionViewed,
  pruneTeamCompletions,
  readStoredTeamCompletionUnread,
  reduceTeamChildTurnEvent,
  reduceTeamRunEvent,
  reduceTeamRunStateReconcile,
  reduceTeamSlotWorkChanged,
  writeStoredTeamCompletionUnread,
  type TeamCompletionContext,
  type TeamCompletionNotification,
  type TeamCompletionState,
  type TeamCompletionUnreadMap,
} from '../utils/teamCompletionCore';
import {
  clearPendingTeamBacklogNotification,
  clearTransientTeamBacklogNotificationState,
  collectSlotWorkFromRunState,
  createInitialTeamBacklogNotificationState,
  evaluateLeadBacklogNotification,
  markTeamBacklogNotificationDelivered,
  pruneTeamBacklogNotificationState,
  pruneTeamBacklogNotificationStates,
  registerTeamBacklogObserver,
  type TeamBacklogNotificationState,
  type TeamLeadBacklogNotification,
} from '../utils/teamBacklogNotificationCore';

const listeners = new Set<() => void>();

let currentUserId = 'system_default_user';
let scopeEpoch = 0;
let registryLoaded = false;
let membershipRequest: Promise<TTeam[]> | undefined;
let storeState: TeamCompletionState = createInitialTeamCompletionState(readStoredTeamCompletionUnread(currentUserId));
let backlogState: TeamBacklogNotificationState = createInitialTeamBacklogNotificationState();
let unreadSnapshot: TeamCompletionUnreadMap = storeState.unreadByTeam;
let teamNamesById = new Map<string, string>();
let teamAssistantConversationIds = new Set<string>();
let currentActiveTeamId: string | null = null;
const activeBrowserNotifications = new Set<Notification>();

const closeActiveBrowserNotifications = (): void => {
  for (const notification of activeBrowserNotifications) {
    try {
      notification.close();
    } catch {
      // Ignore close failures on synthetic or already-closed Notification instances.
    }
  }
  activeBrowserNotifications.clear();
};

const invalidateActiveScope = (): number => {
  scopeEpoch += 1;
  closeActiveBrowserNotifications();
  return scopeEpoch;
};

const trackBrowserNotification = (notification: Notification): void => {
  activeBrowserNotifications.add(notification);
  try {
    notification.addEventListener('close', () => {
      activeBrowserNotifications.delete(notification);
    });
  } catch {
    // Ignore if synthetic Notification double does not support close listeners.
  }
};

const isWindowForegroundNow = (): boolean => {
  if (typeof document === 'undefined') return true;
  if (document.hidden) return false;
  return typeof document.hasFocus === 'function' ? document.hasFocus() : true;
};

const getCompletionContext = (): TeamCompletionContext => ({
  activeTeamId: currentActiveTeamId,
  isWindowForeground: isWindowForegroundNow(),
  now: Date.now(),
});

const emitChange = () => {
  unreadSnapshot = storeState.unreadByTeam;
  listeners.forEach((listener) => listener());
};

const commitState = (nextState: TeamCompletionState, persistUnread: boolean) => {
  const prevUnread = storeState.unreadByTeam;
  storeState = nextState;
  if (persistUnread) {
    writeStoredTeamCompletionUnread(currentUserId, storeState.unreadByTeam);
  }
  if (prevUnread !== storeState.unreadByTeam) {
    emitChange();
  }
};

const subscribeStore = (listener: () => void) => {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
};

const getUnreadSnapshot = (): TeamCompletionUnreadMap => unreadSnapshot;

/**
 * Syncs the loaded team list into the completion store so notifications can
 * resolve team names and per-member conversation finishes can be suppressed.
 */
export const syncTeamCompletionRegistry = (teams: TTeam[], userId = currentUserId): void => {
  if (userId !== currentUserId) return;
  registryLoaded = true;
  const nextNames = new Map<string, string>();
  const nextConversationIds = new Set<string>();
  const existingTeamIds: string[] = [];

  for (const team of teams) {
    existingTeamIds.push(team.id);
    if (team.name?.trim()) {
      nextNames.set(team.id, team.name.trim());
    }
    for (const assistant of team.assistants ?? []) {
      if (assistant.conversation_id) {
        nextConversationIds.add(assistant.conversation_id);
      }
    }
  }

  teamNamesById = nextNames;
  teamAssistantConversationIds = nextConversationIds;
  backlogState = pruneTeamBacklogNotificationStates(backlogState, existingTeamIds);

  const pruned = pruneTeamCompletions(storeState, existingTeamIds);
  if (pruned.unreadChanged) {
    commitState(pruned.state, true);
  } else {
    storeState = pruned.state;
  }
};

export const isKnownTeamAssistantConversation = (conversationId: string): boolean => {
  return teamAssistantConversationIds.has(conversationId);
};

// Until the sidebar list loads, share one membership lookup across concurrent finishes.
export const resolveTeamAssistantConversation = (id: string): boolean | Promise<boolean> => {
  if (registryLoaded || isKnownTeamAssistantConversation(id)) return isKnownTeamAssistantConversation(id);
  const owner = currentUserId;
  if (!membershipRequest) {
    const request = Promise.resolve().then(() => ipcBridge.team.list.invoke({ user_id: owner }));
    membershipRequest = request;
    const clear = () => {
      if (membershipRequest === request) membershipRequest = undefined;
    };
    void request.then(clear, clear);
  }
  return membershipRequest.then(
    (teams) =>
      owner !== currentUserId ||
      teamAssistantConversationIds.has(id) ||
      teams.some((team) => team.assistants?.some((assistant) => assistant.conversation_id === id)),
    () => owner !== currentUserId || teamAssistantConversationIds.has(id)
  );
};

export const markTeamCompletionViewedAction = (teamId: string): void => {
  const next = markTeamCompletionViewed(storeState, teamId);
  if (next !== storeState) {
    commitState(next, true);
  }
};

export const markAllTeamCompletionsViewedAction = (): void => {
  const next = markAllTeamCompletionsViewed(storeState);
  if (next !== storeState) {
    commitState(next, true);
  }
};

const loadAccount = (userId: string) => {
  invalidateActiveScope();
  currentUserId = userId;
  registryLoaded = false;
  membershipRequest = undefined;
  storeState = createInitialTeamCompletionState(readStoredTeamCompletionUnread(userId));
  backlogState = createInitialTeamBacklogNotificationState();
  unreadSnapshot = storeState.unreadByTeam;
  teamNamesById = new Map();
  teamAssistantConversationIds = new Set();
  currentActiveTeamId = null;
  emitChange();
};

const clearAccountForLogout = () => {
  invalidateActiveScope();
  currentUserId = '';
  registryLoaded = false;
  membershipRequest = undefined;
  storeState = createInitialTeamCompletionState({});
  backlogState = createInitialTeamBacklogNotificationState();
  unreadSnapshot = storeState.unreadByTeam;
  teamNamesById = new Map();
  teamAssistantConversationIds = new Set();
  currentActiveTeamId = null;
  emitChange();
};

const handleAuthScopeChange = (scopeKey: string): void => {
  if (scopeKey === '') {
    if (currentUserId !== '') {
      clearAccountForLogout();
    } else {
      invalidateActiveScope();
    }
    return;
  }

  const nextUserId =
    scopeKey === '__local__' ? 'system_default_user' : scopeKey.startsWith('user:') ? scopeKey.slice(5) : '';
  if (nextUserId && currentUserId !== '' && currentUserId !== nextUserId) {
    clearAccountForLogout();
  }
};

const subscribeAuthScopeIfAvailable = Object.prototype.hasOwnProperty.call(AuthContextModule, 'subscribeAuthScope')
  ? AuthContextModule.subscribeAuthScope
  : undefined;

if (typeof subscribeAuthScopeIfAvailable === 'function') {
  subscribeAuthScopeIfAvailable(handleAuthScopeChange);
}

export const resetTeamCompletionStoreForTest = (options?: { preserveStorage?: boolean }): void => {
  if (!options?.preserveStorage) writeStoredTeamCompletionUnread('system_default_user', {});
  loadAccount('system_default_user');
};

const formatTeamNotificationBody = (
  t: TFunction,
  outcome: TeamCompletionNotification['outcome'],
  teamName?: string
): string => {
  const trimmedName = teamName?.trim();
  const displayName = trimmedName ? truncateConversationName(trimmedName) : undefined;

  if (outcome === 'failed') {
    return displayName
      ? t('team.notification.runFailedNamed', { name: displayName })
      : t('team.notification.runFailed');
  }
  if (outcome === 'cancelled') {
    return displayName
      ? t('team.notification.runCancelledNamed', { name: displayName })
      : t('team.notification.runCancelled');
  }
  return displayName
    ? t('team.notification.runCompletedNamed', { name: displayName })
    : t('team.notification.runCompleted');
};

const formatLeadBacklogNotificationBody = (
  t: TFunction,
  count: number,
  waitMinutes: number,
  teamName?: string
): string => {
  const trimmedName = teamName?.trim();
  const displayName = trimmedName ? truncateConversationName(trimmedName) : undefined;

  if (displayName) {
    return t('team.notification.leadBacklogNamed', {
      name: displayName,
      count,
      minutes: waitMinutes,
      defaultValue: '"{{name}}" leader is busy: {{count}} message(s) waiting in queue (oldest {{minutes}} min)',
    });
  }
  return t('team.notification.leadBacklog', {
    count,
    minutes: waitMinutes,
    defaultValue: 'Team leader is busy: {{count}} message(s) waiting in queue (oldest {{minutes}} min)',
  });
};

const resolveTeamDisplayName = (
  teamId: string,
  isScopeActive: () => boolean,
  deliver: (teamName?: string) => void
): void => {
  if (!isScopeActive()) return;
  const cachedName = teamNamesById.get(teamId);
  if (cachedName) {
    deliver(cachedName);
    return;
  }

  const teamGet = ipcBridge.team?.get?.invoke;
  if (!teamGet) {
    deliver(undefined);
    return;
  }

  void Promise.resolve(teamGet({ id: teamId }))
    .then((team) => {
      if (!isScopeActive()) return;
      const resolvedName = team?.name?.trim();
      if (resolvedName) {
        teamNamesById.set(teamId, resolvedName);
      }
      for (const assistant of team?.assistants ?? []) {
        if (assistant.conversation_id) {
          teamAssistantConversationIds.add(assistant.conversation_id);
        }
      }
      deliver(resolvedName);
    })
    .catch(() => {
      if (!isScopeActive()) return;
      deliver(undefined);
    });
};

/**
 * App-level hook (mounted once in Layout) that tracks whole-team run completion,
 * maintains persistent unviewed markers, and fires a single system/browser
 * notification per whole-team completion.
 *
 * Note on closed-app limitation: AionCore's `TeamRunManager` is in-memory only
 * and `GET /api/teams/{id}/run-state` only exposes active runs, so completions
 * occurring while the client is closed cannot be inferred on next launch; marks
 * recorded while running persist across restarts via localStorage.
 */
export const useTeamCompletionSync = (): void => {
  const { user, status } = AuthContextModule.useAuth();
  const isAuthenticated = status === undefined || status === 'authenticated';
  const userId = isAuthenticated ? (user?.id ?? 'system_default_user') : '';
  useLayoutEffect(() => {
    if (!isAuthenticated) {
      if (currentUserId !== '') clearAccountForLogout();
      else invalidateActiveScope();
      return;
    }
    if (userId !== currentUserId) loadAccount(userId);
  }, [isAuthenticated, userId]);
  const location = useLocation();
  const navigate = useNavigate();
  const { t } = useTranslation();
  const tRef = useRef(t);
  const navigateRef = useRef(navigate);
  tRef.current = t;
  navigateRef.current = navigate;

  const dispatchNotification = useCallback((notification: TeamCompletionNotification, isScopeActive: () => boolean) => {
    if (!isScopeActive()) return;
    const settingEnabled = configService.get('system.notificationEnabled') !== false;
    if (!settingEnabled) return;

    const deliver = (teamName?: string) => {
      if (!isScopeActive() || storeState.unreadByTeam[notification.teamId]?.runId !== notification.runId) return;
      if (configService.get('system.notificationEnabled') === false) return;
      const allowWhenFocused = currentActiveTeamId !== notification.teamId;
      const body = formatTeamNotificationBody(tRef.current, notification.outcome, teamName);

      if (isElectronDesktop()) {
        void ipcBridge.notification?.show?.invoke({
          title: 'AionUi',
          body,
          team_id: notification.teamId,
          dedupe_key: notification.dedupeKey,
          allow_when_focused: allowWhenFocused,
        });
        return;
      }

      if (typeof window === 'undefined' || !('Notification' in window) || !window.isSecureContext) {
        return;
      }

      const allowed = shouldShowNotification({
        isElectron: false,
        hasNotificationApi: 'Notification' in window,
        isSecureContext: window.isSecureContext,
        permission: Notification.permission as NotificationPermissionState,
        settingEnabled: configService.get('system.notificationEnabled') !== false,
        documentHidden: !isWindowForegroundNow(),
        allowWhenFocused,
      });
      if (!allowed) return;

      try {
        const browserNotification = new Notification('AionUi', {
          body,
          tag: notification.dedupeKey,
        });
        trackBrowserNotification(browserNotification);
        browserNotification.addEventListener('click', () => {
          if (!isScopeActive()) return;
          window.focus();
          markTeamCompletionViewedAction(notification.teamId);
          void navigateRef.current(`/team/${notification.teamId}`);
          activeBrowserNotifications.delete(browserNotification);
          browserNotification.close();
        });
      } catch (error) {
        console.error('[useTeamCompletionSync] Failed to show browser notification:', error);
      }
    };

    resolveTeamDisplayName(notification.teamId, isScopeActive, deliver);
  }, []);

  const dispatchBacklogNotification = useCallback(
    (notification: TeamLeadBacklogNotification, isScopeActive: () => boolean) => {
      if (!isScopeActive()) return;
      const settingEnabled = configService.get('system.notificationEnabled') !== false;
      if (!settingEnabled) {
        backlogState = clearPendingTeamBacklogNotification(backlogState, notification.teamId, notification.turnId);
        return;
      }

      const deliver = (teamName?: string) => {
        if (!isScopeActive()) return;
        if (
          backlogState.activeTurnByTeam[notification.teamId] !== notification.turnId ||
          backlogState.notifiedTurnByTeam[notification.teamId] === notification.turnId
        ) {
          backlogState = clearPendingTeamBacklogNotification(backlogState, notification.teamId, notification.turnId);
          return;
        }
        if (
          configService.get('system.notificationEnabled') === false ||
          isTeamActivelyViewed(notification.teamId, currentActiveTeamId, isWindowForegroundNow())
        ) {
          backlogState = clearPendingTeamBacklogNotification(backlogState, notification.teamId, notification.turnId);
          return;
        }
        const allowWhenFocused = currentActiveTeamId !== notification.teamId;
        const body = formatLeadBacklogNotificationBody(
          tRef.current,
          notification.count,
          notification.waitMinutes,
          teamName
        );

        if (isElectronDesktop()) {
          const showNotification = ipcBridge.notification?.show?.invoke;
          if (!showNotification) {
            backlogState = clearPendingTeamBacklogNotification(backlogState, notification.teamId, notification.turnId);
            return;
          }
          backlogState = markTeamBacklogNotificationDelivered(backlogState, notification.teamId, notification.turnId);
          void showNotification({
            title: 'AionUi',
            body,
            team_id: notification.teamId,
            dedupe_key: notification.dedupeKey,
            kind: 'team_backlog',
            allow_when_focused: allowWhenFocused,
          });
          return;
        }

        if (typeof window === 'undefined' || !('Notification' in window) || !window.isSecureContext) {
          backlogState = clearPendingTeamBacklogNotification(backlogState, notification.teamId, notification.turnId);
          return;
        }

        const allowed = shouldShowNotification({
          isElectron: false,
          hasNotificationApi: 'Notification' in window,
          isSecureContext: window.isSecureContext,
          permission: Notification.permission as NotificationPermissionState,
          settingEnabled: configService.get('system.notificationEnabled') !== false,
          documentHidden: !isWindowForegroundNow(),
          allowWhenFocused,
        });
        if (!allowed) {
          backlogState = clearPendingTeamBacklogNotification(backlogState, notification.teamId, notification.turnId);
          return;
        }

        try {
          const browserNotification = new Notification('AionUi', {
            body,
            tag: notification.dedupeKey,
          });
          backlogState = markTeamBacklogNotificationDelivered(backlogState, notification.teamId, notification.turnId);
          trackBrowserNotification(browserNotification);
          browserNotification.addEventListener('click', () => {
            if (!isScopeActive()) return;
            window.focus();
            void navigateRef.current(`/team/${notification.teamId}`);
            activeBrowserNotifications.delete(browserNotification);
            browserNotification.close();
          });
        } catch (error) {
          backlogState = clearPendingTeamBacklogNotification(backlogState, notification.teamId, notification.turnId);
          console.error('[useTeamCompletionSync] Failed to show backlog browser notification:', error);
        }
      };

      resolveTeamDisplayName(notification.teamId, isScopeActive, deliver);
    },
    []
  );

  // Keep active team id synced with router pathname and clear unread when
  // viewing a team in the foreground.
  useEffect(() => {
    if (!isAuthenticated) {
      currentActiveTeamId = null;
      return;
    }
    const activeTeamId = extractActiveTeamId(location.pathname);
    currentActiveTeamId = activeTeamId;
    if (activeTeamId && isWindowForegroundNow()) {
      markTeamCompletionViewedAction(activeTeamId);
    }
    return () => {
      currentActiveTeamId = null;
    };
  }, [isAuthenticated, location.pathname, userId]);

  // Clear the active team's unread marker when the window regains focus or
  // becomes visible again while already sitting on that team route.
  useEffect(() => {
    if (!isAuthenticated || typeof window === 'undefined' || typeof document === 'undefined') return;
    const handleForeground = () => {
      if (currentActiveTeamId && isWindowForegroundNow()) {
        markTeamCompletionViewedAction(currentActiveTeamId);
      }
    };
    window.addEventListener('focus', handleForeground);
    document.addEventListener('visibilitychange', handleForeground);
    return () => {
      window.removeEventListener('focus', handleForeground);
      document.removeEventListener('visibilitychange', handleForeground);
    };
  }, [isAuthenticated]);

  // Subscribe to team lifecycle events once at Layout level so completions are
  // never missed when the sidebar is collapsed or showing SettingsSider.
  useEffect(() => {
    if (!isAuthenticated) return;
    const teamBridge = ipcBridge.team;
    if (!teamBridge?.runCompleted?.on) return;

    let disposed = false;
    const mountEpoch = invalidateActiveScope();
    const mountOwner = userId;
    const isScopeActive = () => !disposed && scopeEpoch === mountEpoch && currentUserId === mountOwner;
    const versions = new Map<string, number>();
    const pendingTimers = new Map<string, ReturnType<typeof setTimeout>>();
    const inFlight = new Set<string>();
    const recordLiveEvent = (id: string) => versions.set(id, (versions.get(id) ?? 0) + 1);

    const schedulePending = (id: string) => {
      if (!storeState.pendingSettlementByTeam[id]) {
        clearTimeout(pendingTimers.get(id));
        pendingTimers.delete(id);
      } else if (isScopeActive() && !pendingTimers.has(id) && !inFlight.has(id)) {
        pendingTimers.set(
          id,
          setTimeout(() => {
            pendingTimers.delete(id);
            if (isScopeActive() && storeState.pendingSettlementByTeam[id]) void reconcile(id);
          }, ORPHAN_RECONCILE_DELAY_MS)
        );
      }
    };

    const apply = (id: string, reduced: ReturnType<typeof reduceTeamRunEvent>) => {
      if (!isScopeActive()) return;
      commitState(reduced.state, reduced.unreadChanged);
      schedulePending(id);
      if (reduced.notification) dispatchNotification(reduced.notification, isScopeActive);
    };

    const inspectSlotWorkForBacklog = (teamId: string, slotWorks: readonly ITeamSlotWork[] | undefined) => {
      if (!isScopeActive()) return;
      const settingEnabled = configService.get('system.notificationEnabled') !== false;
      const suppressDelivery =
        !settingEnabled || isTeamActivelyViewed(teamId, currentActiveTeamId, isWindowForegroundNow());
      const evaluated = evaluateLeadBacklogNotification(backlogState, teamId, slotWorks, {
        nowMs: Date.now(),
        suppressDelivery,
      });
      backlogState = evaluated.state;
      if (evaluated.notification) {
        dispatchBacklogNotification(evaluated.notification, isScopeActive);
      }
    };

    const reconcile = async (id: string) => {
      if (!isScopeActive() || !teamBridge.getRunState?.invoke || inFlight.has(id)) return;
      inFlight.add(id);
      const version = versions.get(id);
      try {
        const snapshot = await teamBridge.getRunState.invoke({ team_id: id });
        if (!isScopeActive() || !snapshot) return;
        if (version === versions.get(id)) {
          apply(id, reduceTeamRunStateReconcile(storeState, id, snapshot, getCompletionContext()));
          inspectSlotWorkForBacklog(id, collectSlotWorkFromRunState(snapshot));
        }
      } catch {
        // Retain local state on failure.
      } finally {
        inFlight.delete(id);
        if (isScopeActive()) {
          // Pending settlements use the bounded retry interval even under a burst of events.
          if (storeState.pendingSettlementByTeam[id]) schedulePending(id);
          else if (version !== versions.get(id) && (storeState.unreadByTeam[id] || storeState.activeRunsByTeam[id])) {
            void reconcile(id);
          }
        }
      }
    };

    const handleRunEvent = (event: ITeamRunEvent) => {
      if (!isScopeActive()) return;
      recordLiveEvent(event.team_id);
      apply(event.team_id, reduceTeamRunEvent(storeState, event, getCompletionContext()));
      inspectSlotWorkForBacklog(event.team_id, event.slot_work);
    };

    const handleSlotWorkChanged = (event: ITeamSlotWorkChangedEvent) => {
      if (!isScopeActive()) return;
      recordLiveEvent(event.team_id);
      apply(event.team_id, reduceTeamSlotWorkChanged(storeState, event, getCompletionContext()));
      inspectSlotWorkForBacklog(event.team_id, [event.slot_work]);
    };

    const handleChildTurnEvent = (event: ITeamChildTurnEvent) => {
      if (!isScopeActive()) return;
      recordLiveEvent(event.team_id);
      storeState = reduceTeamChildTurnEvent(storeState, event);
    };

    const handleTeamCreated = (event: ITeamCreatedEvent) => {
      if (!isScopeActive()) return;
      if (event?.team_id && event.team_name?.trim()) {
        teamNamesById.set(event.team_id, event.team_name.trim());
      }
    };

    const handleTeamRenamed = (event: ITeamRenamedEvent) => {
      if (!isScopeActive()) return;
      if (event?.team_id && event.team_name?.trim()) {
        teamNamesById.set(event.team_id, event.team_name.trim());
      }
    };

    const handleTeamRemoved = (event: ITeamRemovedEvent) => {
      if (!isScopeActive() || !event?.team_id) return;
      recordLiveEvent(event.team_id);
      teamNamesById.delete(event.team_id);
      backlogState = pruneTeamBacklogNotificationState(backlogState, event.team_id);
      const remainingIds = Array.from(
        new Set([
          ...Object.keys(storeState.unreadByTeam),
          ...Object.keys(storeState.activeRunsByTeam),
          ...Object.keys(storeState.slotStatesByTeam),
          ...Object.keys(storeState.pendingSettlementByTeam),
        ])
      ).filter((id) => id !== event.team_id);
      const pruned = pruneTeamCompletions(storeState, remainingIds);
      commitState(pruned.state, pruned.unreadChanged);
    };

    const handleAgentSpawned = (event: ITeamAgentSpawnedEvent) => {
      if (!isScopeActive()) return;
      const assistant = event?.assistant ?? event?.agent;
      if (assistant?.conversation_id) {
        teamAssistantConversationIds.add(assistant.conversation_id);
      }
    };

    const reconcileTrackedTeams = () => {
      if (!isScopeActive()) return;
      const activeSlotTeamIds = Object.entries(storeState.slotStatesByTeam)
        .filter(([, slots]) =>
          Object.values(slots).some(
            (slotState) => slotState === 'queued' || slotState === 'starting' || slotState === 'running'
          )
        )
        .map(([teamId]) => teamId);
      const teamIds = new Set<string>([
        ...Object.keys(storeState.unreadByTeam),
        ...Object.keys(storeState.pendingSettlementByTeam),
        ...Object.keys(storeState.activeRunsByTeam),
        ...activeSlotTeamIds,
      ]);
      for (const teamId of teamIds) void reconcile(teamId);
    };

    // On startup, verify persisted unread teams are not already running again.
    reconcileTrackedTeams();

    const cleanups: Array<() => void> = [registerTeamBacklogObserver(inspectSlotWorkForBacklog)];
    const register = <T>(emitter: { on: (cb: (payload: T) => void) => () => void } | undefined, cb: (p: T) => void) => {
      if (emitter?.on) {
        cleanups.push(emitter.on(cb));
      }
    };

    register(teamBridge.runAccepted, handleRunEvent);
    register(teamBridge.runStarted, handleRunEvent);
    register(teamBridge.runUpdated, handleRunEvent);
    register(teamBridge.runCompleted, handleRunEvent);
    register(teamBridge.runCancelled, handleRunEvent);
    register(teamBridge.runFailed, handleRunEvent);
    register(teamBridge.slotWorkChanged, handleSlotWorkChanged);
    register(teamBridge.childTurnCompleted, handleChildTurnEvent);
    register(teamBridge.childTurnCancelled, handleChildTurnEvent);
    register(teamBridge.created, handleTeamCreated);
    register(teamBridge.renamed, handleTeamRenamed);
    register(teamBridge.removed, handleTeamRemoved);
    register(teamBridge.agentSpawned, handleAgentSpawned);
    register(ipcBridge.realtime?.reconnected, () => {
      reconcileTrackedTeams();
    });

    return () => {
      disposed = true;
      invalidateActiveScope();
      backlogState = clearTransientTeamBacklogNotificationState(backlogState);
      pendingTimers.forEach((timer) => clearTimeout(timer));
      cleanups.forEach((dispose) => dispose());
    };
  }, [dispatchBacklogNotification, dispatchNotification, isAuthenticated, userId]);
};

export const useTeamCompletionUnread = () => {
  const unreadByTeam = useSyncExternalStore(subscribeStore, getUnreadSnapshot, getUnreadSnapshot);
  const markTeamViewed = useCallback((teamId: string) => {
    markTeamCompletionViewedAction(teamId);
  }, []);
  const markAllViewed = useCallback(() => {
    markAllTeamCompletionsViewedAction();
  }, []);

  return {
    unreadByTeam,
    markTeamViewed,
    markAllViewed,
  };
};
