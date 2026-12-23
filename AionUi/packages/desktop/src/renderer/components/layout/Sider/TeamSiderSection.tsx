/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { CheckOne, Link, EditOne, FolderClose, Peoples, Plus, Pushpin, Right } from '@icon-park/react';
import { Button, Input, Message, Modal, Spin, Tooltip } from '@arco-design/web-react';
import classNames from 'classnames';
import React, { useCallback, useEffect, useMemo, useState } from 'react';
import { useCopyDeepLink } from '@renderer/hooks/system/useCopyDeepLink';
import { useTranslation } from 'react-i18next';
import { useNavigate } from 'react-router-dom';
import { useSWRConfig } from 'swr';
import { iconColors } from '@renderer/styles/colors';
import { cleanupSiderTooltips } from '@renderer/utils/ui/siderTooltip';
import { blurActiveElement } from '@renderer/utils/ui/focus';
import { useTeamList } from '@renderer/pages/team/hooks/useTeamList';
import { useSiderTeamBadges } from '@renderer/pages/team/hooks/useSiderTeamBadges';
import { useTeamCompletionUnread } from '@renderer/pages/team/hooks/useTeamCompletionStore';
import { useCrossTeamInbox } from '@renderer/pages/team/hooks/useCrossTeamInboxStore';
import { getCrossTeamCountsForTeam, hasActiveCrossTeamAlert } from '@/common/utils/crossTeamInboxCore';
import type { CrossTeamTeamCounts } from '@/common/types/team/crossTeamInbox';
import type { TeamCompletionOutcome } from '@renderer/pages/team/utils/teamCompletionCore';
import TeamCreateModal from '@renderer/pages/team/components/TeamCreateModal';
import { ipcBridge } from '@/common';
import SiderItem from './SiderItem';
import type { SiderMenuItem } from './SiderItem';
import { useSiderTeamRunning } from './useSiderTeamRunning';

const TEAM_PINNED_KEY = 'team-pinned-ids';

const COMPLETION_DOT_CLASSES: Record<TeamCompletionOutcome, string> = {
  completed: 'h-8px w-8px rounded-full bg-#2C7FFF shadow-[0_0_0_2px_rgba(44,127,255,0.18)]',
  failed: 'h-8px w-8px rounded-2px rotate-45 bg-danger-6 [box-shadow:0_0_0_2px_rgba(var(--danger-6),0.22)]',
  cancelled: 'h-8px w-8px box-border rounded-full border-2px border-solid border-warning-6 bg-1',
};

type SiderTooltipProps = React.ComponentProps<typeof Tooltip>;

interface TeamSiderSectionProps {
  collapsed: boolean;
  pathname: string;
  siderTooltipProps: Partial<SiderTooltipProps>;
  onSessionClick?: () => void;
}

const TeamSiderSection: React.FC<TeamSiderSectionProps> = ({
  collapsed,
  pathname,
  siderTooltipProps,
  onSessionClick,
}) => {
  const { t } = useTranslation();
  const copyDeepLink = useCopyDeepLink();
  const navigate = useNavigate();
  const { teams, mutate: refreshTeams } = useTeamList();
  const teamBadgeCounts = useSiderTeamBadges(teams);
  const isTeamRunning = useSiderTeamRunning(teams);
  const { unreadByTeam, markTeamViewed, markAllViewed } = useTeamCompletionUnread();
  const { snapshot: crossTeamSnapshot, stale: crossTeamStale, refresh: refreshCrossTeamInbox } = useCrossTeamInbox();
  const { mutate: globalMutate } = useSWRConfig();

  const getCompletionLabel = useCallback(
    (outcome: TeamCompletionOutcome): string => {
      if (outcome === 'failed') return t('team.sider.unreadFailed');
      if (outcome === 'cancelled') return t('team.sider.unreadCancelled');
      return t('team.sider.unreadCompleted');
    },
    [t]
  );

  const getCrossTeamLabel = useCallback(
    (counts: CrossTeamTeamCounts, stale: boolean): string =>
      stale
        ? t('team.crossTeam.siderTooltipStale', {
            unread: counts.unread,
            pending: counts.pending,
            failed: counts.failed,
          })
        : t('team.crossTeam.siderTooltip', {
            unread: counts.unread,
            pending: counts.pending,
            failed: counts.failed,
          }),
    [t]
  );

  const unreadCount = useMemo(
    () => teams.filter((team) => !isTeamRunning(team.id) && Boolean(unreadByTeam[team.id])).length,
    [isTeamRunning, teams, unreadByTeam]
  );

  const [createTeamVisible, setCreateTeamVisible] = useState(false);
  const [expanded, setExpanded] = useState<boolean>(() => localStorage.getItem('team-section-expanded') === 'true');
  useEffect(() => {
    localStorage.setItem('team-section-expanded', String(expanded));
  }, [expanded]);

  const [pinnedIds, setPinnedIds] = useState<string[]>(() => {
    try {
      return JSON.parse(localStorage.getItem(TEAM_PINNED_KEY) ?? '[]') as string[];
    } catch {
      return [];
    }
  });

  const togglePin = useCallback((id: string) => {
    setPinnedIds((prev) => {
      const next = prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id];
      localStorage.setItem(TEAM_PINNED_KEY, JSON.stringify(next));
      return next;
    });
  }, []);

  const [renameVisible, setRenameVisible] = useState(false);
  const [renameId, setRenameId] = useState<string | null>(null);
  const [renameName, setRenameName] = useState('');
  const [renameLoading, setRenameLoading] = useState(false);

  const handleRenameConfirm = useCallback(async () => {
    if (!renameId || !renameName.trim()) return;
    setRenameLoading(true);
    try {
      await ipcBridge.team.renameTeam.invoke({ id: renameId, name: renameName.trim() });
      await refreshTeams();
      await globalMutate(`team/${renameId}`);
      Message.success(t('team.sider.renameSuccess'));
      setRenameVisible(false);
      setRenameId(null);
      setRenameName('');
    } catch (err) {
      console.error('Failed to rename team:', err);
      Message.error(t('team.sider.rename'));
    } finally {
      setRenameLoading(false);
    }
  }, [globalMutate, refreshTeams, renameId, renameName, t]);

  const sortedTeams = useMemo(() => {
    const pinned = teams.filter((team) => pinnedIds.includes(team.id));
    const unpinned = teams.filter((team) => !pinnedIds.includes(team.id));
    return [...pinned, ...unpinned];
  }, [teams, pinnedIds]);

  const handleTeamClick = useCallback(
    (team_id: string) => {
      cleanupSiderTooltips();
      blurActiveElement();
      markTeamViewed(team_id);
      Promise.resolve(navigate(`/team/${team_id}`)).catch(console.error);
      if (onSessionClick) onSessionClick();
    },
    [markTeamViewed, navigate, onSessionClick]
  );

  // Archive-first: teams are archived (not hard-deleted) from the sider. The
  // backend team list excludes archived rows, so the refresh drops it here;
  // the archive page in Settings picks it up for restore or permanent delete.
  const handleArchiveTeam = useCallback(
    async (team_id: string) => {
      try {
        await ipcBridge.sidebar.archive.invoke({ item_type: 'team', item_id: team_id });
        markTeamViewed(team_id);
        await refreshTeams();
        Message.success(t('team.sider.archiveSuccess'));
        if (window.location.hash.includes(`/team/${team_id}`)) {
          window.location.hash = '#/';
        }
      } catch (err) {
        console.error('Failed to archive team:', err);
        Message.error(t('team.sider.archiveFailed'));
      }
    },
    [markTeamViewed, refreshTeams, t]
  );

  return (
    <>
      {collapsed ? (
        sortedTeams.length > 0 && (
          <div className='shrink-0 flex flex-col gap-2px'>
            {sortedTeams.map((team) => {
              const isActive = pathname.startsWith(`/team/${team.id}`);
              const isRunning = isTeamRunning(team.id);
              const completionUnread = !isRunning ? unreadByTeam[team.id] : undefined;
              const completionLabel = completionUnread ? getCompletionLabel(completionUnread.outcome) : undefined;
              const crossTeamCounts = getCrossTeamCountsForTeam(crossTeamSnapshot, team.id);
              const hasCrossTeamAlert = hasActiveCrossTeamAlert(crossTeamCounts);
              const crossTeamLabel = hasCrossTeamAlert ? getCrossTeamLabel(crossTeamCounts, crossTeamStale) : undefined;
              const collapsedCrossTeamCount =
                crossTeamCounts.unread > 0
                  ? crossTeamCounts.unread
                  : crossTeamCounts.failed > 0
                    ? crossTeamCounts.failed
                    : crossTeamCounts.pending;
              const tooltipContent = [team.name, completionLabel, crossTeamLabel].filter(Boolean).join(' · ');
              return (
                <Tooltip key={team.id} {...siderTooltipProps} content={tooltipContent} position='right'>
                  <div
                    data-testid={`collapsed-team-item-${team.id}`}
                    className={classNames(
                      'relative w-full h-40px flex items-center justify-center cursor-pointer transition-colors rd-8px',
                      isActive ? '!bg-active' : 'hover:bg-fill-3 active:bg-fill-4'
                    )}
                    onClick={() => handleTeamClick(team.id)}
                  >
                    {isRunning ? (
                      <span
                        data-testid={`collapsed-team-spinner-${team.id}`}
                        className='flex items-center justify-center'
                      >
                        <Spin size={16} />
                      </span>
                    ) : (
                      <Peoples
                        data-testid={`collapsed-team-icon-${team.id}`}
                        data-icon-fill={iconColors.primary}
                        theme='outline'
                        size='16'
                        fill={iconColors.primary}
                        style={{ lineHeight: 0 }}
                      />
                    )}
                    {hasCrossTeamAlert && (
                      <span
                        data-testid={`collapsed-team-cross-team-${team.id}`}
                        data-unread={String(crossTeamCounts.unread)}
                        data-pending={String(crossTeamCounts.pending)}
                        data-failed={String(crossTeamCounts.failed)}
                        data-stale={String(crossTeamStale)}
                        aria-label={crossTeamLabel}
                        title={crossTeamLabel}
                        className={classNames(
                          'absolute top-3px start-3px min-w-16px h-16px px-3px rounded-full text-9px font-bold flex items-center justify-center leading-none pointer-events-none',
                          crossTeamCounts.failed > 0 && crossTeamCounts.unread === 0
                            ? 'bg-danger-6 text-white ring-1 ring-white/80'
                            : crossTeamCounts.unread > 0
                              ? 'bg-primary-6 text-white'
                              : 'bg-warning-6 text-white'
                        )}
                        style={{ lineHeight: 1 }}
                      >
                        {crossTeamCounts.unread === 0 && crossTeamCounts.failed > 0 ? '!' : ''}
                        {collapsedCrossTeamCount > 99 ? '99+' : collapsedCrossTeamCount}
                        {crossTeamCounts.unread > 0 && crossTeamCounts.failed > 0 && (
                          <span
                            data-testid={`collapsed-team-cross-team-failed-dot-${team.id}`}
                            className='absolute -bottom-2px -end-2px h-6px w-6px rounded-full bg-danger-6 ring-1 ring-white'
                          />
                        )}
                      </span>
                    )}
                    {(teamBadgeCounts.get(team.id) ?? 0) > 0 && (
                      <span
                        className='absolute top-4px end-4px w-18px h-18px rounded-full text-10px font-bold flex items-center justify-center leading-none bg-danger-6 text-white'
                        style={{ lineHeight: 1 }}
                      >
                        {(teamBadgeCounts.get(team.id) ?? 0) > 99 ? '99+' : teamBadgeCounts.get(team.id)}
                      </span>
                    )}
                    {completionUnread && (
                      <span
                        data-testid={`collapsed-team-unread-${team.id}`}
                        data-outcome={completionUnread.outcome}
                        aria-label={completionLabel}
                        title={completionLabel}
                        className={classNames(
                          'absolute bottom-4px start-4px pointer-events-none',
                          COMPLETION_DOT_CLASSES[completionUnread.outcome]
                        )}
                      />
                    )}
                  </div>
                </Tooltip>
              );
            })}
          </div>
        )
      ) : (
        <div className='shrink-0 flex flex-col gap-2px'>
          <div
            className='group/label sider-section-label flex items-center px-12px h-28px select-none sticky top-0 z-10 mt-8px cursor-pointer'
            data-testid='team-section-toggle'
            onClick={() => setExpanded((v) => !v)}
          >
            <span className='text-14px text-t-tertiary sider-section-title group-hover/label:text-t-primary transition-colors font-[500] leading-none'>
              {t('team.sider.title')}
            </span>
            {crossTeamStale && (
              <Tooltip content={t('team.crossTeam.siderStaleTooltip')} position='top'>
                <Button
                  size='mini'
                  type='text'
                  data-testid='team-section-cross-team-stale'
                  aria-label={t('team.crossTeam.siderStaleTooltip')}
                  className='!ms-4px !h-16px !px-4px !min-w-0 !rounded-full !text-10px !font-semibold !leading-none !bg-[rgba(var(--warning-6),0.16)] !text-warning-6 shrink-0'
                  onClick={(e) => {
                    e.stopPropagation();
                    void refreshCrossTeamInbox();
                  }}
                >
                  {t('team.crossTeam.staleTag')}
                </Button>
              </Tooltip>
            )}
            <span className='ms-2px flex items-center justify-center opacity-0 group-hover/label:opacity-100 transition-opacity text-t-tertiary shrink-0'>
              <Right
                theme='outline'
                size={12}
                className={classNames('transition-transform duration-150', { 'rotate-90': expanded })}
              />
            </span>
            <div className='ms-auto -me-4px flex items-center gap-2px shrink-0'>
              {unreadCount > 0 && (
                <Tooltip content={t('team.sider.markAllViewed')} position='top'>
                  <Button
                    type='text'
                    size='mini'
                    shape='square'
                    aria-label={t('team.sider.markAllViewed')}
                    title={t('team.sider.markAllViewed')}
                    data-testid='team-mark-all-viewed-btn'
                    className='size-20px rd-4px flex items-center justify-center hover:bg-fill-4 transition-all shrink-0 cursor-pointer text-t-secondary hover:text-t-primary'
                    onClick={(e) => {
                      e.stopPropagation();
                      markAllViewed();
                    }}
                  >
                    <CheckOne
                      theme='outline'
                      size='13'
                      fill='currentColor'
                      className='block leading-none'
                      style={{ lineHeight: 0 }}
                    />
                  </Button>
                </Tooltip>
              )}
              {/* [E2E SYNC] data-testid="team-create-btn" 是 E2E 测试的入口 selector，不得删除或重命名。
                  如需修改，必须同步更新 tests/e2e/cases/teams/team-create.e2e.ts。 */}
              <Tooltip content={t('team.sider.createTeam')} position='top'>
                <div
                  data-testid='team-create-btn'
                  className='size-20px rd-4px flex items-center justify-center hover:bg-fill-4 transition-all shrink-0 cursor-pointer text-t-secondary hover:text-t-primary'
                  onClick={(e) => {
                    e.stopPropagation();
                    setCreateTeamVisible(true);
                  }}
                >
                  <Plus
                    theme='outline'
                    size='14'
                    fill='currentColor'
                    className='block leading-none'
                    style={{ lineHeight: 0 }}
                  />
                </div>
              </Tooltip>
            </div>
          </div>
          {expanded &&
            sortedTeams.length > 0 &&
            sortedTeams.map((team) => {
              const isPinned = pinnedIds.includes(team.id);
              const menuItems: SiderMenuItem[] = [
                {
                  key: 'pin',
                  icon: <Pushpin theme='outline' size='14' />,
                  label: isPinned ? t('team.sider.unpin') : t('team.sider.pin'),
                },
                {
                  key: 'copyDeepLink',
                  icon: <Link theme='outline' size='14' />,
                  label: t('common.copyDeepLink'),
                },
                {
                  key: 'rename',
                  icon: <EditOne theme='outline' size='14' />,
                  label: t('team.sider.rename'),
                },
                {
                  key: 'archive',
                  icon: <FolderClose theme='outline' size='14' />,
                  label: t('team.sider.archive'),
                },
              ];
              const teamBadge = teamBadgeCounts.get(team.id) ?? 0;
              const isRunning = isTeamRunning(team.id);
              const completionUnread = !isRunning ? unreadByTeam[team.id] : undefined;
              const completionLabel = completionUnread ? getCompletionLabel(completionUnread.outcome) : undefined;
              const crossTeamCounts = getCrossTeamCountsForTeam(crossTeamSnapshot, team.id);
              const hasCrossTeamAlert = hasActiveCrossTeamAlert(crossTeamCounts);
              const crossTeamLabel = hasCrossTeamAlert ? getCrossTeamLabel(crossTeamCounts, crossTeamStale) : undefined;
              return (
                <SiderItem
                  key={team.id}
                  leadingStatus={
                    completionUnread ? (
                      <span
                        data-testid={`team-unread-indicator-${team.id}`}
                        data-outcome={completionUnread.outcome}
                        aria-label={completionLabel}
                        title={completionLabel}
                        className={COMPLETION_DOT_CLASSES[completionUnread.outcome]}
                      />
                    ) : null
                  }
                  icon={
                    isRunning ? (
                      <span data-testid={`team-spinner-${team.id}`} className='flex items-center justify-center'>
                        <Spin size={16} />
                      </span>
                    ) : (
                      <Peoples
                        data-testid={`team-icon-${team.id}`}
                        theme='outline'
                        size='16'
                        fill='currentColor'
                        style={{ lineHeight: 0 }}
                      />
                    )
                  }
                  name={team.name}
                  selected={pathname.startsWith(`/team/${team.id}`)}
                  pinned={isPinned && !isRunning}
                  trailingBadge={
                    hasCrossTeamAlert || teamBadge > 0 ? (
                      <>
                        {hasCrossTeamAlert && (
                          <span
                            data-testid={`team-cross-team-badge-${team.id}`}
                            data-unread={String(crossTeamCounts.unread)}
                            data-pending={String(crossTeamCounts.pending)}
                            data-failed={String(crossTeamCounts.failed)}
                            data-stale={String(crossTeamStale)}
                            aria-label={crossTeamLabel}
                            title={crossTeamLabel}
                            className='inline-flex items-center gap-3px'
                          >
                            {crossTeamCounts.unread > 0 && (
                              <span
                                data-testid={`team-cross-team-unread-${team.id}`}
                                className='min-w-16px h-16px px-4px rounded-full text-10px font-bold flex items-center justify-center leading-none bg-primary-6 text-white'
                                style={{ lineHeight: 1 }}
                              >
                                {crossTeamCounts.unread > 99 ? '99+' : crossTeamCounts.unread}
                              </span>
                            )}
                            {crossTeamCounts.pending > 0 && (
                              <span
                                data-testid={`team-cross-team-pending-${team.id}`}
                                className='min-w-16px h-16px px-4px rounded-full text-10px font-bold flex items-center justify-center leading-none bg-[rgba(var(--warning-6),0.2)] text-warning-6'
                                style={{ lineHeight: 1 }}
                              >
                                {crossTeamCounts.pending > 99 ? '99+' : crossTeamCounts.pending}
                              </span>
                            )}
                            {crossTeamCounts.failed > 0 && (
                              <span
                                data-testid={`team-cross-team-failed-${team.id}`}
                                className='min-w-16px h-16px px-4px rounded-full text-10px font-bold flex items-center justify-center leading-none bg-[rgba(var(--danger-6),0.14)] text-danger-6 border border-solid border-[rgba(var(--danger-6),0.4)]'
                                style={{ lineHeight: 1 }}
                              >
                                !{crossTeamCounts.failed > 99 ? '99+' : crossTeamCounts.failed}
                              </span>
                            )}
                          </span>
                        )}
                        {teamBadge > 0 && (
                          <span
                            className='w-18px h-18px rounded-full text-10px font-bold flex items-center justify-center leading-none bg-danger-6 text-white'
                            style={{ lineHeight: 1 }}
                          >
                            {teamBadge > 99 ? '99+' : teamBadge}
                          </span>
                        )}
                      </>
                    ) : undefined
                  }
                  menuItems={menuItems}
                  onMenuAction={(key) => {
                    if (key === 'pin') {
                      togglePin(team.id);
                    } else if (key === 'copyDeepLink') {
                      void copyDeepLink('team', team.id);
                    } else if (key === 'rename') {
                      setRenameId(team.id);
                      setRenameName(team.name);
                      setRenameVisible(true);
                    } else if (key === 'archive') {
                      void handleArchiveTeam(team.id);
                    }
                  }}
                  onClick={() => handleTeamClick(team.id)}
                />
              );
            })}
        </div>
      )}
      <TeamCreateModal
        visible={createTeamVisible}
        onClose={() => setCreateTeamVisible(false)}
        onCreated={(team) => {
          void refreshTeams();
          Promise.resolve(navigate(`/team/${team.id}`)).catch(console.error);
        }}
      />
      <Modal
        title={t('team.sider.renameTitle')}
        visible={renameVisible}
        onOk={() => void handleRenameConfirm()}
        onCancel={() => {
          setRenameVisible(false);
          setRenameId(null);
          setRenameName('');
        }}
        okText={t('team.sider.renameOk')}
        cancelText={t('team.sider.renameCancel')}
        confirmLoading={renameLoading}
        okButtonProps={{ disabled: !renameName.trim() }}
        style={{ borderRadius: '12px' }}
        alignCenter
        getPopupContainer={() => document.body}
      >
        <Input
          autoFocus
          value={renameName}
          onChange={setRenameName}
          onPressEnter={() => void handleRenameConfirm()}
          placeholder={t('team.sider.renamePlaceholder')}
          allowClear
        />
      </Modal>
    </>
  );
};

export default TeamSiderSection;
