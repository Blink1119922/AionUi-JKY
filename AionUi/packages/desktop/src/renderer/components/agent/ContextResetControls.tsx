/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import {
  capturePendingResetKeyBaseline,
  createContextResetIdempotencyKey,
  createEmptyContextResetSnapshot,
  evaluatePendingResetKeyAgainstObservedState,
  formatContextResetStateIdentity,
  getUnboundContextResetFailure,
  mergeContextResetSnapshot,
  resolveHonestBindingView,
  type ContextResetSnapshot,
  type ContextResetState,
  type MergeContextResetOptions,
  type PendingResetKeyBaseline,
} from '@/common/types/contextReset';
import { Alert, Button, Input, Message, Modal, Tag } from '@arco-design/web-react';
import React, { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';

const ContextResetHandoffInput: React.FC<{
  label: string;
  placeholder: string;
  hint: string;
  initialValue?: string;
  onValueChange: (value: string) => void;
}> = ({ label, placeholder, hint, initialValue = '', onValueChange }) => {
  const [value, setValue] = useState(initialValue);

  return (
    <div className='flex flex-col gap-6px pt-4px border-t border-solid border-[color:var(--border-base)] text-left'>
      <label className='text-12px font-500 text-t-primary'>{label}</label>
      <Input
        size='small'
        allowClear
        value={value}
        placeholder={placeholder}
        aria-label={label}
        data-testid='context-reset-handoff-input'
        onChange={(next) => {
          setValue(next);
          onValueChange(next);
        }}
      />
      <span className='text-11px text-t-secondary leading-relaxed'>{hint}</span>
    </div>
  );
};

export function openContextResetConfirmModal({
  title,
  content,
  okText,
  cancelText,
  handoffLabel,
  handoffPlaceholder,
  handoffHint,
  initialHandoffPath = '',
  resolveIdempotencyKey,
  onSubmit,
}: {
  title: string;
  content: string;
  okText: string;
  cancelText: string;
  handoffLabel: string;
  handoffPlaceholder: string;
  handoffHint: string;
  initialHandoffPath?: string | null;
  resolveIdempotencyKey?: (handoffPath: string) => string;
  onSubmit: (payload: { handoffPath: string; idempotencyKey: string; attempt: number }) => Promise<void>;
}): void {
  const normalizedInitialHandoffPath = typeof initialHandoffPath === 'string' ? initialHandoffPath : '';
  let currentHandoffPath = normalizedInitialHandoffPath;
  let attempt = 0;
  const fallbackKey = createContextResetIdempotencyKey();

  Modal.confirm({
    title,
    content,
    okText,
    cancelText,
    okButtonProps: { status: 'danger' },
    footer: (cancelButtonNode, okButtonNode) => (
      <div className='flex flex-col gap-12px w-full text-left'>
        <ContextResetHandoffInput
          label={handoffLabel}
          placeholder={handoffPlaceholder}
          hint={handoffHint}
          initialValue={normalizedInitialHandoffPath}
          onValueChange={(next) => {
            currentHandoffPath = next;
          }}
        />
        <div className='flex items-center justify-end gap-8px'>
          {cancelButtonNode}
          {okButtonNode}
        </div>
      </div>
    ),
    onOk: async () => {
      attempt += 1;
      const trimmedPath = currentHandoffPath.trim();
      const idempotencyKey = resolveIdempotencyKey ? resolveIdempotencyKey(trimmedPath) : fallbackKey;
      await onSubmit({
        handoffPath: trimmedPath,
        idempotencyKey,
        attempt,
      });
    },
  });
}

/**
 * Reusable idempotency-key holder per reset target (`R4` / `🔴 1`):
 * - Reuses the same `idempotency_key` if a reset request fails with an uncertain
 *   outcome (e.g. packet loss / timeout) and the user retries with the same `handoff_path`.
 * - Automatically rotates/clears the pending key once authoritative server state
 *   (`observedState`) advances past the baseline snapshot captured when the key
 *   was minted, so a subsequent brand-new reset after packet-loss recovery gets
 *   a fresh key instead of replaying the old receipt.
 */
export function useStableResetIdempotencyKey(
  scopeKey: string,
  observedState?: ContextResetState | null,
  isScopeHydrated = true
) {
  const pendingRef = useRef<{
    scopeKey: string;
    handoffPath: string;
    key: string;
    baseline: PendingResetKeyBaseline;
  } | null>(null);
  const latestObservedRef = useRef<{ state: ContextResetState | null | undefined; hydrated: boolean }>({
    state: observedState,
    hydrated: isScopeHydrated,
  });
  latestObservedRef.current = { state: observedState, hydrated: isScopeHydrated };

  const reconcilePendingKey = useCallback(() => {
    const pending = pendingRef.current;
    if (!pending || pending.scopeKey !== scopeKey) return;
    const { state, hydrated } = latestObservedRef.current;
    const decision = evaluatePendingResetKeyAgainstObservedState(pending.baseline, pending.key, state, hydrated);
    if (decision === 'confirmed') {
      pendingRef.current = null;
    } else if (decision === 'hydrate_baseline') {
      pending.baseline = capturePendingResetKeyBaseline(state, true);
    }
  }, [scopeKey]);

  useEffect(() => {
    pendingRef.current = null;
  }, [scopeKey]);

  useEffect(() => {
    reconcilePendingKey();
  }, [reconcilePendingKey, observedState, isScopeHydrated]);

  const getKeyForAttempt = useCallback(
    (handoffPath: string) => {
      const normalized = handoffPath.trim();
      reconcilePendingKey();
      const { state, hydrated } = latestObservedRef.current;
      const pending = pendingRef.current;
      if (
        pending?.scopeKey === scopeKey &&
        (pending.handoffPath === normalized ||
          (state?.request_id?.trim() === pending.key && getUnboundContextResetFailure(state)))
      ) {
        return pending.key;
      }
      const nextKey = createContextResetIdempotencyKey();
      pendingRef.current = {
        scopeKey,
        handoffPath: normalized,
        key: nextKey,
        baseline: capturePendingResetKeyBaseline(state, hydrated),
      };
      return nextKey;
    },
    [reconcilePendingKey, scopeKey]
  );

  const clearKeyAfterSuccess = useCallback(() => {
    pendingRef.current = null;
  }, []);

  return { getKeyForAttempt, clearKeyAfterSuccess };
}

/**
 * Tracks monotonic `(boot_generation, state_version)` context-reset state isolated
 * by `scopeKey` (`🔴 5` / `🔴 B` / `🔴 C`), alongside per-scope monotonic request
 * sequence allocation and hydration tracking that survive child remounts.
 */
export function useContextResetStateTracker(
  scopeKey: string,
  serverState?: ContextResetState | null
): {
  state: ContextResetState | null;
  snapshot: ContextResetSnapshot;
  isHydrated: boolean;
  nextRequestSeq: (explicitScopeKey?: string) => number;
  applyIncomingState: (
    incoming: ContextResetState | null | undefined,
    options?: MergeContextResetOptions,
    explicitScopeKey?: string
  ) => void;
} {
  const [snapshotsByScope, setSnapshotsByScope] = useState<Record<string, ContextResetSnapshot>>(() =>
    scopeKey ? { [scopeKey]: createEmptyContextResetSnapshot(serverState ?? null) } : {}
  );
  const [hydratedByScope, setHydratedByScope] = useState<Record<string, boolean>>(() =>
    scopeKey && serverState !== undefined ? { [scopeKey]: true } : {}
  );
  const seqByScopeRef = useRef<Record<string, number>>({});
  const lastServerStateByScopeRef = useRef<Record<string, ContextResetState | null | undefined>>(
    scopeKey ? { [scopeKey]: serverState } : {}
  );

  const nextRequestSeq = useCallback(
    (explicitScopeKey?: string): number => {
      const targetScopeKey = explicitScopeKey ?? scopeKey;
      if (!targetScopeKey) return 0;
      const next = (seqByScopeRef.current[targetScopeKey] ?? 0) + 1;
      seqByScopeRef.current[targetScopeKey] = next;
      return next;
    },
    [scopeKey]
  );

  useEffect(() => {
    if (!scopeKey) return;
    const prevServerState = lastServerStateByScopeRef.current[scopeKey];
    lastServerStateByScopeRef.current[scopeKey] = serverState;
    if (serverState !== undefined) {
      setHydratedByScope((prev) => (prev[scopeKey] ? prev : { ...prev, [scopeKey]: true }));
    }
    setSnapshotsByScope((prev) => {
      const existing = prev[scopeKey];
      if (!existing) {
        if (serverState === undefined) return prev;
        return {
          ...prev,
          [scopeKey]: createEmptyContextResetSnapshot(serverState ?? null),
        };
      }
      if (serverState === undefined) {
        return prev;
      }
      const shouldClearOnNull = serverState === null && prevServerState !== undefined && prevServerState !== null;
      const merged = mergeContextResetSnapshot(
        existing,
        serverState,
        shouldClearOnNull ? { clearOnNull: true, requestSeq: nextRequestSeq(scopeKey) } : undefined
      );
      if (merged === existing) return prev;
      return {
        ...prev,
        [scopeKey]: merged,
      };
    });
  }, [nextRequestSeq, scopeKey, serverState]);

  const applyIncomingState = useCallback(
    (incoming: ContextResetState | null | undefined, options?: MergeContextResetOptions, explicitScopeKey?: string) => {
      const targetScopeKey = explicitScopeKey ?? scopeKey;
      if (!targetScopeKey) return;
      if (incoming !== undefined) {
        setHydratedByScope((prev) => (prev[targetScopeKey] ? prev : { ...prev, [targetScopeKey]: true }));
      }
      setSnapshotsByScope((prev) => {
        const base = prev[targetScopeKey] ?? createEmptyContextResetSnapshot(null);
        const merged = mergeContextResetSnapshot(base, incoming, options);
        if (prev[targetScopeKey] && merged === base) return prev;
        return {
          ...prev,
          [targetScopeKey]: merged,
        };
      });
    },
    [scopeKey]
  );

  const effectiveSnapshot =
    (scopeKey ? snapshotsByScope[scopeKey] : undefined) ?? createEmptyContextResetSnapshot(serverState ?? null);
  const isHydrated = scopeKey ? Boolean(hydratedByScope[scopeKey] || serverState !== undefined) : false;

  return {
    state: effectiveSnapshot.state,
    snapshot: effectiveSnapshot,
    isHydrated,
    nextRequestSeq,
    applyIncomingState,
  };
}

type ContextResetTranslate = ReturnType<typeof useTranslation>['t'];

function formatHandoffFailure(state: ContextResetState, t: ContextResetTranslate): string {
  const reason = state.failure_reason?.trim();
  return reason
    ? t('agent.contextReset.status.handoffFailed', { reason })
    : t('agent.contextReset.status.handoffFailedNoReason');
}

export function presentContextHandoffRetryToast(state: ContextResetState, t: ContextResetTranslate): void {
  switch (state.handoff_state) {
    case 'failed_awaiting_retry':
      Message.error(formatHandoffFailure(state, t));
      break;
    case 'pending_probe_confirmation':
      Message.warning(t('agent.contextReset.status.handoffPendingProbe'));
      break;
    case 'version_read':
      Message.success(t('agent.contextReset.status.handoffVersionRead'));
      break;
    case 'dispatched':
      Message.info(t('agent.contextReset.status.handoffDispatched'));
      break;
  }
}

export type ContextResetStatusBannerProps = {
  state: ContextResetState | null | undefined;
  /**
   * Returns `true` when the backend accepted the retry (clearing the banner's
   * cached retry idempotency key), or `false` on failure so retrying reuses the key (`🔴 3`).
   */
  onRetryHandoff?: (params: { handoff_path?: string; idempotency_key: string }) => Promise<boolean>;
  /**
   * Returns `true` when the backend accepted the skip, or `false` on failure (`🔴 3`).
   */
  onSkipHandoff?: (params: { idempotency_key: string }) => Promise<boolean>;
  onResumeUnboundHandoff?: () => Promise<void>;
  startupRetryLabel?: string;
  testIdPrefix?: string;
  className?: string;
  onDismiss?: (stateIdentity: string) => void;
};

export const ContextResetStatusBanner: React.FC<ContextResetStatusBannerProps> = ({
  state,
  onRetryHandoff,
  onSkipHandoff,
  onResumeUnboundHandoff,
  startupRetryLabel,
  testIdPrefix = 'context-reset-banner',
  className,
  onDismiss,
}) => {
  const { t } = useTranslation();
  const [dismissedIdentity, setDismissedIdentity] = useState<string | null>(null);
  const [retryPathDraft, setRetryPathDraft] = useState<string>(state?.handoff_path ?? '');
  const [retrying, setRetrying] = useState(false);
  const [skipping, setSkipping] = useState(false);
  const retryKeyRef = useRef<{ path: string; key: string } | null>(null);
  const skipKeyRef = useRef<string | null>(null);

  useEffect(() => {
    setRetryPathDraft(state?.handoff_path ?? '');
    retryKeyRef.current = null;
    skipKeyRef.current = null;
  }, [state?.request_id, state?.handoff_path, state?.handoff_state]);

  if (!state) return null;

  const stateIdentity = formatContextResetStateIdentity(state);
  const bindingView = resolveHonestBindingView(state);
  const unboundFailure = getUnboundContextResetFailure(state);
  const canResumeUnboundHandoff = Boolean(
    onResumeUnboundHandoff &&
    unboundFailure &&
    state.handoff_state === 'failed_awaiting_retry' &&
    state.request_id?.trim()
  );
  const startupFailure = startupRetryLabel && !canResumeUnboundHandoff ? unboundFailure : undefined;

  const isActionableHandoff =
    state.handoff_state === 'pending_probe_confirmation' || state.handoff_state === 'failed_awaiting_retry';
  // `🟡 1` / 设计 §4.1-4: Same-new-ID retry/skip controls require a confirmed non-empty bound session ID.
  const canOperateSameContextHandoff =
    isActionableHandoff && bindingView.kind === 'bound' && Boolean(onRetryHandoff || onSkipHandoff);
  const canDismiss = !canOperateSameContextHandoff && !canResumeUnboundHandoff && state.handoff_state !== 'dispatched';

  if (canDismiss && dismissedIdentity === stateIdentity) {
    return null;
  }

  const alertType: 'info' | 'success' | 'warning' | 'error' =
    startupFailure || state.handoff_state === 'failed_awaiting_retry'
      ? 'error'
      : state.handoff_state === 'pending_probe_confirmation'
        ? 'warning'
        : state.handoff_state === 'dispatched' || bindingView.kind === 'awaiting_first_turn'
          ? 'info'
          : 'success';

  const handleResumeUnboundHandoff = async () => {
    if (!onResumeUnboundHandoff || retrying) return;
    setRetrying(true);
    try {
      await onResumeUnboundHandoff();
    } finally {
      setRetrying(false);
    }
  };

  const handleRetry = async () => {
    if (!onRetryHandoff || retrying || skipping) return;
    const trimmed = retryPathDraft.trim();
    if (!retryKeyRef.current || retryKeyRef.current.path !== trimmed) {
      retryKeyRef.current = { path: trimmed, key: createContextResetIdempotencyKey() };
    }
    setRetrying(true);
    try {
      const ok = await onRetryHandoff({
        ...(trimmed.length > 0 ? { handoff_path: trimmed } : {}),
        idempotency_key: retryKeyRef.current.key,
      });
      if (ok) {
        retryKeyRef.current = null;
      }
    } catch {
      // Keep retryKeyRef.current intact so subsequent click reuses the same key.
    } finally {
      setRetrying(false);
    }
  };

  const handleSkip = async () => {
    if (!onSkipHandoff || retrying || skipping) return;
    if (!skipKeyRef.current) {
      skipKeyRef.current = createContextResetIdempotencyKey();
    }
    setSkipping(true);
    try {
      const ok = await onSkipHandoff({ idempotency_key: skipKeyRef.current });
      if (ok) {
        skipKeyRef.current = null;
      }
    } catch {
      // Keep skipKeyRef.current intact so subsequent click reuses the same key.
    } finally {
      setSkipping(false);
    }
  };

  const renderHandoffNode = () => {
    switch (state.handoff_state) {
      case 'none':
        return null;
      case 'dispatched':
        return (
          <span className='text-12px text-t-secondary' data-testid={`${testIdPrefix}-handoff-dispatched`}>
            {t('agent.contextReset.status.handoffDispatched')}
          </span>
        );
      case 'version_read':
        return (
          <span className='text-12px text-t-secondary' data-testid={`${testIdPrefix}-handoff-version-read`}>
            {t('agent.contextReset.status.handoffVersionRead')}
          </span>
        );
      case 'pending_probe_confirmation':
        return (
          <span className='text-12px text-t-primary' data-testid={`${testIdPrefix}-handoff-pending-probe`}>
            {t('agent.contextReset.status.handoffPendingProbe')}
          </span>
        );
      case 'failed_awaiting_retry': {
        return (
          <span className='text-12px text-t-primary' data-testid={`${testIdPrefix}-handoff-failed`}>
            {formatHandoffFailure(state, t)}
          </span>
        );
      }
      case 'skipped':
        return (
          <span className='text-12px text-t-secondary' data-testid={`${testIdPrefix}-handoff-skipped`}>
            {t('agent.contextReset.status.handoffSkipped')}
          </span>
        );
    }
  };

  return (
    <div
      className={className ?? 'px-12px py-6px shrink-0 border-b border-solid border-[color:var(--border-base)] bg-1'}
      data-testid={testIdPrefix}
      data-binding-state={bindingView.kind}
      data-handoff-state={state.handoff_state}
    >
      <Alert
        type={alertType}
        showIcon
        closable={canDismiss}
        onClose={() => {
          setDismissedIdentity(stateIdentity);
          onDismiss?.(stateIdentity);
        }}
        content={
          <div className='flex flex-col gap-6px'>
            <div className='flex flex-wrap items-center gap-8px'>
              {bindingView.kind === 'bound' ? (
                <span className='text-12px font-500 text-t-primary' data-testid={`${testIdPrefix}-binding-bound`}>
                  {t('agent.contextReset.status.boundWithId', { sessionId: bindingView.sessionId })}
                </span>
              ) : startupFailure ? (
                <span className='text-12px font-500 text-t-primary' data-testid={`${testIdPrefix}-startup-failed`}>
                  {t('agent.contextReset.status.startupFailed', {
                    reason: startupFailure,
                    retryAction: startupRetryLabel,
                  })}
                </span>
              ) : !canResumeUnboundHandoff ? (
                <span className='text-12px font-500 text-t-primary' data-testid={`${testIdPrefix}-binding-awaiting`}>
                  {state.runtime_status === 'dormant'
                    ? t('agent.contextReset.status.dormantCleared')
                    : t('agent.contextReset.status.awaitingFirstTurn')}
                </span>
              ) : null}
              {(state.preserved_unread_count ?? 0) > 0 && (
                <Tag size='small' data-testid={`${testIdPrefix}-preserved-unread`}>
                  {t('agent.contextReset.status.preservedUnread', { count: state.preserved_unread_count })}
                </Tag>
              )}
            </div>
            {!startupFailure && renderHandoffNode()}
            {canResumeUnboundHandoff && (
              <div className='flex flex-wrap items-center gap-8px'>
                <Button
                  size='mini'
                  type='primary'
                  loading={retrying}
                  disabled={retrying}
                  onClick={() => void handleResumeUnboundHandoff()}
                >
                  {t('agent.contextReset.status.resumeHandoff')}
                </Button>
                <span className='text-12px text-t-secondary'>{t('agent.contextReset.status.resumeHandoffHint')}</span>
              </div>
            )}
            {canOperateSameContextHandoff && (
              <div className='flex flex-col gap-6px pt-2px'>
                {onRetryHandoff && (
                  <Input
                    size='mini'
                    allowClear
                    value={retryPathDraft}
                    placeholder={t('agent.contextReset.status.retryPathPlaceholder')}
                    aria-label={t('agent.contextReset.handoffLabel')}
                    data-testid={`${testIdPrefix}-retry-path-input`}
                    onChange={setRetryPathDraft}
                  />
                )}
                <div className='flex flex-wrap items-center gap-8px'>
                  {onRetryHandoff && (
                    <Button
                      size='mini'
                      type='primary'
                      loading={retrying}
                      disabled={skipping}
                      data-testid={`${testIdPrefix}-retry-handoff`}
                      onClick={() => void handleRetry()}
                    >
                      {t('agent.contextReset.status.retryHandoff')}
                    </Button>
                  )}
                  {onSkipHandoff && (
                    <Button
                      size='mini'
                      type='secondary'
                      loading={skipping}
                      disabled={retrying}
                      data-testid={`${testIdPrefix}-skip-handoff`}
                      onClick={() => void handleSkip()}
                    >
                      {t('agent.contextReset.status.skipHandoff')}
                    </Button>
                  )}
                </div>
              </div>
            )}
          </div>
        }
      />
    </div>
  );
};
