/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { Alert, Button, InputNumber, Message, Modal, Radio, Spin, Switch, Tag } from '@arco-design/web-react';
import React, { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ipcBridge } from '@/common';
import {
  buildTeamLeaderIdleResetPolicyBody,
  clampLeaderIdleResetHours,
  isLeaderIdleResetSupportedBackend,
  normalizeLeaderIdleResetGlobalPolicy,
  normalizeTeamLeaderIdleResetPolicy,
} from '@/common/adapter/teamMapper';
import {
  DEFAULT_LEADER_IDLE_RESET_HOURS,
  MAX_LEADER_IDLE_RESET_HOURS,
  MIN_LEADER_IDLE_RESET_HOURS,
  type LeaderIdleResetGlobalPolicy,
  type TeamAssistant,
  type TeamLeaderIdleResetPolicy,
} from '@/common/types/team/teamTypes';

type PolicyMode = TeamLeaderIdleResetPolicy['mode'];

type Props = {
  visible: boolean;
  teamId: string;
  leader: TeamAssistant | null;
  effectiveBackend?: string;
  onClose: () => void;
};

const TeamLeaderIdleResetModal: React.FC<Props> = ({ visible, teamId, leader, effectiveBackend, onClose }) => {
  const { t } = useTranslation();
  const [loading, setLoading] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [globalPolicy, setGlobalPolicy] = useState<LeaderIdleResetGlobalPolicy | null>(null);
  const [mode, setMode] = useState<PolicyMode>('inherit');
  const [customIdleHours, setCustomIdleHours] = useState<number | undefined>(DEFAULT_LEADER_IDLE_RESET_HOURS);
  const [customRequireNoActiveTasks, setCustomRequireNoActiveTasks] = useState(true);

  const customIdleHoursRef = useRef<number | undefined>(DEFAULT_LEADER_IDLE_RESET_HOURS);
  const sessionSeqRef = useRef(0);
  const tRef = useRef(t);
  tRef.current = t;

  const leaderSlotId = leader?.slot_id ?? '';
  const resolvedBackend = effectiveBackend || leader?.assistant_backend || '';
  const isLeaderSupported = isLeaderIdleResetSupportedBackend(resolvedBackend);

  useEffect(() => {
    const seq = ++sessionSeqRef.current;
    if (!visible || !teamId || !leaderSlotId) {
      setLoading(false);
      setSubmitting(false);
      setLoadError(null);
      setSaveError(null);
      return;
    }

    setLoading(true);
    setSubmitting(false);
    setLoadError(null);
    setSaveError(null);

    const loadPolicies = async () => {
      try {
        const teamGetter = ipcBridge.team?.getLeaderIdleResetPolicy?.invoke;
        if (!teamGetter) {
          throw new Error('Team leader idle reset policy bridge unavailable');
        }
        const globalGetter = ipcBridge.systemSettings?.getLeaderIdleResetPolicy?.invoke;
        const [rawTeamPolicy, rawGlobalPolicy] = await Promise.all([
          teamGetter({ team_id: teamId }),
          globalGetter
            ? globalGetter().catch((): LeaderIdleResetGlobalPolicy | null => null)
            : Promise.resolve<LeaderIdleResetGlobalPolicy | null>(null),
        ]);
        if (sessionSeqRef.current !== seq) return;

        const normalizedTeam = normalizeTeamLeaderIdleResetPolicy(rawTeamPolicy);
        const normalizedGlobal = rawGlobalPolicy ? normalizeLeaderIdleResetGlobalPolicy(rawGlobalPolicy) : null;
        setGlobalPolicy(normalizedGlobal);
        setMode(normalizedTeam.mode);

        if (normalizedTeam.mode === 'custom') {
          customIdleHoursRef.current = normalizedTeam.idle_hours;
          setCustomIdleHours(normalizedTeam.idle_hours);
          setCustomRequireNoActiveTasks(normalizedTeam.require_no_active_tasks);
        } else {
          const fallbackHours = normalizedGlobal?.idle_hours ?? DEFAULT_LEADER_IDLE_RESET_HOURS;
          customIdleHoursRef.current = fallbackHours;
          setCustomIdleHours(fallbackHours);
          setCustomRequireNoActiveTasks(normalizedGlobal?.require_no_active_tasks ?? true);
        }
      } catch {
        if (sessionSeqRef.current !== seq) return;
        setLoadError(tRef.current('team.leaderIdleReset.loadFailed'));
      } finally {
        if (sessionSeqRef.current === seq) {
          setLoading(false);
        }
      }
    };

    void loadPolicies();
  }, [leaderSlotId, teamId, visible]);

  const handleHoursChange = useCallback((val: number | undefined) => {
    customIdleHoursRef.current = val;
    setCustomIdleHours(val);
    setSaveError(null);
  }, []);

  const handleHoursBlur = useCallback(() => {
    const clamped = clampLeaderIdleResetHours(customIdleHoursRef.current, DEFAULT_LEADER_IDLE_RESET_HOURS);
    customIdleHoursRef.current = clamped;
    setCustomIdleHours(clamped);
  }, []);

  const handleSave = useCallback(async () => {
    if (!isLeaderSupported || loading || submitting || Boolean(loadError) || !teamId) return;
    const seq = sessionSeqRef.current;
    setSubmitting(true);
    setSaveError(null);

    const payload: TeamLeaderIdleResetPolicy = buildTeamLeaderIdleResetPolicyBody(
      mode === 'custom'
        ? {
            mode: 'custom',
            idle_hours: clampLeaderIdleResetHours(customIdleHoursRef.current, DEFAULT_LEADER_IDLE_RESET_HOURS),
            require_no_active_tasks: customRequireNoActiveTasks,
          }
        : mode === 'disabled'
          ? { mode: 'disabled' }
          : { mode: 'inherit' }
    );

    try {
      const setter = ipcBridge.team?.setLeaderIdleResetPolicy?.invoke;
      if (!setter) {
        throw new Error('Team leader idle reset policy bridge unavailable');
      }
      await setter({ team_id: teamId, policy: payload });
      if (sessionSeqRef.current !== seq) return;
      Message.success(t('team.leaderIdleReset.saveSuccess'));
      onClose();
    } catch {
      if (sessionSeqRef.current !== seq) return;
      const errText = t('team.leaderIdleReset.saveFailed');
      setSaveError(errText);
      Message.error(errText);
    } finally {
      if (sessionSeqRef.current === seq) {
        setSubmitting(false);
      }
    }
  }, [customRequireNoActiveTasks, isLeaderSupported, loadError, loading, mode, onClose, submitting, t, teamId]);

  if (!leader) {
    return null;
  }

  const controlsDisabled = !isLeaderSupported || loading || submitting || Boolean(loadError);

  return (
    <Modal
      visible={visible}
      title={t('team.leaderIdleReset.modalTitle')}
      onCancel={submitting ? undefined : onClose}
      maskClosable={!submitting}
      escToExit={!submitting}
      unmountOnExit
      footer={
        <div className='flex items-center justify-end gap-8px'>
          <Button onClick={onClose} disabled={submitting} data-testid='team-leader-idle-reset-cancel-btn'>
            {t('common.cancel')}
          </Button>
          <Button
            type='primary'
            loading={submitting}
            disabled={controlsDisabled}
            onClick={() => void handleSave()}
            data-testid='team-leader-idle-reset-save-btn'
          >
            {t('team.leaderIdleReset.save')}
          </Button>
        </div>
      }
    >
      <div data-testid='team-leader-idle-reset-modal' className='space-y-14px'>
        {!isLeaderSupported ? (
          <div data-testid='team-leader-idle-reset-unsupported-alert'>
            <Alert type='warning' showIcon content={t('team.leaderIdleReset.unsupportedNotice')} />
          </div>
        ) : (
          <Alert type='info' showIcon content={t('team.leaderIdleReset.modalHint')} />
        )}

        {loadError ? (
          <div data-testid='team-leader-idle-reset-load-error'>
            <Alert type='error' showIcon content={loadError} />
          </div>
        ) : null}

        {saveError ? (
          <div data-testid='team-leader-idle-reset-save-error'>
            <Alert type='error' showIcon content={saveError} />
          </div>
        ) : null}

        <Spin loading={loading} className='block w-full'>
          <div className='space-y-12px'>
            <div className='text-13px font-500 text-t-primary'>{t('team.leaderIdleReset.modeLabel')}</div>
            <Radio.Group
              direction='vertical'
              value={mode}
              disabled={controlsDisabled}
              onChange={(val) => {
                setMode(val as PolicyMode);
                setSaveError(null);
              }}
              className='w-full space-y-8px'
            >
              <Radio value='inherit' data-testid='team-leader-idle-reset-mode-inherit'>
                <div className='flex flex-col gap-2px'>
                  <div className='flex flex-wrap items-center gap-6px'>
                    <span className='text-13px font-500 text-t-primary'>{t('team.leaderIdleReset.modeInherit')}</span>
                    {globalPolicy ? (
                      <Tag
                        size='small'
                        color={globalPolicy.enabled ? 'arcoblue' : 'gray'}
                        data-testid='team-leader-idle-reset-global-summary'
                      >
                        {globalPolicy.enabled
                          ? t('team.leaderIdleReset.globalEnabledSummary', { hours: globalPolicy.idle_hours })
                          : t('team.leaderIdleReset.globalDisabledSummary')}
                      </Tag>
                    ) : null}
                  </div>
                  <span className='text-12px text-t-secondary'>{t('team.leaderIdleReset.modeInheritDesc')}</span>
                </div>
              </Radio>

              <Radio value='disabled' data-testid='team-leader-idle-reset-mode-disabled'>
                <div className='flex flex-col gap-2px'>
                  <span className='text-13px font-500 text-t-primary'>{t('team.leaderIdleReset.modeDisabled')}</span>
                  <span className='text-12px text-t-secondary'>{t('team.leaderIdleReset.modeDisabledDesc')}</span>
                </div>
              </Radio>

              <Radio value='custom' data-testid='team-leader-idle-reset-mode-custom'>
                <div className='flex flex-col gap-2px'>
                  <span className='text-13px font-500 text-t-primary'>{t('team.leaderIdleReset.modeCustom')}</span>
                  <span className='text-12px text-t-secondary'>{t('team.leaderIdleReset.modeCustomDesc')}</span>
                </div>
              </Radio>
            </Radio.Group>

            {mode === 'custom' ? (
              <div
                data-testid='team-leader-idle-reset-custom-fields'
                className='ms-22px space-y-12px rounded-8px border border-solid border-[color:var(--border-base)] bg-2 p-12px'
              >
                <div className='flex items-center justify-between gap-12px'>
                  <div className='flex flex-col gap-2px'>
                    <span className='text-13px font-500 text-t-primary'>{t('team.leaderIdleReset.idleHours')}</span>
                    <span className='text-12px text-t-secondary'>{t('team.leaderIdleReset.idleHoursHint')}</span>
                  </div>
                  <InputNumber
                    value={customIdleHours}
                    onChange={handleHoursChange}
                    onBlur={handleHoursBlur}
                    min={MIN_LEADER_IDLE_RESET_HOURS}
                    max={MAX_LEADER_IDLE_RESET_HOURS}
                    step={1}
                    precision={0}
                    disabled={controlsDisabled}
                    style={{ width: 120 }}
                    suffix={t('team.leaderIdleReset.hoursSuffix')}
                    data-testid='team-leader-idle-reset-hours-input'
                    aria-label={t('team.leaderIdleReset.idleHours')}
                  />
                </div>

                <div className='flex items-center justify-between gap-12px'>
                  <div className='flex flex-col gap-2px'>
                    <span className='text-13px font-500 text-t-primary'>
                      {t('team.leaderIdleReset.requireNoActiveTasks')}
                    </span>
                    <span className='text-12px text-t-secondary'>
                      {t('team.leaderIdleReset.requireNoActiveTasksDesc')}
                    </span>
                  </div>
                  <Switch
                    checked={customRequireNoActiveTasks}
                    disabled={controlsDisabled}
                    onChange={(checked) => {
                      setCustomRequireNoActiveTasks(checked);
                      setSaveError(null);
                    }}
                    data-testid='team-leader-idle-reset-tasks-switch'
                    aria-label={t('team.leaderIdleReset.requireNoActiveTasks')}
                  />
                </div>
              </div>
            ) : null}
          </div>
        </Spin>
      </div>
    </Modal>
  );
};

export default TeamLeaderIdleResetModal;
