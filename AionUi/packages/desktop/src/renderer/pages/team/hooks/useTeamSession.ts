// src/renderer/pages/team/hooks/useTeamSession.ts
import { ipcBridge } from '@/common';
import {
  normalizeAutoResetBlockedReason,
  normalizeAutoResetCandidatePaths,
  normalizeLeaderAutoIdleResetReceipt,
  normalizeTeamStatus,
  toOptionalNonNegativeInt,
} from '@/common/adapter/teamMapper';
import type { TeamAssistantInput } from '@/common/adapter/teamMapper';
import type {
  ITeamAgentRemovedEvent,
  ITeamAgentRenamedEvent,
  ITeamAgentRuntimeStatusEvent,
  ITeamAgentSpawnedEvent,
  ITeamAgentStatusEvent,
  ITeamSessionChangedEvent,
  ITeamSessionStatusChangedEvent,
  ITeamTaskChangedEvent,
  TeamAgentGovernanceChangedPayload,
  TeamAssistant,
  TeamDeputyChangedEvent,
  TeammateStatus,
  TTeam,
} from '@/common/types/team/teamTypes';
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import useSWR, { useSWRConfig } from 'swr';
import { revalidateAcpConfigOptions } from '@/renderer/hooks/agent/useAcpConfigOptions';
import { getConversationOrNull } from '@/renderer/pages/conversation/utils/conversationCache';
import { removeTeamAssistantWithCronCleanup } from '../utils/removeTeamAssistantWithCronCleanup';
import {
  applyTeamRuntimeStatusToMembershipMutationState,
  applyTeamSessionStatusToMembershipMutationState,
  createTeamMembershipMutationState,
  isTeamMembershipMutationBusy,
} from './teamMembershipMutationBusy';
import type { TeamWarmupPhase } from './useTeamWarmup';

type AgentStatusInfo = {
  slot_id: string;
  status: TeammateStatus;
  last_message?: string;
};

type GovernanceOverlayEntry = {
  seq: number;
  payload: TeamAgentGovernanceChangedPayload;
};

type GovernanceOverlayState = {
  teamId: string;
  bySlot: Record<string, GovernanceOverlayEntry>;
};

type TeamSnapshotState = {
  teamId: string;
  seq: number;
  lastAppliedSeq: number;
};

type TeamGetOutcome = {
  applied: boolean;
  seq: number;
  team: TTeam | undefined;
};

function normalizeNonNegativeInt(raw: number | undefined, fallback: number): number {
  return typeof raw === 'number' && Number.isFinite(raw) && raw >= 0 ? Math.trunc(raw) : fallback;
}

function mergeAssistantGovernance(assistant: TeamAssistant, payload: TeamAgentGovernanceChangedPayload): TeamAssistant {
  const currentEpoch = assistant.context_reset_epoch ?? 0;
  const incomingEpoch = normalizeNonNegativeInt(payload.context_reset_epoch, currentEpoch);
  if (incomingEpoch < currentEpoch) {
    return assistant;
  }
  const completedTaskId =
    typeof payload.completed_module_task_id === 'string' && payload.completed_module_task_id.length > 0
      ? payload.completed_module_task_id
      : null;
  const completedSubject =
    typeof payload.completed_module_subject === 'string' && payload.completed_module_subject.trim().length > 0
      ? payload.completed_module_subject.trim()
      : null;
  const awaitingContextReset = Boolean(payload.awaiting_context_reset);
  const epochAdvanced = incomingEpoch > currentEpoch;
  const shouldResetBlockedFields = !awaitingContextReset || epochAdvanced;

  const autoResetAttemptedEpoch =
    payload.auto_reset_attempted_epoch !== undefined
      ? toOptionalNonNegativeInt(payload.auto_reset_attempted_epoch)
      : shouldResetBlockedFields
        ? null
        : (assistant.auto_reset_attempted_epoch ?? null);

  const autoResetBlockedReason =
    payload.auto_reset_blocked_reason !== undefined
      ? normalizeAutoResetBlockedReason(payload.auto_reset_blocked_reason)
      : shouldResetBlockedFields
        ? null
        : (assistant.auto_reset_blocked_reason ?? null);

  const autoResetCandidatePaths =
    payload.auto_reset_candidate_paths !== undefined
      ? normalizeAutoResetCandidatePaths(payload.auto_reset_candidate_paths)
      : shouldResetBlockedFields
        ? []
        : (assistant.auto_reset_candidate_paths ?? []);

  // Server omits `last_auto_idle_reset` when cleared (e.g. manual reset), so
  // always replace from the incoming authoritative payload instead of keeping a
  // cached receipt from a previous snapshot.
  const lastAutoIdleReset =
    assistant.role === 'leader' ? normalizeLeaderAutoIdleResetReceipt(payload.last_auto_idle_reset) : null;

  return {
    ...assistant,
    awaiting_context_reset: awaitingContextReset,
    completed_module_task_id: completedTaskId,
    completed_module_subject: completedSubject,
    context_reset_epoch: incomingEpoch,
    compaction_count: normalizeNonNegativeInt(payload.compaction_count, assistant.compaction_count ?? 0),
    context_warning: payload.context_warning === 'yellow' ? 'yellow' : 'none',
    auto_reset_attempted_epoch: autoResetAttemptedEpoch,
    auto_reset_blocked_reason: autoResetBlockedReason,
    auto_reset_candidate_paths: autoResetCandidatePaths,
    last_auto_idle_reset: lastAutoIdleReset,
  };
}

export function useTeamSession(team: TTeam, warmupPhase?: TeamWarmupPhase) {
  const { mutate: globalMutate } = useSWRConfig();
  const unmountedRef = useRef(false);
  const currentTeamIdRef = useRef(team.id);
  currentTeamIdRef.current = team.id;
  const fetchSeqRef = useRef(0);
  const latestGetSeqByIdRef = useRef<Map<string, number>>(new Map());
  const latestAppliedGetSeqByIdRef = useRef<Map<string, number>>(new Map());
  const inFlightFetchSeqsByIdRef = useRef<Map<string, Set<number>>>(new Map());
  const latestResolvedTeamByIdRef = useRef<Map<string, { seq: number; team: TTeam | null | undefined }>>(new Map());
  const [governanceOverlay, setGovernanceOverlay] = useState<GovernanceOverlayState>(() => ({
    teamId: team.id,
    bySlot: {},
  }));
  const [snapshotState, setSnapshotState] = useState<TeamSnapshotState>(() => ({
    teamId: team.id,
    seq: 0,
    lastAppliedSeq: 0,
  }));

  useEffect(() => {
    unmountedRef.current = false;
    return () => {
      unmountedRef.current = true;
    };
  }, []);

  const bumpTeamSnapshotSeq = useCallback((targetTeamId: string, appliedSeq: number) => {
    setSnapshotState((prev) => {
      if (prev.teamId === targetTeamId && prev.lastAppliedSeq >= appliedSeq) {
        return prev;
      }
      const nextCount = prev.teamId === targetTeamId ? prev.seq + 1 : 1;
      return {
        teamId: targetTeamId,
        seq: nextCount,
        lastAppliedSeq: appliedSeq,
      };
    });
  }, []);

  const runTeamGet = useCallback(async (requestTeamId: string): Promise<TeamGetOutcome> => {
    const seq = ++fetchSeqRef.current;
    latestGetSeqByIdRef.current.set(requestTeamId, seq);
    let inFlight = inFlightFetchSeqsByIdRef.current.get(requestTeamId);
    if (!inFlight) {
      inFlight = new Set();
      inFlightFetchSeqsByIdRef.current.set(requestTeamId, inFlight);
    }
    inFlight.add(seq);
    try {
      const fetched = await ipcBridge.team.get.invoke({ id: requestTeamId });
      const latestStartedSeq = latestGetSeqByIdRef.current.get(requestTeamId) ?? 0;
      const latestForTeam = latestResolvedTeamByIdRef.current.get(requestTeamId);
      if (seq < latestStartedSeq || (latestForTeam && seq < latestForTeam.seq)) {
        return {
          applied: false,
          seq,
          team: latestForTeam?.team ?? undefined,
        };
      }
      latestResolvedTeamByIdRef.current.set(requestTeamId, { seq, team: fetched });
      if (!unmountedRef.current && fetched && Array.isArray(fetched.assistants)) {
        setGovernanceOverlay((prev) => {
          if (prev.teamId !== requestTeamId) return prev;
          const slotKeys = Object.keys(prev.bySlot);
          if (slotKeys.length === 0) return prev;
          const fetchedBySlot = new Map(fetched.assistants.map((a) => [a.slot_id, a]));
          let changed = false;
          const nextBySlot: Record<string, GovernanceOverlayEntry> = {};
          for (const slotId of slotKeys) {
            const entry = prev.bySlot[slotId]!;
            const fetchedAssistant = fetchedBySlot.get(slotId);
            const fetchedEpoch = fetchedAssistant?.context_reset_epoch ?? 0;
            const overlayEpoch = normalizeNonNegativeInt(entry.payload.context_reset_epoch, 0);
            // Drop overlays superseded by this GET snapshot (emitted before the GET
            // started, or behind a strictly newer server epoch).
            if (entry.seq < seq || fetchedEpoch > overlayEpoch) {
              changed = true;
              continue;
            }
            nextBySlot[slotId] = entry;
          }
          return changed ? { teamId: prev.teamId, bySlot: nextBySlot } : prev;
        });
      }
      return {
        applied: true,
        seq,
        team: fetched ?? undefined,
      };
    } finally {
      inFlight.delete(seq);
      if (inFlight.size === 0 && inFlightFetchSeqsByIdRef.current.get(requestTeamId) === inFlight) {
        inFlightFetchSeqsByIdRef.current.delete(requestTeamId);
      }
    }
  }, []);

  const { data: liveTeam } = useSWR(
    team.id ? `team/${team.id}` : null,
    async () => {
      const requestTeamId = team.id;
      const outcome = await runTeamGet(requestTeamId);
      if (outcome.applied && outcome.team && Array.isArray(outcome.team.assistants)) {
        latestAppliedGetSeqByIdRef.current.set(requestTeamId, outcome.seq);
      }
      return outcome.team;
    },
    {
      onSuccess: (data, key) => {
        const activeTeamId = currentTeamIdRef.current;
        if (
          unmountedRef.current ||
          !activeTeamId ||
          key !== `team/${activeTeamId}` ||
          !data ||
          !Array.isArray(data.assistants) ||
          data.id !== activeTeamId
        ) {
          return;
        }
        const latestStartedSeq = latestGetSeqByIdRef.current.get(activeTeamId) ?? 0;
        const latestAppliedSeq = latestAppliedGetSeqByIdRef.current.get(activeTeamId) ?? 0;
        if (latestAppliedSeq > 0 && latestAppliedSeq === latestStartedSeq) {
          bumpTeamSnapshotSeq(activeTeamId, latestAppliedSeq);
        }
      },
    }
  );

  // Explicit sequenced GET refresh that commits directly into SWR cache and
  // bumps `teamSnapshotSeq` only when this response is still the latest
  // started GET for the active team (even when another SWR subscriber like
  // TeamIndex mounted on `team/${id}` first, or when `epoch` is unchanged).
  const mutateTeam = useCallback(async (): Promise<TTeam | undefined> => {
    const requestTeamId = currentTeamIdRef.current;
    if (!requestTeamId) return undefined;
    try {
      const outcome = await runTeamGet(requestTeamId);
      if (!outcome.applied || !outcome.team || !Array.isArray(outcome.team.assistants)) {
        return outcome.team;
      }
      latestAppliedGetSeqByIdRef.current.set(requestTeamId, outcome.seq);
      const mutatePromise = globalMutate(`team/${requestTeamId}`, outcome.team, { revalidate: false });
      if (!unmountedRef.current && currentTeamIdRef.current === requestTeamId && outcome.team.id === requestTeamId) {
        const latestStartedSeq = latestGetSeqByIdRef.current.get(requestTeamId) ?? 0;
        if (outcome.seq === latestStartedSeq) {
          bumpTeamSnapshotSeq(requestTeamId, outcome.seq);
        }
      }
      await mutatePromise;
      return outcome.team;
    } catch {
      return undefined;
    }
  }, [bumpTeamSnapshotSeq, globalMutate, runTeamGet]);

  const [statusMap, setStatusMap] = useState<Map<string, AgentStatusInfo>>(() => {
    return new Map(team.assistants.map((a) => [a.slot_id, { slot_id: a.slot_id, status: a.status }]));
  });
  const [membershipMutationState, setMembershipMutationState] = useState(createTeamMembershipMutationState);
  const membershipMutationBusy = isTeamMembershipMutationBusy(membershipMutationState);

  const prevTeamIdRef = useRef(team.id);
  useEffect(() => {
    setGovernanceOverlay((prev) => (prev.teamId === team.id ? prev : { teamId: team.id, bySlot: {} }));
    setSnapshotState((prev) => (prev.teamId === team.id ? prev : { teamId: team.id, seq: 0, lastAppliedSeq: 0 }));
    if (prevTeamIdRef.current !== team.id) {
      prevTeamIdRef.current = team.id;
      setStatusMap(new Map(team.assistants.map((a) => [a.slot_id, { slot_id: a.slot_id, status: a.status }])));
    }
  }, [team.id, team.assistants]);

  useEffect(() => {
    if (warmupPhase === 'ready' || warmupPhase === 'error') {
      setMembershipMutationState(createTeamMembershipMutationState());
    }
  }, [team.id, warmupPhase]);

  useEffect(() => {
    const unsubStatus = ipcBridge.team.agentStatusChanged.on((event: ITeamAgentStatusEvent) => {
      if (event.team_id !== team.id) return;
      const normalized = normalizeTeamStatus(event.status);
      setStatusMap((prev) => {
        const next = new Map(prev);
        next.set(event.slot_id, {
          slot_id: event.slot_id,
          status: normalized,
          last_message: event.last_message,
        });
        return next;
      });
      if (normalized === 'idle' || normalized === 'completed' || normalized === 'dormant') {
        void mutateTeam();
      }
    });

    const unsubSpawned = ipcBridge.team.agentSpawned.on((event: ITeamAgentSpawnedEvent) => {
      if (event.team_id !== team.id) return;
      void mutateTeam();
    });

    const unsubRemoved = ipcBridge.team.agentRemoved.on((event: ITeamAgentRemovedEvent) => {
      if (event.team_id !== team.id) return;
      void mutateTeam();
    });

    const unsubRenamed = ipcBridge.team.agentRenamed.on((event: ITeamAgentRenamedEvent) => {
      if (event.team_id !== team.id) return;
      void mutateTeam();
    });

    const unsubRuntimeStatus = ipcBridge.team.agentRuntimeStatusChanged.on((event: ITeamAgentRuntimeStatusEvent) => {
      if (event.team_id !== team.id) return;
      setMembershipMutationState((prev) =>
        applyTeamRuntimeStatusToMembershipMutationState(prev, event.slot_id, event.status)
      );
      // Dormant is the only runtime state with no other status source, so
      // surface it on the badge directly. pending/ready/failed stay driven by
      // agentStatusChanged plus the send-box runtime gate as before.
      if (event.status === 'dormant') {
        setStatusMap((prev) => {
          const next = new Map(prev);
          next.set(event.slot_id, { slot_id: event.slot_id, status: normalizeTeamStatus('dormant') });
          return next;
        });
        return;
      }
      if (event.status !== 'ready') return;
      void revalidateAcpConfigOptions(event.conversation_id);
      void mutateTeam();
    });

    const unsubGovernanceChanged = ipcBridge.team.agentGovernanceChanged?.on(
      (event: TeamAgentGovernanceChangedPayload) => {
        if (event.team_id !== team.id || !event.slot_id) return;
        const eventSeq = ++fetchSeqRef.current;
        setGovernanceOverlay((prev) => {
          const baseBySlot = prev.teamId === team.id ? prev.bySlot : {};
          const existing = baseBySlot[event.slot_id];
          const existingEpoch = existing ? normalizeNonNegativeInt(existing.payload.context_reset_epoch, 0) : -1;
          const incomingEpoch = normalizeNonNegativeInt(event.context_reset_epoch, 0);
          if (existing && incomingEpoch < existingEpoch) {
            return prev;
          }
          return {
            teamId: team.id,
            bySlot: {
              ...baseBySlot,
              [event.slot_id]: { seq: eventSeq, payload: event },
            },
          };
        });
      }
    );

    const unsubDeputyChanged = ipcBridge.team.deputyChanged?.on((event: TeamDeputyChangedEvent) => {
      if (event.team_id !== team.id) return;
      void mutateTeam();
    });

    const unsubSessionStatus = ipcBridge.team.sessionStatusChanged.on((event: ITeamSessionStatusChangedEvent) => {
      if (event.team_id !== team.id) return;
      setMembershipMutationState((prev) => applyTeamSessionStatusToMembershipMutationState(prev, event.status));
    });

    const unsubTaskChanged = ipcBridge.team.taskChanged.on((event: ITeamTaskChangedEvent) => {
      if (event.team_id !== team.id) return;
      void mutateTeam();
    });

    const unsubSessionChanged = ipcBridge.team.sessionChanged.on((event: ITeamSessionChangedEvent) => {
      if (event.team_id !== team.id) return;
      void mutateTeam();
    });

    const unsubReconnected = ipcBridge.realtime?.reconnected
      ? ipcBridge.realtime.reconnected.on(() => {
          void mutateTeam();
        })
      : () => {};

    return () => {
      unsubStatus();
      unsubSpawned();
      unsubRemoved();
      unsubRenamed();
      unsubRuntimeStatus();
      unsubGovernanceChanged?.();
      unsubDeputyChanged?.();
      unsubSessionStatus();
      unsubTaskChanged();
      unsubSessionChanged();
      unsubReconnected();
    };
  }, [team.id, mutateTeam]);

  const addAssistant = useCallback(
    async (assistant: TeamAssistantInput): Promise<TeamAssistant> => {
      const created = await ipcBridge.team.addAgent.invoke({ team_id: team.id, assistant });
      await mutateTeam();
      return created;
    },
    [team.id, mutateTeam]
  );

  const renameAssistant = useCallback(
    async (slot_id: string, new_name: string) => {
      await ipcBridge.team.renameAgent.invoke({ team_id: team.id, slot_id, new_name });
      await mutateTeam();
    },
    [team.id, mutateTeam]
  );

  const setDeputy = useCallback(
    async (slot_id: string | null): Promise<TTeam | undefined> => {
      const targetTeamId = team.id;
      const putSeq = ++fetchSeqRef.current;
      const updated = await ipcBridge.team.setDeputy.invoke({ team_id: targetTeamId, slot_id });
      if (targetTeamId) {
        const teamKey = `team/${targetTeamId}`;
        const latestResolvedSeq = latestResolvedTeamByIdRef.current.get(targetTeamId)?.seq ?? 0;
        const inFlightSeqs = inFlightFetchSeqsByIdRef.current.get(targetTeamId);
        const hasInFlightNewerFetch = inFlightSeqs ? Array.from(inFlightSeqs).some((seq) => seq > putSeq) : false;
        const hasNewerTeamSnapshot = latestResolvedSeq > putSeq || hasInFlightNewerFetch;

        if (!hasNewerTeamSnapshot && updated && Array.isArray(updated.assistants)) {
          latestResolvedTeamByIdRef.current.set(targetTeamId, { seq: putSeq, team: updated });
          await globalMutate(teamKey, updated, { revalidate: false });
        }

        const refreshed = targetTeamId === currentTeamIdRef.current ? await mutateTeam() : await globalMutate(teamKey);
        if (refreshed && typeof refreshed === 'object' && Array.isArray((refreshed as TTeam).assistants)) {
          return refreshed as TTeam;
        }
      }
      return updated;
    },
    [team.id, globalMutate, mutateTeam]
  );

  const baseTeam = liveTeam && Array.isArray(liveTeam.assistants) && liveTeam.id === team.id ? liveTeam : team;
  const effectiveTeam = useMemo(() => {
    if (governanceOverlay.teamId !== baseTeam.id) return baseTeam;
    const slotKeys = Object.keys(governanceOverlay.bySlot);
    if (slotKeys.length === 0) return baseTeam;
    let changed = false;
    const nextAssistants = baseTeam.assistants.map((assistant) => {
      const entry = governanceOverlay.bySlot[assistant.slot_id];
      if (!entry) return assistant;
      const merged = mergeAssistantGovernance(assistant, entry.payload);
      if (merged !== assistant) changed = true;
      return merged;
    });
    if (!changed) return baseTeam;
    return {
      ...baseTeam,
      assistants: nextAssistants,
      ...(baseTeam.agents ? { agents: nextAssistants } : {}),
    };
  }, [baseTeam, governanceOverlay]);

  const removeAssistant = useCallback(
    async (slot_id: string) => {
      await removeTeamAssistantWithCronCleanup({
        team: effectiveTeam,
        slot_id,
        getConversation: getConversationOrNull,
        removeCronJob: (job_id) => ipcBridge.cron.removeJob.invoke({ job_id }),
        removeAgent: (params) => ipcBridge.team.removeAgent.invoke(params),
      });
      await mutateTeam();
    },
    [effectiveTeam, mutateTeam]
  );

  const teamSnapshotSeq = snapshotState.teamId === team.id ? snapshotState.seq : 0;

  return {
    effectiveTeam,
    teamSnapshotSeq,
    statusMap,
    membershipMutationBusy,
    addAssistant,
    renameAssistant,
    removeAssistant,
    setDeputy,
    mutateTeam,
  };
}
