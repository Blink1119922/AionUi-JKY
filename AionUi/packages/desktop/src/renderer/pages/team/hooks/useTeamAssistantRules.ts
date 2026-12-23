/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { ipcBridge } from '@/common';
import type {
  TeamApplyAllAssistantRulesResponse,
  TeamApplyAssistantRulesSlotResult,
  TeamAssistantRuleSlotStatus,
  TeamAssistantRulesStatusResponse,
} from '@/common/types/team/teamTypes';
import { useCallback, useMemo, useState } from 'react';
import useSWR from 'swr';

export function useTeamAssistantRules(teamId: string) {
  const canQueryStatus = Boolean(teamId && ipcBridge.team?.getAssistantRulesStatus?.invoke);
  const { data, mutate } = useSWR<TeamAssistantRulesStatusResponse>(
    canQueryStatus ? ['team-assistant-rules-status', teamId] : null,
    () => ipcBridge.team.getAssistantRulesStatus.invoke({ team_id: teamId }),
    { revalidateOnFocus: true, shouldRetryOnError: false }
  );

  const [applyingSlotIds, setApplyingSlotIds] = useState<Set<string>>(() => new Set());
  const [applyingAll, setApplyingAll] = useState(false);

  const statusBySlotId = useMemo(() => {
    const map = new Map<string, TeamAssistantRuleSlotStatus>();
    for (const slot of data?.slots ?? []) {
      map.set(slot.slotId, slot);
    }
    return map;
  }, [data?.slots]);

  const staleCount = useMemo(() => (data?.slots ?? []).filter((slot) => slot.stale).length, [data?.slots]);

  const refreshRulesStatus = useCallback(async () => {
    if (!canQueryStatus) return undefined;
    return mutate();
  }, [canQueryStatus, mutate]);

  const applySlotRules = useCallback(
    async (slotId: string): Promise<TeamApplyAssistantRulesSlotResult> => {
      setApplyingSlotIds((prev) => {
        const next = new Set(prev);
        next.add(slotId);
        return next;
      });
      try {
        const result = await ipcBridge.team.applyAgentAssistantRules.invoke({
          team_id: teamId,
          slot_id: slotId,
        });
        await refreshRulesStatus();
        return result;
      } finally {
        setApplyingSlotIds((prev) => {
          if (!prev.has(slotId)) return prev;
          const next = new Set(prev);
          next.delete(slotId);
          return next;
        });
      }
    },
    [refreshRulesStatus, teamId]
  );

  const applyAllRules = useCallback(
    async (slotIds?: string[]): Promise<TeamApplyAllAssistantRulesResponse> => {
      setApplyingAll(true);
      try {
        const result = await ipcBridge.team.applyTeamAssistantRules.invoke({
          team_id: teamId,
          ...(slotIds ? { slotIds } : {}),
        });
        await refreshRulesStatus();
        return result;
      } finally {
        setApplyingAll(false);
      }
    },
    [refreshRulesStatus, teamId]
  );

  return {
    statusBySlotId,
    staleCount,
    applyingSlotIds,
    applyingAll,
    refreshRulesStatus,
    applySlotRules,
    applyAllRules,
  };
}
