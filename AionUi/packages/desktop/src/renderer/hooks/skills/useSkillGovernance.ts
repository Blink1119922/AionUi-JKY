/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { ipcBridge } from '@/common';
import { isBackendHttpError } from '@/common/adapter/httpBridge';
import type {
  SkillAuditAssetItem,
  SkillGovernanceAction,
  SkillGovernanceApplyResponse,
  SkillGovernanceAssistantItem,
  SkillGovernanceColdStandbyResponse,
  SkillGovernanceOverview,
  SkillGovernancePreviewResponse,
  SkillGovernanceRefreshSuggestionsResponse,
  SkillGovernanceRollbackConflict,
  SkillGovernanceRollbackResponse,
  SkillGovernanceSkillItem,
} from '@/common/types/skillGovernance';
import { Message } from '@arco-design/web-react';
import { useCallback, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import useSWR, { mutate as swrMutate } from 'swr';

export const SKILL_GOVERNANCE_OVERVIEW_SWR_KEY = 'skills.governance.overview';

export const SKILL_GOVERNANCE_RELATED_SWR_KEYS = [
  SKILL_GOVERNANCE_OVERVIEW_SWR_KEY,
  'assistants.list',
  'skills.list',
  'agents.boundAssistants.list',
] as const;

const UNDO_CONFLICT_CODE = 'SKILL_GOVERNANCE_UNDO_CONFLICT';
const REVISION_CONFLICT_CODE = 'SKILL_GOVERNANCE_REVISION_CONFLICT';
const ARCHIVE_BLOCKED_CODE = 'SKILL_GOVERNANCE_ARCHIVE_BLOCKED';
const BUSY_CONFLICT_CODE = 'SKILL_GOVERNANCE_BUSY';
const ASSISTANT_CONFLICT_CODE = 'SKILL_GOVERNANCE_ASSISTANT_CONFLICT';
const NO_BACKUP_CODE = 'SKILL_GOVERNANCE_NO_BACKUP';

export type SkillGovernanceConflictKind =
  | 'undo_conflict'
  | 'archive_blocked'
  | 'revision_conflict'
  | 'assistant_conflict'
  | 'no_backup'
  | null;

function readBackendErrorStatus(error: unknown): number | null {
  if (isBackendHttpError(error)) {
    return error.status;
  }
  if (
    error &&
    typeof error === 'object' &&
    'status' in error &&
    typeof (error as { status: unknown }).status === 'number'
  ) {
    return (error as { status: number }).status;
  }
  return null;
}

function readBackendErrorCode(error: unknown): string {
  if (isBackendHttpError(error)) {
    return error.code;
  }
  if (error && typeof error === 'object' && 'code' in error && typeof (error as { code: unknown }).code === 'string') {
    return (error as { code: string }).code;
  }
  return '';
}

export function classifySkillGovernanceError(error: unknown): SkillGovernanceConflictKind {
  if (readBackendErrorStatus(error) !== 409) return null;
  const code = readBackendErrorCode(error);
  if (code === UNDO_CONFLICT_CODE) return 'undo_conflict';
  if (code === ARCHIVE_BLOCKED_CODE) return 'archive_blocked';
  if (code === ASSISTANT_CONFLICT_CODE) return 'assistant_conflict';
  if (code === NO_BACKUP_CODE) return 'no_backup';
  if (code === REVISION_CONFLICT_CODE || code === BUSY_CONFLICT_CODE || code === '') {
    return 'revision_conflict';
  }
  return null;
}

export function isUndoConflictError(error: unknown): boolean {
  return classifySkillGovernanceError(error) === 'undo_conflict';
}

export function isRevisionConflictError(error: unknown): boolean {
  return classifySkillGovernanceError(error) === 'revision_conflict';
}

export function isArchiveBlockedError(error: unknown): boolean {
  return classifySkillGovernanceError(error) === 'archive_blocked';
}

export function isAssistantConflictError(error: unknown): boolean {
  return classifySkillGovernanceError(error) === 'assistant_conflict';
}

export function isNoBackupError(error: unknown): boolean {
  return classifySkillGovernanceError(error) === 'no_backup';
}

export function isHandledGovernanceConflictWarning(error: unknown): boolean {
  const kind = classifySkillGovernanceError(error);
  return kind === 'revision_conflict' || kind === 'assistant_conflict' || kind === 'no_backup';
}

export function extractArchiveBlockers(error: unknown): string[] {
  if (!error || typeof error !== 'object') return [];
  const candidate = error as { details?: unknown; body?: unknown };
  const tryRead = (obj: unknown): string[] | null => {
    if (!obj || typeof obj !== 'object') return null;
    if ('blockers' in obj && Array.isArray((obj as { blockers: unknown }).blockers)) {
      return (obj as { blockers: unknown[] }).blockers.filter((item): item is string => typeof item === 'string');
    }
    return null;
  };
  return (
    tryRead(candidate.details) ??
    tryRead(
      candidate.body && typeof candidate.body === 'object' && 'details' in candidate.body
        ? (candidate.body as { details: unknown }).details
        : null
    ) ??
    tryRead(candidate.body) ??
    []
  );
}

export function extractUndoConflicts(error: unknown): Array<string | SkillGovernanceRollbackConflict> {
  if (!error || typeof error !== 'object') {
    return [];
  }
  const candidate = error as {
    details?: unknown;
    body?: unknown;
  };
  const tryReadArray = (obj: unknown): Array<string | SkillGovernanceRollbackConflict> | null => {
    if (!obj || typeof obj !== 'object') return null;
    if ('conflicts' in obj && Array.isArray((obj as { conflicts: unknown }).conflicts)) {
      return (obj as { conflicts: Array<string | SkillGovernanceRollbackConflict> }).conflicts;
    }
    return null;
  };
  return (
    tryReadArray(candidate.details) ??
    tryReadArray(
      candidate.body && typeof candidate.body === 'object' && 'details' in candidate.body
        ? (candidate.body as { details: unknown }).details
        : null
    ) ??
    tryReadArray(candidate.body) ??
    []
  );
}

export interface UseSkillGovernanceOptions {
  enabled?: boolean;
}

export function useSkillGovernance(options?: UseSkillGovernanceOptions) {
  const { t } = useTranslation();
  const enabled = options?.enabled ?? true;
  const hasBridge = Boolean(ipcBridge.skillGovernance?.overview?.invoke);
  const [busyAction, setBusyAction] = useState<string | null>(null);

  const {
    data: overview,
    error,
    isLoading,
    isValidating,
    mutate: mutateOverview,
  } = useSWR<SkillGovernanceOverview | undefined>(enabled && hasBridge ? SKILL_GOVERNANCE_OVERVIEW_SWR_KEY : null, () =>
    ipcBridge.skillGovernance.overview.invoke()
  );

  const overviewRef = useRef<SkillGovernanceOverview | undefined>(overview);
  overviewRef.current = overview;

  const refreshOverview = useCallback(async () => {
    const next = await mutateOverview();
    if (next !== undefined) {
      overviewRef.current = next;
    }
    await swrMutate(SKILL_GOVERNANCE_OVERVIEW_SWR_KEY);
    return next;
  }, [mutateOverview]);

  const revalidateRelated = useCallback(async () => {
    const [next] = await Promise.all([
      mutateOverview(),
      ...SKILL_GOVERNANCE_RELATED_SWR_KEYS.map((key) => swrMutate(key)),
    ]);
    if (next !== undefined) {
      overviewRef.current = next;
    }
  }, [mutateOverview]);

  const getLatestOverview = useCallback(() => overviewRef.current, []);

  const resolveExpectedRevision = useCallback(async (explicitRevision?: number): Promise<number> => {
    if (typeof explicitRevision === 'number') {
      return explicitRevision;
    }
    if (typeof overviewRef.current?.revision === 'number') {
      return overviewRef.current.revision;
    }
    if (ipcBridge.skillGovernance?.overview?.invoke) {
      const fresh = await ipcBridge.skillGovernance.overview.invoke();
      overviewRef.current = fresh;
      return fresh.revision;
    }
    return 0;
  }, []);

  const handleConflictIfNeeded = useCallback(
    async (err: unknown) => {
      const kind = classifySkillGovernanceError(err);
      if (!kind) {
        return;
      }
      await refreshOverview();
      if (kind === 'undo_conflict' || kind === 'archive_blocked') {
        return;
      }
      if (kind === 'assistant_conflict') {
        Message.warning(
          t('settings.skillGovernance.assistantConflict', {
            defaultValue: 'Assistant definitions changed elsewhere. Refreshed to latest state — please preview again.',
          })
        );
        return;
      }
      if (kind === 'no_backup') {
        Message.warning(
          t('settings.skillGovernance.noBackupAvailable', {
            defaultValue: 'No rollbackable backup is available for the current version. Refreshed to latest state.',
          })
        );
        return;
      }
      if (kind === 'revision_conflict') {
        Message.warning(
          t('settings.skillGovernance.revisionConflict', {
            defaultValue: 'Skill configuration changed elsewhere. Refreshed to latest version — please retry.',
          })
        );
      }
    },
    [refreshOverview, t]
  );

  const previewAction = useCallback(
    async (action: SkillGovernanceAction, explicitRevision?: number): Promise<SkillGovernancePreviewResponse> => {
      setBusyAction('preview');
      try {
        const expectedRevision = await resolveExpectedRevision(explicitRevision);
        return await ipcBridge.skillGovernance.preview.invoke({ expectedRevision, action });
      } catch (err) {
        await handleConflictIfNeeded(err);
        throw err;
      } finally {
        setBusyAction(null);
      }
    },
    [handleConflictIfNeeded, resolveExpectedRevision]
  );

  const applyAction = useCallback(
    async (action: SkillGovernanceAction, explicitRevision?: number): Promise<SkillGovernanceApplyResponse> => {
      setBusyAction('apply');
      try {
        const expectedRevision = await resolveExpectedRevision(explicitRevision);
        const result = await ipcBridge.skillGovernance.apply.invoke({ expectedRevision, action });
        await revalidateRelated();
        return result;
      } catch (err) {
        await handleConflictIfNeeded(err);
        throw err;
      } finally {
        setBusyAction(null);
      }
    },
    [handleConflictIfNeeded, resolveExpectedRevision, revalidateRelated]
  );

  const rollback = useCallback(
    async (params?: { force?: boolean; expectedRevision?: number }): Promise<SkillGovernanceRollbackResponse> => {
      setBusyAction('rollback');
      try {
        const expectedRevision = await resolveExpectedRevision(params?.expectedRevision);
        const result = await ipcBridge.skillGovernance.rollback.invoke({
          expectedRevision,
          ...(params?.force ? { force: true } : {}),
        });
        await revalidateRelated();
        return result;
      } catch (err) {
        await handleConflictIfNeeded(err);
        throw err;
      } finally {
        setBusyAction(null);
      }
    },
    [handleConflictIfNeeded, resolveExpectedRevision, revalidateRelated]
  );

  const refreshSuggestions = useCallback(async (): Promise<SkillGovernanceRefreshSuggestionsResponse> => {
    setBusyAction('refreshSuggestions');
    try {
      const result = await ipcBridge.skillGovernance.refreshSuggestions.invoke();
      await refreshOverview();
      if (typeof result?.catalogRefreshedCount === 'number' && result.catalogRefreshedCount > 0) {
        await swrMutate('skills.list');
      }
      return result;
    } finally {
      setBusyAction(null);
    }
  }, [refreshOverview]);

  const coldStandby = useCallback(
    async (params: {
      action: 'archive' | 'restore';
      skillName: string;
      dryRun?: boolean;
      expectedRevision?: number;
    }): Promise<SkillGovernanceColdStandbyResponse> => {
      setBusyAction('coldStandby');
      try {
        const expectedRevision = await resolveExpectedRevision(params.expectedRevision);
        const result = await ipcBridge.skillGovernance.coldStandby.invoke({
          expectedRevision,
          action: params.action,
          skillName: params.skillName,
          ...(params.dryRun !== undefined ? { dryRun: params.dryRun } : {}),
        });
        if (!params.dryRun) {
          await revalidateRelated();
        }
        return result;
      } catch (err) {
        await handleConflictIfNeeded(err);
        throw err;
      } finally {
        setBusyAction(null);
      }
    },
    [handleConflictIfNeeded, resolveExpectedRevision, revalidateRelated]
  );

  const skillMap = useMemo(() => {
    const map = new Map<string, SkillGovernanceSkillItem>();
    for (const item of overview?.skills ?? []) {
      map.set(item.name, item);
    }
    return map;
  }, [overview?.skills]);

  const assistantMap = useMemo(() => {
    const map = new Map<string, SkillGovernanceAssistantItem>();
    for (const item of overview?.assistants ?? []) {
      map.set(item.assistantId, item);
    }
    return map;
  }, [overview?.assistants]);

  const assetMap = useMemo(() => {
    const map = new Map<string, SkillAuditAssetItem>();
    for (const item of overview?.auditSnapshot?.assets?.items ?? []) {
      map.set(item.name, item);
    }
    return map;
  }, [overview?.auditSnapshot?.assets?.items]);

  return {
    overview,
    error,
    isLoading,
    isValidating,
    busyAction,
    hasBridge,
    skillMap,
    assistantMap,
    assetMap,
    getLatestOverview,
    refreshOverview,
    revalidateRelated,
    previewAction,
    applyAction,
    rollback,
    refreshSuggestions,
    coldStandby,
  };
}
