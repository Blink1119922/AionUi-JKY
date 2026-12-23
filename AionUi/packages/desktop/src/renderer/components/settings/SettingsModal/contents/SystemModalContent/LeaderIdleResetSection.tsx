/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { ipcBridge } from '@/common';
import {
  buildLeaderIdleResetGlobalPolicyBody,
  clampLeaderIdleResetHours,
  normalizeLeaderIdleResetGlobalPolicy,
} from '@/common/adapter/teamMapper';
import {
  DEFAULT_LEADER_IDLE_RESET_GLOBAL_POLICY,
  MAX_LEADER_IDLE_RESET_HOURS,
  MIN_LEADER_IDLE_RESET_HOURS,
  type LeaderIdleResetGlobalPolicy,
} from '@/common/types/team/teamTypes';
import { Alert, Button, InputNumber, Message, Switch } from '@arco-design/web-react';
import React, { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import PreferenceRow from './PreferenceRow';

/**
 * Global default policy section for automatic idle context reset of team leaders.
 * Shared across Electron desktop and WebUI via `/api/settings/leader-idle-reset-policy`.
 */
const LeaderIdleResetSection: React.FC = () => {
  const { t } = useTranslation();
  const [policy, setPolicy] = useState<LeaderIdleResetGlobalPolicy>(DEFAULT_LEADER_IDLE_RESET_GLOBAL_POLICY);
  const [idleHoursInput, setIdleHoursInput] = useState<number | undefined>(undefined);
  const [loading, setLoading] = useState(true);
  const [loaded, setLoaded] = useState(false);
  const [loadError, setLoadError] = useState(false);
  const [saving, setSaving] = useState(false);

  const committedPolicyRef = useRef<LeaderIdleResetGlobalPolicy | null>(null);
  const idleHoursInputRef = useRef<number | undefined>(undefined);
  const loadSeqRef = useRef(0);
  const mutationSeqRef = useRef(0);
  const loadingRef = useRef(true);
  const loadedRef = useRef(false);
  const savingRef = useRef(false);
  const unmountedRef = useRef(false);

  const loadPolicy = useCallback(async () => {
    const seq = ++loadSeqRef.current;
    loadingRef.current = true;
    loadedRef.current = false;
    committedPolicyRef.current = null;
    idleHoursInputRef.current = undefined;
    setLoading(true);
    setLoaded(false);
    setLoadError(false);

    const getter = ipcBridge.systemSettings?.getLeaderIdleResetPolicy?.invoke;
    if (!getter) {
      if (unmountedRef.current || loadSeqRef.current !== seq) return;
      loadingRef.current = false;
      loadedRef.current = false;
      setLoading(false);
      setLoaded(false);
      setLoadError(true);
      return;
    }

    try {
      const fetched = await getter();
      if (unmountedRef.current || loadSeqRef.current !== seq) return;
      if (!fetched || typeof fetched !== 'object' || Array.isArray(fetched)) {
        throw new Error('Invalid leader idle reset policy payload');
      }
      const normalized = normalizeLeaderIdleResetGlobalPolicy(fetched);
      committedPolicyRef.current = normalized;
      idleHoursInputRef.current = normalized.idle_hours;
      loadedRef.current = true;
      setPolicy(normalized);
      setIdleHoursInput(normalized.idle_hours);
      setLoaded(true);
      setLoadError(false);
    } catch {
      if (unmountedRef.current || loadSeqRef.current !== seq) return;
      committedPolicyRef.current = null;
      idleHoursInputRef.current = undefined;
      loadedRef.current = false;
      setIdleHoursInput(undefined);
      setLoaded(false);
      setLoadError(true);
    } finally {
      if (!unmountedRef.current && loadSeqRef.current === seq) {
        loadingRef.current = false;
        setLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    unmountedRef.current = false;
    void loadPolicy();
    return () => {
      unmountedRef.current = true;
      loadSeqRef.current += 1;
    };
  }, [loadPolicy]);

  const commitPolicy = useCallback(
    async (nextPolicy: LeaderIdleResetGlobalPolicy) => {
      if (!loadedRef.current || !committedPolicyRef.current || loadingRef.current || savingRef.current) return;
      const normalized = buildLeaderIdleResetGlobalPolicyBody(nextPolicy);
      const seq = ++mutationSeqRef.current;

      savingRef.current = true;
      setSaving(true);
      setPolicy(normalized);
      setIdleHoursInput(normalized.idle_hours);
      idleHoursInputRef.current = normalized.idle_hours;

      try {
        const setter = ipcBridge.systemSettings?.setLeaderIdleResetPolicy?.invoke;
        if (!setter) {
          throw new Error('Leader idle reset policy bridge unavailable');
        }
        const saved = await setter(normalized);
        if (unmountedRef.current || seq !== mutationSeqRef.current) return;
        const authoritative = saved ? normalizeLeaderIdleResetGlobalPolicy(saved) : normalized;
        committedPolicyRef.current = authoritative;
        idleHoursInputRef.current = authoritative.idle_hours;
        setPolicy(authoritative);
        setIdleHoursInput(authoritative.idle_hours);
      } catch {
        if (unmountedRef.current || seq !== mutationSeqRef.current) return;
        const fallback = committedPolicyRef.current;
        if (fallback) {
          idleHoursInputRef.current = fallback.idle_hours;
          setPolicy(fallback);
          setIdleHoursInput(fallback.idle_hours);
        }
        Message.error(t('settings.leaderIdleReset.updateFailed'));
      } finally {
        if (!unmountedRef.current && seq === mutationSeqRef.current) {
          savingRef.current = false;
          setSaving(false);
        }
      }
    },
    [t]
  );

  const handleEnabledChange = useCallback(
    (checked: boolean) => {
      const current = committedPolicyRef.current;
      if (!loadedRef.current || !current) return;
      void commitPolicy({
        ...current,
        enabled: checked,
      });
    },
    [commitPolicy]
  );

  const handleIdleHoursChange = useCallback((val: number | undefined) => {
    if (!loadedRef.current) return;
    idleHoursInputRef.current = val;
    setIdleHoursInput(val);
  }, []);

  const handleIdleHoursCommit = useCallback(() => {
    const current = committedPolicyRef.current;
    if (!loadedRef.current || !current) return;
    const clamped = clampLeaderIdleResetHours(idleHoursInputRef.current, current.idle_hours);
    idleHoursInputRef.current = clamped;
    setIdleHoursInput(clamped);
    if (clamped === current.idle_hours) {
      return;
    }
    void commitPolicy({
      ...current,
      idle_hours: clamped,
    });
  }, [commitPolicy]);

  const handleRequireNoActiveTasksChange = useCallback(
    (checked: boolean) => {
      const current = committedPolicyRef.current;
      if (!loadedRef.current || !current) return;
      void commitPolicy({
        ...current,
        require_no_active_tasks: checked,
      });
    },
    [commitPolicy]
  );

  const controlsDisabled = !loaded || loading || saving || loadError;

  return (
    <div className='px-[12px] md:px-[32px] py-16px bg-2 rd-16px' data-testid='leader-idle-reset-settings-section'>
      <div className='text-14px font-medium text-t-primary mb-8px'>{t('settings.leaderIdleReset.title')}</div>
      {loadError ? (
        <div className='mb-12px' data-testid='leader-idle-reset-load-error'>
          <Alert
            type='error'
            showIcon
            content={t('settings.leaderIdleReset.loadFailed')}
            action={
              <Button
                size='mini'
                type='primary'
                loading={loading}
                onClick={() => void loadPolicy()}
                data-testid='leader-idle-reset-retry-btn'
              >
                {t('common.retry')}
              </Button>
            }
          />
        </div>
      ) : null}
      <div className='w-full flex flex-col divide-y divide-border-2'>
        <PreferenceRow
          label={t('settings.leaderIdleReset.enabled')}
          description={t('settings.leaderIdleReset.enabledDesc')}
        >
          <Switch
            checked={loaded ? policy.enabled : false}
            disabled={controlsDisabled}
            onChange={handleEnabledChange}
            data-testid='leader-idle-reset-enabled-switch'
            aria-label={t('settings.leaderIdleReset.enabled')}
          />
        </PreferenceRow>

        <PreferenceRow
          label={t('settings.leaderIdleReset.idleHours')}
          description={t('settings.leaderIdleReset.idleHoursDesc')}
        >
          <InputNumber
            value={loaded ? idleHoursInput : undefined}
            onChange={handleIdleHoursChange}
            onBlur={handleIdleHoursCommit}
            onKeyDown={(event) => {
              if ('key' in event && (event as KeyboardEvent).key === 'Enter') {
                handleIdleHoursCommit();
              }
            }}
            min={MIN_LEADER_IDLE_RESET_HOURS}
            max={MAX_LEADER_IDLE_RESET_HOURS}
            step={1}
            precision={0}
            disabled={controlsDisabled}
            style={{ width: 120 }}
            suffix={t('settings.leaderIdleReset.hoursSuffix')}
            data-testid='leader-idle-reset-hours-input'
            aria-label={t('settings.leaderIdleReset.idleHours')}
          />
        </PreferenceRow>

        <PreferenceRow
          label={t('settings.leaderIdleReset.requireNoActiveTasks')}
          description={t('settings.leaderIdleReset.requireNoActiveTasksDesc')}
        >
          <Switch
            checked={loaded ? policy.require_no_active_tasks : false}
            disabled={controlsDisabled}
            onChange={handleRequireNoActiveTasksChange}
            data-testid='leader-idle-reset-tasks-switch'
            aria-label={t('settings.leaderIdleReset.requireNoActiveTasks')}
          />
        </PreferenceRow>
      </div>
    </div>
  );
};

export default LeaderIdleResetSection;
