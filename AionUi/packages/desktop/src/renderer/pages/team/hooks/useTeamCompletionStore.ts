/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { ipcBridge } from '@/common';
import { ORPHAN_RECONCILE_DELAY_MS } from './useTeamRunView';
import { useAuth } from '@renderer/hooks/context/AuthContext';
import { configService } from '@/common/config/configService';
import type {
  ITeamAgentSpawnedEvent,
  ITeamChildTurnEvent,
  ITeamCreatedEvent,
  ITeamRemovedEvent,
  ITeamRenamedEvent,
  ITeamRunEvent,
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

const listeners = new Set<() => void>();

let currentUserId = 'system_default_user';
let registryLoaded = false;
let membershipRequest: Promise<TTeam[]> | undefined;
let storeState: TeamCompletionState = createInitialTeamCompletionState(readStoredTeamCompletionUnread(currentUserId));
let unreadSnapshot: TeamCompletionUnreadMap = storeState.unreadByTeam;
let teamNamesById = new Map<string, string>();
let teamAssistantConversationIds = new Set<string>();
let currentActiveTeamId: string | null = null;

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
  currentUserId = userId;
  registryLoaded = false;
  membershipRequest = undefined;
  storeState = createInitialTeamCompletionState(readStoredTeamCompletionUnread(userId));
  unreadSnapshot = storeState.unreadByTeam;
  teamNamesById = new Map();
  teamAssistantConversationIds = new Set();
  currentActiveTeamId = null;
  emitChange();
};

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
  const { user } = useAuth();
  const userId = user?.id ?? 'system_default_user';
  useLayoutEffect(() => {
    if (userId !== currentUserId) loadAccount(userId);
  }, [userId]);
  const location = useLocation();
  const navigate = useNavigate();
  const { t } = useTranslation();
  const tRef = useRef(t);
  const navigateRef = useRef(navigate);
  tRef.current = t;
  navigateRef.current = navigate;

  const dispatchNotification = useCallback((notification: TeamCompletionNotification) => {
    const settingEnabled = configService.get('system.notificationEnabled') !== false;
    if (!settingEnabled) return;

    const owner = currentUserId;
    const deliver = (teamName?: string) => {
      if (owner !== currentUserId || storeState.unreadByTeam[notification.teamId]?.runId !== notification.runId) return;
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
        browserNotification.addEventListener('click', () => {
          if (owner !== currentUserId) return;
          window.focus();
          markTeamCompletionViewedAction(notification.teamId);
          void navigateRef.current(`/team/${notification.teamId}`);
          browserNotification.close();
        });
      } catch (error) {
        console.error('[useTeamCompletionSync] Failed to show browser notification:', error);
      }
    };

    const cachedName = teamNamesById.get(notification.teamId);
    if (cachedName) {
      deliver(cachedName);
      return;
    }

    const teamGet = ipcBridge.team?.get?.invoke;
    if (!teamGet) {
      deliver(undefined);
      return;
    }

    void Promise.resolve(teamGet({ id: notification.teamId }))
      .then((team) => {
        if (owner !== currentUserId) return;
        const resolvedName = team?.name?.trim();
        if (resolvedName) {
          teamNamesById.set(notification.teamId, resolvedName);
        }
        for (const assistant of team?.assistants ?? []) {
          if (assistant.conversation_id) {
            teamAssistantConversationIds.add(assistant.conversation_id);
          }
        }
        deliver(resolvedName);
      })
      .catch(() => {
        deliver(undefined);
      });
  }, []);

  // Keep active team id synced with router pathname and clear unread when
  // viewing a team in the foreground.
  useEffect(() => {
    const activeTeamId = extractActiveTeamId(location.pathname);
    currentActiveTeamId = activeTeamId;
    if (activeTeamId && isWindowForegroundNow()) {
      markTeamCompletionViewedAction(activeTeamId);
    }
  }, [location.pathname, userId]);

  // Clear the active team's unread marker when the window regains focus or
  // becomes visible again while already sitting on that team route.
  useEffect(() => {
    if (typeof window === 'undefined' || typeof document === 'undefined') return;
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
  }, []);

  // Subscribe to team lifecycle events once at Layout level so completions are
  // never missed when the sidebar is collapsed or showing SettingsSider.
  useEffect(() => {
    const teamBridge = ipcBridge.team;
    if (!teamBridge?.runCompleted?.on) return;

    let disposed = false;
    const versions = new Map<string, number>();
    const pendingTimers = new Map<string, ReturnType<typeof setTimeout>>();
    const inFlight = new Set<string>();
    const recordLiveEvent = (id: string) => versions.set(id, (versions.get(id) ?? 0) + 1);

    const schedulePending = (id: string) => {
      if (!storeState.pendingSettlementByTeam[id]) {
        clearTimeout(pendingTimers.get(id));
        pendingTimers.delete(id);
      } else if (!disposed && !pendingTimers.has(id) && !inFlight.has(id)) {
        pendingTimers.set(
          id,
          setTimeout(() => {
            pendingTimers.delete(id);
            if (storeState.pendingSettlementByTeam[id]) void reconcile(id);
          }, ORPHAN_RECONCILE_DELAY_MS)
        );
      }
    };

    const apply = (id: string, reduced: ReturnType<typeof reduceTeamRunEvent>) => {
      commitState(reduced.state, reduced.unreadChanged);
      schedulePending(id);
      if (reduced.notification) dispatchNotification(reduced.notification);
    };

    const reconcile = async (id: string) => {
      if (!teamBridge.getRunState?.invoke || inFlight.has(id)) return;
      inFlight.add(id);
      const version = versions.get(id);
      try {
        const snapshot = await teamBridge.getRunState.invoke({ team_id: id });
        if (disposed || userId !== currentUserId || !snapshot) return;
        if (version === versions.get(id)) {
          apply(id, reduceTeamRunStateReconcile(storeState, id, snapshot, getCompletionContext()));
        }
      } catch {
        // Retain local state on failure.
      } finally {
        inFlight.delete(id);
        if (!disposed && userId === currentUserId) {
          // Pending settlements use the bounded retry interval even under a burst of events.
          if (storeState.pendingSettlementByTeam[id]) schedulePending(id);
          else if (version !== versions.get(id) && (storeState.unreadByTeam[id] || storeState.activeRunsByTeam[id])) {
            void reconcile(id);
          }
        }
      }
    };

    const handleRunEvent = (event: ITeamRunEvent) => {
      recordLiveEvent(event.team_id);
      apply(event.team_id, reduceTeamRunEvent(storeState, event, getCompletionContext()));
    };

    const handleSlotWorkChanged = (event: ITeamSlotWorkChangedEvent) => {
      recordLiveEvent(event.team_id);
      apply(event.team_id, reduceTeamSlotWorkChanged(storeState, event, getCompletionContext()));
    };

    const handleChildTurnEvent = (event: ITeamChildTurnEvent) => {
      recordLiveEvent(event.team_id);
      storeState = reduceTeamChildTurnEvent(storeState, event);
    };

    const handleTeamCreated = (event: ITeamCreatedEvent) => {
      if (event?.team_id && event.team_name?.trim()) {
        teamNamesById.set(event.team_id, event.team_name.trim());
      }
    };

    const handleTeamRenamed = (event: ITeamRenamedEvent) => {
      if (event?.team_id && event.team_name?.trim()) {
        teamNamesById.set(event.team_id, event.team_name.trim());
      }
    };

    const handleTeamRemoved = (event: ITeamRemovedEvent) => {
      if (!event?.team_id) return;
      recordLiveEvent(event.team_id);
      teamNamesById.delete(event.team_id);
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
      const assistant = event?.assistant ?? event?.agent;
      if (assistant?.conversation_id) {
        teamAssistantConversationIds.add(assistant.conversation_id);
      }
    };

    const reconcileTrackedTeams = () => {
      const teamIds = new Set<string>([
        ...Object.keys(storeState.unreadByTeam),
        ...Object.keys(storeState.pendingSettlementByTeam),
        ...Object.keys(storeState.activeRunsByTeam),
      ]);
      for (const teamId of teamIds) void reconcile(teamId);
    };

    // On startup, verify persisted unread teams are not already running again.
    reconcileTrackedTeams();

    const cleanups: Array<() => void> = [];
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
      pendingTimers.forEach((timer) => clearTimeout(timer));
      cleanups.forEach((dispose) => dispose());
    };
  }, [dispatchNotification, userId]);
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
