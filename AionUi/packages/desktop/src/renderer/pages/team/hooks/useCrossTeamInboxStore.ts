/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { ipcBridge } from '@/common';
import { configService } from '@/common/config/configService';
import type {
  CrossTeamInboxChangedEvent,
  CrossTeamInboxState,
  CrossTeamNoticeItem,
  CrossTeamNotificationEvent,
  CrossTeamRefreshOptions,
  CrossTeamTeamCounts,
} from '@/common/types/team/crossTeamInbox';
import type { ITeamCreatedEvent, ITeamRemovedEvent, ITeamRenamedEvent, TTeam } from '@/common/types/team/teamTypes';
import {
  applyCrossTeamSnapshot,
  CROSS_TEAM_POLL_INTERVAL_MS,
  createCrossTeamInboxPoller,
  createInitialCrossTeamState,
  getCrossTeamCountsForTeam,
  getCrossTeamItemsForTeam,
  isValidCrossTeamRevision,
  toPublicCrossTeamState,
  type CrossTeamInboxPoller,
} from '@/common/utils/crossTeamInboxCore';
import { useAuth } from '@/renderer/hooks/context/AuthContext';
import {
  shouldShowNotification,
  type NotificationPermissionState,
} from '@/renderer/hooks/system/notification/browserNotificationCore';
import { isElectronDesktop } from '@/renderer/utils/platform';
import type { TFunction } from 'i18next';
import { useCallback, useEffect, useMemo, useRef, useSyncExternalStore } from 'react';
import { useTranslation } from 'react-i18next';
import { useLocation, useNavigate } from 'react-router-dom';
import { extractActiveTeamId } from '../utils/teamCompletionCore';

type CrossTeamStoreSnapshot = {
  state: CrossTeamInboxState;
  markingNoticeIds: ReadonlySet<string>;
  teamNames: ReadonlyMap<string, string>;
};

const listeners = new Set<() => void>();

const EMPTY_TEAM_NAMES: ReadonlyMap<string, string> = new Map();
const EMPTY_MARKING_IDS: ReadonlySet<string> = new Set();

const CROSS_TEAM_NOTIFIED_STORAGE_KEY = 'aionui:cross-team-notified-keys';
const MAX_CROSS_TEAM_CLAIMED_KEYS = 500;
const inMemoryClaimedKeys = new Set<string>();

let currentState: CrossTeamInboxState = toPublicCrossTeamState(createInitialCrossTeamState('local'));
let markingIds = new Set<string>();
const teamNamesByUser = new Map<string, Map<string, string>>();
let activeTeamNamesUserKey = 'local';
let storeSnapshot: CrossTeamStoreSnapshot = {
  state: currentState,
  markingNoticeIds: markingIds,
  teamNames: EMPTY_TEAM_NAMES,
};

let activeWebUiPoller: CrossTeamInboxPoller | null = null;
let activeWebUiNotificationHandler: ((events: CrossTeamNotificationEvent[]) => void) | null = null;
let activeWebUiSyncMountCount = 0;
let lastDesktopApplyEpoch = 0;

const getCrossTeamLocalStorage = (): Storage | null => {
  if (typeof window === 'undefined') return null;
  try {
    return window.localStorage ?? null;
  } catch {
    return null;
  }
};

const readClaimedNotificationMap = (): Record<string, number> | null => {
  try {
    const storage = getCrossTeamLocalStorage();
    if (!storage) return null;
    const raw = storage.getItem(CROSS_TEAM_NOTIFIED_STORAGE_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return {};
    const result: Record<string, number> = {};
    for (const [key, value] of Object.entries(parsed as Record<string, unknown>)) {
      if (typeof value === 'number' && Number.isFinite(value)) {
        result[key] = value;
      }
    }
    return result;
  } catch {
    return null;
  }
};

const writeClaimedNotificationMap = (map: Record<string, number>): void => {
  try {
    const storage = getCrossTeamLocalStorage();
    if (!storage) return;
    const entries = Object.entries(map);
    if (entries.length > MAX_CROSS_TEAM_CLAIMED_KEYS) {
      entries.sort((a, b) => a[1] - b[1]);
      const trimmed = Object.fromEntries(entries.slice(entries.length - MAX_CROSS_TEAM_CLAIMED_KEYS));
      storage.setItem(CROSS_TEAM_NOTIFIED_STORAGE_KEY, JSON.stringify(trimmed));
      return;
    }
    storage.setItem(CROSS_TEAM_NOTIFIED_STORAGE_KEY, JSON.stringify(map));
  } catch {
    // Ignore storage access/write errors (e.g. SecurityError / quota / private browsing);
    // in-memory set still guards this tab.
  }
};

/**
 * Claims a cross-team notification dedupe key across open WebUI tabs via shared
 * `localStorage` so the same notice fires at most once across tabs.
 */
const tryClaimCrossTeamNotification = (dedupeKey: string, now = Date.now()): boolean => {
  if (inMemoryClaimedKeys.has(dedupeKey)) {
    return false;
  }
  const map = readClaimedNotificationMap();
  if (map !== null) {
    if (Object.prototype.hasOwnProperty.call(map, dedupeKey)) {
      inMemoryClaimedKeys.add(dedupeKey);
      return false;
    }
    map[dedupeKey] = now;
    writeClaimedNotificationMap(map);
  }
  inMemoryClaimedKeys.add(dedupeKey);
  return true;
};

const releaseCrossTeamNotificationClaim = (dedupeKey: string): void => {
  inMemoryClaimedKeys.delete(dedupeKey);
  const map = readClaimedNotificationMap();
  if (map !== null && Object.prototype.hasOwnProperty.call(map, dedupeKey)) {
    delete map[dedupeKey];
    writeClaimedNotificationMap(map);
  }
};

const useOptionalAuthState = (): ReturnType<typeof useAuth> | null => {
  try {
    return useAuth();
  } catch {
    return null;
  }
};

const resolveExpectedUserKey = (auth: ReturnType<typeof useAuth> | null, desktopMode: boolean): string | null => {
  if (desktopMode) return 'local';
  if (!auth) return null;
  if (auth.status !== undefined && auth.status !== 'authenticated') return '';
  return auth.user?.id ? auth.user.id : '';
};

const getActiveTeamNames = (): ReadonlyMap<string, string> => {
  if (!activeTeamNamesUserKey) return EMPTY_TEAM_NAMES;
  return teamNamesByUser.get(activeTeamNamesUserKey) ?? EMPTY_TEAM_NAMES;
};

const emitStoreChange = () => {
  storeSnapshot = {
    state: currentState,
    markingNoticeIds: markingIds,
    teamNames: getActiveTeamNames(),
  };
  listeners.forEach((listener) => listener());
};

const subscribeStore = (listener: () => void) => {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
};

const getStoreSnapshot = (): CrossTeamStoreSnapshot => storeSnapshot;

const applyIncomingDesktopState = (next: CrossTeamInboxState | null | undefined, epoch?: number) => {
  if (!next || typeof next !== 'object') return;
  if (epoch !== undefined && epoch !== lastDesktopApplyEpoch) return;

  // Monotonic sequence & revision guards so late getState/refresh responses never
  // overwrite newer live desktopStateChanged pushes.
  if (currentState.userKey === next.userKey) {
    if (typeof next.stateSeq === 'number' && next.stateSeq < currentState.stateSeq) {
      return;
    }
    if (currentState.snapshot !== null) {
      if (next.snapshot === null || next.snapshot.revision < currentState.snapshot.revision) {
        return;
      }
    }
  }

  currentState = next;
  emitStoreChange();
};

const setMarkingNotice = (noticeId: string, active: boolean) => {
  const next = new Set(markingIds);
  if (active) {
    next.add(noticeId);
  } else {
    next.delete(noticeId);
  }
  markingIds = next;
  emitStoreChange();
};

/**
 * Syncs team names from `useTeamList` into the active user's isolated bucket
 * so cross-team activity cards display human-readable source team names without
 * issuing extra SWR/IPC calls or leaking names across account switches.
 */
export const syncCrossTeamNames = (teams: TTeam[], userKey?: string): void => {
  const bucketKey = userKey ?? activeTeamNamesUserKey;
  if (!bucketKey) return;
  const existing = teamNamesByUser.get(bucketKey);
  const next = new Map<string, string>();
  for (const team of teams) {
    if (team.id && team.name?.trim()) {
      next.set(team.id, team.name.trim());
    }
  }
  if (existing && next.size === existing.size) {
    let unchanged = true;
    for (const [id, name] of next) {
      if (existing.get(id) !== name) {
        unchanged = false;
        break;
      }
    }
    if (unchanged) return;
  }
  teamNamesByUser.set(bucketKey, next);
  if (bucketKey === activeTeamNamesUserKey) {
    emitStoreChange();
  }
};

const upsertCrossTeamName = (teamId: string, teamName: string) => {
  if (!activeTeamNamesUserKey) return;
  const trimmed = teamName.trim();
  const existing = teamNamesByUser.get(activeTeamNamesUserKey);
  if (!teamId || !trimmed || existing?.get(teamId) === trimmed) return;
  const next = new Map(existing ?? []);
  next.set(teamId, trimmed);
  teamNamesByUser.set(activeTeamNamesUserKey, next);
  emitStoreChange();
};

const removeCrossTeamName = (teamId: string) => {
  if (!activeTeamNamesUserKey) return;
  const existing = teamNamesByUser.get(activeTeamNamesUserKey);
  if (!teamId || !existing?.has(teamId)) return;
  const next = new Map(existing);
  next.delete(teamId);
  teamNamesByUser.set(activeTeamNamesUserKey, next);
  emitStoreChange();
};

/**
 * Triggers an immediate snapshot refresh through the active single polling exit:
 * - Electron desktop: invokes main-process `desktopRefresh` (no renderer timer).
 * - WebUI / browser: refreshes the single module-level WebUI poller.
 * Never marks any cross-team notice as read and never calls `team.ensureSession`.
 */
export const refreshCrossTeamInboxAction = async (options?: CrossTeamRefreshOptions): Promise<CrossTeamInboxState> => {
  if (isElectronDesktop()) {
    const refreshFn = ipcBridge.crossTeamInbox?.desktopRefresh?.invoke;
    if (!refreshFn) return currentState;
    const reqEpoch = lastDesktopApplyEpoch;
    try {
      const next = options ? await refreshFn(options) : await refreshFn();
      applyIncomingDesktopState(next, reqEpoch);
    } catch (error) {
      console.error('[useCrossTeamInboxStore] desktopRefresh failed:', error);
    }
    return currentState;
  }

  if (activeWebUiPoller) {
    return activeWebUiPoller.refresh(options);
  }
  return currentState;
};

/**
 * Explicitly marks a single cross-team notice as read (`PUT /api/cross-team-inbox/{id}/read`
 * with `{}`). Must only be triggered by an explicit user action — never by opening a team
 * or clicking "Mark all as viewed" (035), and never clears 035 completion markers.
 */
export const markCrossTeamNoticeReadAction = async (noticeId: string): Promise<CrossTeamInboxState> => {
  if (!noticeId || markingIds.has(noticeId)) {
    return currentState;
  }

  setMarkingNotice(noticeId, true);
  try {
    if (isElectronDesktop()) {
      const desktopMarkRead = ipcBridge.crossTeamInbox?.desktopMarkRead?.invoke;
      if (!desktopMarkRead) {
        throw new Error('CROSS_TEAM_MARK_READ_UNAVAILABLE');
      }
      const reqEpoch = lastDesktopApplyEpoch;
      const next = await desktopMarkRead({ notice_id: noticeId });
      applyIncomingDesktopState(next, reqEpoch);
      return currentState;
    }

    if (activeWebUiPoller) {
      return await activeWebUiPoller.markRead(noticeId);
    }

    const markReadHttp = ipcBridge.crossTeamInbox?.markRead?.invoke;
    if (!markReadHttp) {
      throw new Error('CROSS_TEAM_MARK_READ_UNAVAILABLE');
    }
    const snapshot = await markReadHttp({ notice_id: noticeId });
    const applied = applyCrossTeamSnapshot(
      {
        ...currentState,
        knownStatusByNoticeId: {},
        notifiedKeys: [],
      },
      snapshot
    );
    if (!applied.ignoredStaleRevision) {
      currentState = toPublicCrossTeamState(applied.state);
      emitStoreChange();
    }
    return currentState;
  } finally {
    setMarkingNotice(noticeId, false);
  }
};

const teardownWebUiPollerSession = (): void => {
  activeWebUiNotificationHandler = null;
  if (activeWebUiPoller) {
    activeWebUiPoller.stop();
    currentState = activeWebUiPoller.setUserKey('');
    activeWebUiPoller = null;
  } else {
    currentState = toPublicCrossTeamState(createInitialCrossTeamState(''));
  }
  activeTeamNamesUserKey = '';
  markingIds = new Set();
  emitStoreChange();
};

export const resetCrossTeamInboxStoreForTest = (): void => {
  activeWebUiPoller?.stop();
  activeWebUiPoller = null;
  activeWebUiNotificationHandler = null;
  activeWebUiSyncMountCount = 0;
  inMemoryClaimedKeys.clear();
  try {
    getCrossTeamLocalStorage()?.removeItem(CROSS_TEAM_NOTIFIED_STORAGE_KEY);
  } catch {
    // Ignore storage cleanup errors in restricted environments.
  }
  lastDesktopApplyEpoch += 1;
  currentState = toPublicCrossTeamState(createInitialCrossTeamState('local'));
  markingIds = new Set();
  teamNamesByUser.clear();
  activeTeamNamesUserKey = 'local';
  emitStoreChange();
};

export const setCrossTeamInboxStateForTest = (state: CrossTeamInboxState): void => {
  currentState = state;
  activeTeamNamesUserKey = state.userKey || 'local';
  emitStoreChange();
};

const formatBrowserCrossTeamNotificationBody = (t: TFunction, trigger: CrossTeamNotificationEvent['trigger']): string =>
  trigger === 'failed'
    ? t('team.crossTeam.notification.failed', {
        defaultValue: 'A cross-team notice failed to deliver',
      })
    : t('team.crossTeam.notification.pending', {
        defaultValue: 'New cross-team notice waiting for delivery',
      });

/**
 * App-level hook (mounted ONCE in `Layout.tsx`) that coordinates cross-team inbox
 * synchronization with a strict single polling exit point:
 *
 * - Electron desktop: subscribes to the main process single poller over IPC (0 renderer timers).
 * - WebUI / mobile browser: runs ONE foreground 15-second poller scoped by authenticated user,
 *   clears cache immediately on user switch/logout, and dispatches generic browser notifications.
 *
 * Triggers immediate refresh on startup, WS reconnect, window focus/visibility, and opening a team.
 */
export const useCrossTeamInboxSync = (): void => {
  const location = useLocation();
  const navigate = useNavigate();
  const { t } = useTranslation();
  const { user, status } = useAuth();

  const tRef = useRef(t);
  const navigateRef = useRef(navigate);
  const activeTeamId = extractActiveTeamId(location.pathname);
  tRef.current = t;
  navigateRef.current = navigate;

  const desktopMode = isElectronDesktop();
  const activeUserKey = desktopMode ? 'local' : status === 'authenticated' && user?.id ? user.id : '';

  const dispatchWebUiNotifications = useCallback((events: CrossTeamNotificationEvent[]) => {
    if (isElectronDesktop()) return;
    if (typeof window === 'undefined' || !('Notification' in window) || !window.isSecureContext) {
      return;
    }

    for (const event of events) {
      // Suppress all cross-team browser notifications whenever the tab is in the
      // foreground (regardless of which team/route is open); only update badges.
      const allowed = shouldShowNotification({
        isElectron: false,
        hasNotificationApi: 'Notification' in window,
        isSecureContext: window.isSecureContext,
        permission: Notification.permission as NotificationPermissionState,
        settingEnabled: configService.get('system.notificationEnabled') !== false,
        documentHidden: document.hidden,
      });
      if (!allowed) continue;
      if (!tryClaimCrossTeamNotification(event.dedupeKey)) continue;

      try {
        const body = formatBrowserCrossTeamNotificationBody(tRef.current, event.trigger);
        const browserNotification = new Notification('AionUi', {
          body,
          tag: event.dedupeKey,
        });
        browserNotification.addEventListener('click', () => {
          window.focus();
          void navigateRef.current(`/team/${event.targetTeamId}`);
          browserNotification.close();
        });
      } catch (error) {
        releaseCrossTeamNotificationClaim(event.dedupeKey);
        console.error('[useCrossTeamInboxSync] Failed to show browser notification:', error);
      }
    }
  }, []);

  // Keep known team names fresh from live team lifecycle events.
  useEffect(() => {
    const teamBridge = ipcBridge.team;
    const cleanups: Array<() => void> = [];
    if (teamBridge?.created?.on) {
      cleanups.push(
        teamBridge.created.on((event: ITeamCreatedEvent) => {
          if (event?.team_id && event.team_name) upsertCrossTeamName(event.team_id, event.team_name);
        })
      );
    }
    if (teamBridge?.renamed?.on) {
      cleanups.push(
        teamBridge.renamed.on((event: ITeamRenamedEvent) => {
          if (event?.team_id && event.team_name) upsertCrossTeamName(event.team_id, event.team_name);
        })
      );
    }
    if (teamBridge?.removed?.on) {
      cleanups.push(
        teamBridge.removed.on((event: ITeamRemovedEvent) => {
          if (event?.team_id) removeCrossTeamName(event.team_id);
        })
      );
    }
    return () => {
      cleanups.forEach((dispose) => dispose());
    };
  }, []);

  // Tear down WebUI poller and discard per-user baseline state when Layout unmounts
  // (e.g. ProtectedLayout unmounting on logout) so re-login re-establishes a baseline.
  useEffect(() => {
    if (desktopMode) return;
    activeWebUiSyncMountCount += 1;
    return () => {
      activeWebUiSyncMountCount = Math.max(0, activeWebUiSyncMountCount - 1);
      if (activeWebUiSyncMountCount === 0) {
        teardownWebUiPollerSession();
      }
    };
  }, [desktopMode]);

  // Single polling / subscription lifecycle.
  useEffect(() => {
    activeTeamNamesUserKey = activeUserKey;

    if (desktopMode) {
      const bridgeApi = ipcBridge.crossTeamInbox;
      if (!bridgeApi) return;

      lastDesktopApplyEpoch += 1;
      const mountEpoch = lastDesktopApplyEpoch;
      let disposed = false;

      const unsubscribeState = bridgeApi.desktopStateChanged?.on
        ? bridgeApi.desktopStateChanged.on((nextState) => {
            if (!disposed) {
              applyIncomingDesktopState(nextState, mountEpoch);
            }
          })
        : () => {};

      if (bridgeApi.desktopGetState?.invoke) {
        void Promise.resolve(bridgeApi.desktopGetState.invoke())
          .then((initial) => {
            if (!disposed) {
              applyIncomingDesktopState(initial, mountEpoch);
            }
          })
          .catch(() => {
            // Keep existing state until refresh succeeds.
          });
      }

      void refreshCrossTeamInboxAction();

      return () => {
        disposed = true;
        lastDesktopApplyEpoch += 1;
        unsubscribeState();
      };
    }

    // WebUI / browser mode: maintain ONE poller for the active authenticated session.
    // Logging out or unmounting tears down the session so re-login re-baselines cleanly.
    if (!activeUserKey) {
      teardownWebUiPollerSession();
      return;
    }

    const fetchSnapshot = ipcBridge.crossTeamInbox?.getSnapshot?.invoke;
    const markReadHttp = ipcBridge.crossTeamInbox?.markRead?.invoke;
    if (!fetchSnapshot || !markReadHttp) return;

    if (!activeWebUiPoller) {
      const createdPoller = createCrossTeamInboxPoller({
        initialUserKey: activeUserKey,
        pollIntervalMs: CROSS_TEAM_POLL_INTERVAL_MS,
        fetchSnapshot: () => fetchSnapshot(),
        markReadRequest: (noticeId) => markReadHttp({ notice_id: noticeId }),
        onStateChange: (nextState) => {
          if (activeWebUiPoller !== createdPoller) return;
          currentState = nextState;
          emitStoreChange();
        },
        onNotifications: (events) => {
          if (activeWebUiPoller !== createdPoller) return;
          activeWebUiNotificationHandler?.(events);
        },
      });
      activeWebUiPoller = createdPoller;
    }

    const poller = activeWebUiPoller;
    activeWebUiNotificationHandler = dispatchWebUiNotifications;
    currentState = poller.setUserKey(activeUserKey);
    emitStoreChange();
    if (poller.isRunning()) {
      void poller.refresh();
    } else {
      poller.start();
    }

    return () => {
      if (activeWebUiNotificationHandler === dispatchWebUiNotifications) {
        activeWebUiNotificationHandler = null;
      }
      poller.stop();
    };
  }, [activeUserKey, desktopMode, dispatchWebUiNotifications]);

  // Immediate refresh on realtime inbox change event, WS reconnect, and window focus/visibility.
  useEffect(() => {
    if (!desktopMode && !activeUserKey) return;

    const cleanups: Array<() => void> = [];
    if (ipcBridge.crossTeamInbox?.changed?.on) {
      cleanups.push(
        ipcBridge.crossTeamInbox.changed.on((event: CrossTeamInboxChangedEvent) => {
          const rawRevision = event?.revision;
          if (!isValidCrossTeamRevision(rawRevision)) {
            return;
          }
          const revision = rawRevision === 0 ? 0 : rawRevision;
          if (!desktopMode && typeof event.user_id === 'string' && event.user_id && event.user_id !== activeUserKey) {
            return;
          }
          if (
            currentState.userKey !== activeUserKey ||
            currentState.snapshot === null ||
            currentState.stale ||
            revision > currentState.snapshot.revision
          ) {
            void refreshCrossTeamInboxAction({ minRevision: revision });
          }
        })
      );
    }
    if (ipcBridge.realtime?.reconnected?.on) {
      cleanups.push(
        ipcBridge.realtime.reconnected.on(() => {
          void refreshCrossTeamInboxAction();
        })
      );
    }

    if (typeof window !== 'undefined' && typeof document !== 'undefined') {
      const handleFocus = () => {
        void refreshCrossTeamInboxAction();
      };
      const handleVisibility = () => {
        if (!document.hidden) {
          void refreshCrossTeamInboxAction();
        }
      };
      window.addEventListener('focus', handleFocus);
      document.addEventListener('visibilitychange', handleVisibility);
      cleanups.push(() => {
        window.removeEventListener('focus', handleFocus);
        document.removeEventListener('visibilitychange', handleVisibility);
      });
    }

    return () => {
      cleanups.forEach((dispose) => dispose());
    };
  }, [activeUserKey, desktopMode]);

  // Immediate refresh when opening a team route (never clears cross-team read state).
  const lastOpenedTeamRef = useRef<string | null>(null);
  useEffect(() => {
    if (!activeTeamId) {
      lastOpenedTeamRef.current = null;
      return;
    }
    if (!desktopMode && !activeUserKey) return;
    if (lastOpenedTeamRef.current !== activeTeamId) {
      lastOpenedTeamRef.current = activeTeamId;
      void refreshCrossTeamInboxAction();
    }
  }, [activeTeamId, activeUserKey, desktopMode]);
};

export const useCrossTeamInbox = () => {
  const auth = useOptionalAuthState();
  const expectedUserKey = resolveExpectedUserKey(auth, isElectronDesktop());
  const { state, markingNoticeIds, teamNames } = useSyncExternalStore(
    subscribeStore,
    getStoreSnapshot,
    getStoreSnapshot
  );

  const userMatches = expectedUserKey === null || state.userKey === expectedUserKey;
  const emptyStateForExpectedUser = useMemo(
    () => toPublicCrossTeamState(createInitialCrossTeamState(expectedUserKey ?? '')),
    [expectedUserKey]
  );
  const effectiveState = userMatches ? state : emptyStateForExpectedUser;
  const effectiveMarkingNoticeIds = userMatches ? markingNoticeIds : EMPTY_MARKING_IDS;
  const effectiveTeamNames = userMatches ? teamNames : EMPTY_TEAM_NAMES;

  const refresh = useCallback((options?: CrossTeamRefreshOptions) => refreshCrossTeamInboxAction(options), []);
  const markRead = useCallback((noticeId: string) => markCrossTeamNoticeReadAction(noticeId), []);

  return {
    state: effectiveState,
    snapshot: effectiveState.snapshot,
    stale: effectiveState.stale,
    errorCode: effectiveState.errorCode,
    lastSuccessAt: effectiveState.lastSuccessAt,
    hasLoadedOnce: effectiveState.hasLoadedOnce,
    markingNoticeIds: effectiveMarkingNoticeIds,
    teamNames: effectiveTeamNames,
    refresh,
    markRead,
  };
};

export const useTeamCrossTeamInbox = (
  teamId: string
): {
  counts: CrossTeamTeamCounts;
  items: CrossTeamNoticeItem[];
  stale: boolean;
  errorCode: string | null;
  revision: number | null;
  markingNoticeIds: ReadonlySet<string>;
  teamNames: ReadonlyMap<string, string>;
  refresh: (options?: CrossTeamRefreshOptions) => Promise<CrossTeamInboxState>;
  markRead: (noticeId: string) => Promise<CrossTeamInboxState>;
} => {
  const { snapshot, stale, errorCode, markingNoticeIds, teamNames, refresh, markRead } = useCrossTeamInbox();

  const counts = useMemo(() => getCrossTeamCountsForTeam(snapshot, teamId), [snapshot, teamId]);
  const items = useMemo(() => getCrossTeamItemsForTeam(snapshot, teamId), [snapshot, teamId]);

  return {
    counts,
    items,
    stale,
    errorCode,
    revision: snapshot?.revision ?? null,
    markingNoticeIds,
    teamNames,
    refresh,
    markRead,
  };
};
