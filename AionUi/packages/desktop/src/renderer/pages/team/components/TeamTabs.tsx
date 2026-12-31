import { Tooltip } from '@arco-design/web-react';
import { DndContext, PointerSensor, closestCenter, useSensor, useSensors, type DragEndEvent } from '@dnd-kit/core';
import { SortableContext, horizontalListSortingStrategy, useSortable } from '@dnd-kit/sortable';
import { CSS } from '@dnd-kit/utilities';
import { CloseSmall, Drag, Edit, Plus } from '@icon-park/react';
import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { ITeamSlotWork, ITeamTurnActivity, ITeamTurnBacklog, TeammateStatus } from '@/common/types/team/teamTypes';
import { restrictToHorizontalAxis } from '@/renderer/utils/ui/dndModifiers';
import AgentStatusBadge from './AgentStatusBadge';
import TeamAgentIdentity from './TeamAgentIdentity';
import { getActiveTurnActivity, getActiveTurnBacklog, getTeamBacklogWaitMinutes } from './teamSendRuntime';
import { useTeamTabs } from '../hooks/TeamTabsContext';
import TeamAddMemberPopover from './memberPicker/TeamAddMemberPopover';
import { attachHorizontalWheelScroller, getHorizontalScrollOverflow } from '../utils/horizontalWheelScroll';

const TAB_OVERFLOW_THRESHOLD = 10;

type TeamTabViewProps = {
  slot_id: string;
  assistant_name: string;
  assistant_backend: string;
  icon?: string;
  conversation_id?: string;
  isActive: boolean;
  status: TeammateStatus;
  isLeader: boolean;
  isDeputy?: boolean;
  /** warmup 失败：头像加红环 + 感叹角标提示。 */
  warmupFailed?: boolean;
  /** Whether this teammate completed a module task and is awaiting a fresh context. */
  awaitingContextReset?: boolean;
  /** Whether this member triggered the gentle yellow compaction warning (>= 2 compactions). */
  compactionYellowWarning?: boolean;
  /** Cumulative auto-compaction count in the current context epoch. */
  compactionCount?: number;
  /** Lightweight active-turn activity phase (`tool_running` or `quiet`) surfaced as a small status dot. */
  turnActivity?: ITeamTurnActivity;
  /** Active leader turn message backlog surfaced as a prominent warning pill & count badge. */
  turnBacklog?: ITeamTurnBacklog;
  /** 成员身份色 CSS 值（胶囊底色 / 选中描边）。 */
  color: string;
  /** Number of pending permission confirmations for this agent */
  pendingCount?: number;
  /** A drag is in progress somewhere in the bar: freeze hover affordances so pills don't reflow mid-drag. */
  dragActive: boolean;
  onSwitch: (slot_id: string) => void;
  onRename?: (slot_id: string, new_name: string) => void;
  onRemove?: (slot_id: string) => void;
};

const TeamTabView: React.FC<TeamTabViewProps> = ({
  slot_id,
  assistant_name,
  assistant_backend,
  icon,
  conversation_id,
  isActive,
  status,
  isLeader,
  isDeputy = false,
  warmupFailed = false,
  awaitingContextReset = false,
  compactionYellowWarning = false,
  compactionCount = 0,
  turnActivity,
  turnBacklog,
  color,
  pendingCount = 0,
  dragActive,
  onSwitch,
  onRename,
  onRemove,
}) => {
  const { t } = useTranslation();
  const [editing, setEditing] = useState(false);
  const [editValue, setEditValue] = useState(assistant_name);
  const [hovered, setHovered] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);
  // Leader stays fixed at index 0 and never takes part in sorting.
  const { attributes, listeners, setNodeRef, setActivatorNodeRef, transform, transition, isDragging } = useSortable({
    id: slot_id,
    disabled: isLeader,
  });

  useEffect(() => {
    if (editing) {
      inputRef.current?.focus();
      inputRef.current?.select();
    }
  }, [editing]);

  const commitRename = useCallback(() => {
    const nextValue = inputRef.current?.value ?? editValue;
    const trimmed = nextValue.trim();
    setEditing(false);
    if (trimmed && trimmed !== assistant_name && onRename) {
      setEditValue(trimmed);
      onRename(slot_id, trimmed);
    } else {
      setEditValue(assistant_name);
    }
  }, [editValue, assistant_name, slot_id, onRename]);

  const handleKeyDown = useCallback(
    (e: React.KeyboardEvent) => {
      if (e.key === 'Enter') {
        commitRename();
      } else if (e.key === 'Escape') {
        setEditValue(assistant_name);
        setEditing(false);
      }
    },
    [commitRename, assistant_name]
  );

  const startEditing = useCallback(
    (e: React.MouseEvent) => {
      e.stopPropagation();
      setEditValue(assistant_name);
      setEditing(true);
    },
    [assistant_name]
  );

  // 胶囊底色恒定浅灰（hover / 选中都不改底色，避免压低彩色名字可读性）；
  // 选中态用一圈成员自己的身份色边框表示（与彩色名字呼应，明显但不脏）。身份色只落在名字与边框上。
  // 拖拽走 dnd-kit sortable：hover 时手柄内联出现在头像前（同改名/移除按钮的「hover 增宽」语言，
  // 不遮头像和状态点），拖动时兄弟胶囊实时让位（transform 平移），松手原位落地。
  // dragActive 期间冻结其他胶囊的 hover 增宽（拖动经过时布局不能跳）；正被拖动的胶囊则保持
  // 手柄和按钮可见，宽度全程恒定。
  const effectiveDeputy = !isLeader && isDeputy;
  const showDragHandle = !isLeader && !editing && ((hovered && !dragActive) || isDragging);
  const showHoverActions = !editing && ((hovered && !dragActive) || isDragging);
  const showBacklogAlertBadge = isLeader && Boolean(turnBacklog);
  const backlogTooltip =
    showBacklogAlertBadge && turnBacklog
      ? t('team.work.leadBacklog', {
          count: turnBacklog.count,
          minutes: getTeamBacklogWaitMinutes(turnBacklog.oldest_queued_at_ms),
          defaultValue:
            '{{count}} message(s) waiting in queue, longest wait {{minutes}} min (click Stop to release if needed)',
        })
      : undefined;
  const showQuietActivityDot = !showBacklogAlertBadge && turnActivity?.phase === 'quiet';
  const showToolRunningActivityDot =
    !showBacklogAlertBadge && !showQuietActivityDot && turnActivity?.phase === 'tool_running';
  const toolRunningTooltip = showToolRunningActivityDot
    ? turnActivity?.tool_name?.trim()
      ? t('team.work.tabToolRunningTooltip', {
          tool: turnActivity.tool_name.trim(),
          defaultValue: 'Waiting for {{tool}}',
        })
      : t('team.work.tabToolRunningGenericTooltip', {
          defaultValue: 'Waiting for a long-running tool',
        })
    : undefined;
  const quietActivityTooltip = showQuietActivityDot
    ? t('team.work.tabQuietTooltip', { defaultValue: 'No recent progress' })
    : undefined;
  const showAwaitingResetBadge =
    !showBacklogAlertBadge && !showQuietActivityDot && !showToolRunningActivityDot && !isLeader && awaitingContextReset;
  const showCompactionYellowBadge =
    !showBacklogAlertBadge &&
    !showQuietActivityDot &&
    !showToolRunningActivityDot &&
    !showAwaitingResetBadge &&
    compactionYellowWarning;
  const compactionYellowTooltipKey = isLeader
    ? 'team.contextGovernance.tabCompactionYellowTooltipLeader'
    : effectiveDeputy
      ? 'team.contextGovernance.tabCompactionYellowTooltipDeputy'
      : 'team.contextGovernance.tabCompactionYellowTooltip';
  const compactionYellowTooltip = showCompactionYellowBadge
    ? t(compactionYellowTooltipKey, { count: compactionCount })
    : undefined;
  return (
    <div
      ref={setNodeRef}
      data-testid={`team-tab-${slot_id}`}
      data-team-tab-role={isLeader ? 'leader' : 'teammate'}
      data-team-tab-duty={effectiveDeputy ? 'deputy' : undefined}
      data-active={isActive ? 'true' : 'false'}
      data-backlog-alert={showBacklogAlertBadge ? 'true' : undefined}
      className={`relative flex items-center gap-6px ps-6px pe-10px h-34px max-w-220px cursor-pointer rounded-999px border border-solid transition-colors duration-150 shrink-0 ${
        showBacklogAlertBadge ? 'bg-[rgba(var(--warning-6),0.12)]' : 'bg-[color:var(--bg-2)]'
      }`}
      style={{
        ['--mc' as string]: color,
        borderColor: showBacklogAlertBadge ? 'rgb(var(--warning-6))' : isActive ? color : 'transparent',
        transform: CSS.Transform.toString(transform),
        transition,
        opacity: isDragging ? 0.72 : undefined,
        zIndex: isDragging ? 1 : undefined,
      }}
      onMouseEnter={() => setHovered(true)}
      onMouseLeave={() => setHovered(false)}
      onClick={() => !editing && onSwitch(slot_id)}
      onDoubleClick={onRename ? startEditing : undefined}
    >
      {showDragHandle && (
        <span
          ref={setActivatorNodeRef}
          {...attributes}
          {...listeners}
          role='button'
          aria-label={t('team.reorderMember', { defaultValue: 'Drag to reorder member' })}
          data-testid={`team-tab-drag-${slot_id}`}
          className={`shrink-0 flex items-center justify-center w-14px h-20px text-[color:var(--text-tertiary)] hover:text-[color:var(--text-primary)] ${
            isDragging ? 'cursor-grabbing' : 'cursor-grab'
          }`}
          style={{ touchAction: 'none' }}
          onClick={(e) => e.stopPropagation()}
        >
          <Drag theme='outline' size='13' fill='currentColor' />
        </span>
      )}
      {editing ? (
        <input
          ref={inputRef}
          className='text-15px flex-1 min-w-0 bg-transparent border-none outline-none text-[color:var(--color-text-1)] p-0'
          value={editValue}
          onChange={(e) => setEditValue(e.target.value)}
          onBlur={commitRename}
          onKeyDown={handleKeyDown}
        />
      ) : (
        <div className='min-w-0 flex-1 flex items-center gap-4px'>
          {pendingCount > 0 && (
            <span
              className='shrink-0 text-14px leading-none animate-wiggle'
              title={`${pendingCount} pending permission request(s)`}
            >
              ‼️
            </span>
          )}
          <TeamAgentIdentity
            assistant_name={assistant_name}
            assistant_backend={assistant_backend}
            icon={icon}
            conversation_id={conversation_id}
            isLeader={isLeader}
            isDeputy={effectiveDeputy}
            className='min-w-0 flex-1 !gap-6px'
            logoClassName={`w-22px h-22px object-cover rounded-full ${warmupFailed ? 'grayscale' : ''}`}
            avatarClassName={`w-22px h-22px rounded-full flex items-center justify-center text-12px leading-none bg-fill-2 shrink-0 ${warmupFailed ? 'grayscale' : ''}`}
            nameClassName='text-13px font-600 whitespace-nowrap overflow-hidden text-ellipsis select-none'
            nameStyle={{ color }}
            nameTestId={`team-tab-name-${slot_id}`}
            avatarOverlay={
              warmupFailed ? (
                <span
                  data-testid={`team-tab-failed-${slot_id}`}
                  className='absolute -end-2px -bottom-2px w-12px h-12px rounded-full flex items-center justify-center text-9px font-700 text-white'
                  style={{ background: 'var(--danger)', border: '1.5px solid var(--bg-base)' }}
                >
                  !
                </span>
              ) : (
                <AgentStatusBadge status={status} testId={`team-tab-status-${slot_id}`} />
              )
            }
          />
          {showBacklogAlertBadge && turnBacklog ? (
            <Tooltip content={backlogTooltip}>
              <span
                data-testid={`team-tab-backlog-alert-${slot_id}`}
                data-backlog-count={String(turnBacklog.count)}
                aria-label={backlogTooltip}
                className='shrink-0 inline-flex items-center justify-center min-w-18px h-18px px-5px rounded-999px bg-warning text-white text-11px font-700 leading-none animate-pulse'
              >
                {turnBacklog.count}
              </span>
            </Tooltip>
          ) : showQuietActivityDot ? (
            <Tooltip content={quietActivityTooltip}>
              <span
                data-testid={`team-tab-activity-quiet-${slot_id}`}
                data-activity-phase='quiet'
                aria-label={quietActivityTooltip}
                className='shrink-0 inline-block w-8px h-8px rounded-full bg-warning animate-pulse'
              />
            </Tooltip>
          ) : showToolRunningActivityDot ? (
            <Tooltip content={toolRunningTooltip}>
              <span
                data-testid={`team-tab-activity-tool-${slot_id}`}
                data-activity-phase='tool_running'
                aria-label={toolRunningTooltip}
                className='shrink-0 inline-block w-8px h-8px rounded-full bg-info animate-pulse'
              />
            </Tooltip>
          ) : showAwaitingResetBadge ? (
            <Tooltip content={t('team.contextGovernance.tabAwaitingResetTooltip')}>
              <span
                data-testid={`team-tab-awaiting-reset-${slot_id}`}
                aria-label={t('team.contextGovernance.tabAwaitingResetTooltip')}
                className='shrink-0 inline-block w-8px h-8px rounded-full bg-info'
              />
            </Tooltip>
          ) : showCompactionYellowBadge ? (
            <Tooltip content={compactionYellowTooltip}>
              <span
                data-testid={`team-tab-compaction-yellow-${slot_id}`}
                aria-label={compactionYellowTooltip}
                className='shrink-0 inline-block w-8px h-8px rounded-full bg-warning'
              />
            </Tooltip>
          ) : null}
        </div>
      )}
      {/* hover 时胶囊变宽、露出操作按钮；失焦则收起（胶囊变窄，只剩头像+文字）。拖拽期间冻结，避免布局跳动。 */}
      {showHoverActions && onRename && (
        <span
          data-testid={`team-tab-edit-${slot_id}`}
          className='shrink-0 flex items-center justify-center w-20px h-20px rounded-6px text-[color:var(--text-secondary)] hover:bg-[color:var(--bg-3)] hover:text-[color:var(--text-primary)] transition-colors duration-150'
          onClick={startEditing}
        >
          <Edit theme='outline' size='13' fill='currentColor' />
        </span>
      )}
      {showHoverActions && !isLeader && onRemove && (
        <span
          data-testid={`team-tab-remove-${slot_id}`}
          className='shrink-0 flex items-center justify-center w-20px h-20px rounded-6px text-[color:var(--text-secondary)] hover:bg-[color:var(--bg-3)] hover:text-[color:var(--color-danger-6)] transition-colors duration-150'
          onClick={(e) => {
            e.stopPropagation();
            onRemove(slot_id);
          }}
        >
          <CloseSmall theme='outline' size='14' fill='currentColor' />
        </span>
      )}
    </div>
  );
};

type TeamTabsProps = {
  onTabClick?: (slot_id: string) => void;
  /** Pending permission confirmation counts per assistant slot ID */
  pendingCounts?: Map<string, number>;
  /** 团队 warmup 进行中：禁用改成员（添加/移除/重命名）——PRD 第 7 节要求。 */
  warmingUp?: boolean;
  /** warmup 失败的成员 slot：胶囊头像标红提示，引导用户移除/换模型自救。 */
  failedSlotIds?: Set<string>;
  /** Authoritative per-slot work state used for lightweight tool_running / quiet status dots. */
  slotWorkBySlot?: Record<string, ITeamSlotWork | undefined>;
};

/**
 * Tab bar for team mode showing assistant tabs with status badges.
 * Supports scroll overflow with fade indicators.
 */
const TeamTabs: React.FC<TeamTabsProps> = ({
  onTabClick,
  pendingCounts,
  warmingUp = false,
  failedSlotIds,
  slotWorkBySlot,
}) => {
  const { t } = useTranslation();
  const {
    assistants,
    activeSlotId,
    statusMap,
    switchTab,
    renameAssistant,
    removeAssistant,
    reorderAssistants,
    addAssistant,
    colorOf,
  } = useTeamTabs();
  // 胶囊操作（增/删/改名）只在「warmup 进行中」禁用。warmup 一旦结束——无论成功还是失败——
  // 就全部放开。后端对增删改成员本身有并发锁保证串行，前端不需要再叠一层忙碌禁用
  // （否则删完一个成员，后端重建剩余成员时又会把胶囊锁住，出现「删一个卡一下」的怪体验）。
  const memberOpsDisabled = warmingUp;
  const tabsContainerRef = useRef<HTMLDivElement>(null);
  const [showLeftFade, setShowLeftFade] = useState(false);
  const [showRightFade, setShowRightFade] = useState(false);
  // 拖拽进行中：冻结所有胶囊的 hover 增宽（改名/移除按钮），否则拖动经过时
  // 目标胶囊变宽→布局跳→hover 丢失→又变窄，形成闪烁循环。
  const [dragActive, setDragActive] = useState(false);
  const dragActiveRef = useRef(dragActive);
  dragActiveRef.current = dragActive;
  const hasAnyActiveBacklog = assistants.some((assistant) =>
    Boolean(getActiveTurnBacklog(slotWorkBySlot?.[assistant.slot_id]))
  );
  const [, setBacklogTick] = useState(0);
  useEffect(() => {
    if (!hasAnyActiveBacklog) return;
    const timer = setInterval(() => {
      setBacklogTick((tick) => tick + 1);
    }, 15_000);
    return () => clearInterval(timer);
  }, [hasAnyActiveBacklog]);
  const hasTabs = assistants.length > 0;
  const sensors = useSensors(useSensor(PointerSensor, { activationConstraint: { distance: 8 } }));
  // Only teammates are sortable; the leader pill is rendered outside the sortable id list.
  const sortableIds = useMemo(
    () => assistants.filter((assistant) => assistant.role !== 'leader').map((assistant) => assistant.slot_id),
    [assistants]
  );

  const updateTabOverflow = useCallback(() => {
    const container = tabsContainerRef.current;
    if (!container) return;
    const { canScrollLeft, canScrollRight } = getHorizontalScrollOverflow(container, TAB_OVERFLOW_THRESHOLD);
    setShowLeftFade(canScrollLeft);
    setShowRightFade(canScrollRight);
  }, []);

  useEffect(() => {
    const container = tabsContainerRef.current;
    if (!container) return;

    const detachWheel = attachHorizontalWheelScroller(container, {
      getScrollContainer: () => container,
      shouldIgnore: () => dragActiveRef.current,
      onScrolled: updateTabOverflow,
    });
    container.addEventListener('scroll', updateTabOverflow, { passive: true });
    window.addEventListener('resize', updateTabOverflow);
    const resizeObserver = new ResizeObserver(updateTabOverflow);
    resizeObserver.observe(container);
    updateTabOverflow();
    return () => {
      detachWheel();
      container.removeEventListener('scroll', updateTabOverflow);
      window.removeEventListener('resize', updateTabOverflow);
      resizeObserver.disconnect();
    };
  }, [hasTabs, updateTabOverflow]);

  useLayoutEffect(() => {
    const container = tabsContainerRef.current;
    updateTabOverflow();
    if (!container) return;
    const childObserver = new ResizeObserver(updateTabOverflow);
    for (const child of Array.from(container.children)) {
      childObserver.observe(child);
    }
    return () => {
      childObserver.disconnect();
    };
  }, [assistants, updateTabOverflow]);

  const handleDragStart = useCallback(() => setDragActive(true), []);

  const handleDragEnd = useCallback(
    ({ active, over }: DragEndEvent) => {
      setDragActive(false);
      if (!over || active.id === over.id) return;
      reorderAssistants(String(active.id), String(over.id));
    },
    [reorderAssistants]
  );

  const handleDragCancel = useCallback(() => setDragActive(false), []);

  if (assistants.length === 0) return null;

  return (
    <div
      data-testid='team-tab-bar'
      className='relative shrink-0 bg-1 border-t border-x border-b border-solid border-[color:var(--border-base)]'
    >
      <div className='relative flex items-stretch min-h-48px'>
        <div className='relative flex flex-1 min-w-0 items-stretch'>
          {/* 可横向滚动的成员胶囊列表 */}
          <div
            ref={tabsContainerRef}
            data-testid='team-tabs-scroll-container'
            className='flex items-center gap-6px flex-1 min-w-0 overflow-x-auto overflow-y-hidden py-8px ps-12px pe-16px [scrollbar-width:none]'
          >
            <DndContext
              sensors={sensors}
              collisionDetection={closestCenter}
              modifiers={[restrictToHorizontalAxis]}
              onDragStart={handleDragStart}
              onDragEnd={handleDragEnd}
              onDragCancel={handleDragCancel}
            >
              <SortableContext items={sortableIds} strategy={horizontalListSortingStrategy}>
                {assistants.map((assistant) => {
                  const statusInfo = statusMap.get(assistant.slot_id);
                  const compactionCount = Math.max(0, Math.trunc(assistant.compaction_count ?? 0));
                  const hasCompactionYellowWarning =
                    assistant.awaiting_context_reset !== true &&
                    (assistant.context_warning === 'yellow' || compactionCount >= 2);
                  const slotWork = slotWorkBySlot?.[assistant.slot_id];
                  const turnActivity = getActiveTurnActivity(slotWork);
                  const turnBacklog = getActiveTurnBacklog(slotWork);
                  return (
                    <TeamTabView
                      key={assistant.slot_id}
                      slot_id={assistant.slot_id}
                      assistant_name={assistant.assistant_name}
                      assistant_backend={assistant.assistant_backend}
                      icon={assistant.icon}
                      conversation_id={assistant.conversation_id}
                      isActive={assistant.slot_id === activeSlotId}
                      status={statusInfo?.status ?? assistant.status}
                      isLeader={assistant.role === 'leader'}
                      isDeputy={assistant.role !== 'leader' && assistant.deputy === true}
                      warmupFailed={failedSlotIds?.has(assistant.slot_id) ?? false}
                      awaitingContextReset={assistant.role !== 'leader' && assistant.awaiting_context_reset === true}
                      compactionYellowWarning={hasCompactionYellowWarning}
                      compactionCount={compactionCount}
                      turnActivity={turnActivity}
                      turnBacklog={turnBacklog}
                      color={colorOf(assistant.slot_id)}
                      pendingCount={pendingCounts?.get(assistant.slot_id) ?? 0}
                      dragActive={dragActive}
                      onSwitch={(slot_id) => {
                        switchTab(slot_id);
                        onTabClick?.(slot_id);
                      }}
                      onRename={
                        renameAssistant && !memberOpsDisabled
                          ? (sid, name) => void renameAssistant(sid, name)
                          : undefined
                      }
                      onRemove={removeAssistant && !memberOpsDisabled ? (sid) => void removeAssistant(sid) : undefined}
                    />
                  );
                })}
              </SortableContext>
            </DndContext>
          </div>
          {/* 两侧渐隐提示「还有更多」，锚定在滚动视口边缘，不越界盖住右侧固定的添加入口 */}
          {showLeftFade && (
            <div
              data-testid='team-tabs-fade-left'
              className='pointer-events-none absolute left-0 top-0 bottom-0 w-28px z-10'
              style={{ background: 'linear-gradient(90deg, var(--color-bg-1), transparent)' }}
            />
          )}
          {showRightFade && (
            <div
              data-testid='team-tabs-fade-right'
              className='pointer-events-none absolute right-0 top-0 bottom-0 w-28px z-10'
              style={{ background: 'linear-gradient(270deg, var(--color-bg-1), transparent)' }}
            />
          )}
        </div>
        {/* 固定在最右、不随列表滚动的「添加成员」；左侧一根分隔线与成员列表隔开，按钮本身无边框。 */}
        {addAssistant ? (
          <div className='flex items-center shrink-0 border-s border-solid border-[color:var(--border-base)] px-8px'>
            <TeamAddMemberPopover disabled={memberOpsDisabled}>
              <button
                type='button'
                disabled={memberOpsDisabled}
                data-testid='team-tab-add-member'
                // 禁用态：只把文字调浅，位置/尺寸/背景/边框都不变。
                // 原生 <button>:disabled 会叠加浏览器默认灰底 + 收缩高度，className 的 appearance/bg
                // 在禁用态下可能被 UA 样式盖过；这里用内联 style 强制关掉原生外观并锁定盒模型，保证两态一致。
                style={{
                  appearance: 'none',
                  WebkitAppearance: 'none',
                  background: 'transparent',
                  border: 'none',
                  height: 32,
                  lineHeight: 'normal',
                }}
                className={`flex items-center gap-6px px-10px rounded-8px text-13px font-500 whitespace-nowrap transition-colors duration-150 ${
                  memberOpsDisabled
                    ? 'text-[color:var(--text-disabled)] cursor-not-allowed'
                    : 'text-[color:var(--text-secondary)] hover:text-[color:var(--brand)] hover:bg-[color:var(--bg-2)] cursor-pointer'
                }`}
              >
                <Plus theme='outline' size='15' fill='currentColor' className='leading-none' />
                {t('team.addMember.title', { defaultValue: 'Add member' })}
              </button>
            </TeamAddMemberPopover>
          </div>
        ) : null}
      </div>
    </div>
  );
};

export default TeamTabs;
