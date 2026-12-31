import React from 'react';
import { act, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { BackendHttpError } from '@/common/adapter/httpBridge';

const usePresetAssistantInfoMock = vi.fn();
const acpChatMock = vi.fn(() => <div data-testid='mock-acp-chat' />);
const aionrsChatMock = vi.fn(() => <div data-testid='mock-aionrs-chat' />);

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: Record<string, unknown>) => {
      const raw = (options?.defaultValue as string | undefined) ?? key;
      if (!options) return raw;
      return raw.replace(/\{\{(\w+)\}\}/g, (_match, name: string) =>
        options[name] !== undefined ? String(options[name]) : `{{${name}}}`
      );
    },
  }),
}));

vi.mock('@/renderer/hooks/agent/usePresetAssistantInfo', () => ({
  usePresetAssistantInfo: (...args: unknown[]) => usePresetAssistantInfoMock(...args),
}));

vi.mock('@/renderer/pages/conversation/platforms/acp/AcpChat', () => ({
  __esModule: true,
  default: (props: unknown) => acpChatMock(props),
}));

vi.mock('@/renderer/pages/conversation/platforms/aionrs/AionrsChat', () => ({
  __esModule: true,
  default: (props: unknown) => aionrsChatMock(props),
}));

vi.mock('@/renderer/pages/conversation/platforms/legacy/LegacyReadOnlyConversation', () => ({
  __esModule: true,
  default: () => <div data-testid='mock-legacy-conversation' />,
}));

const switchTabMock = vi.fn();
const teamTabsState = { activeSlotId: 'slot-a', switchTab: switchTabMock };
vi.mock('@/renderer/pages/team/hooks/TeamTabsContext', () => ({
  useTeamTabs: () => teamTabsState,
}));

import TeamChatView from '@/renderer/pages/team/components/TeamChatView';
import { ipcBridge } from '@/common';

describe('TeamChatView', () => {
  beforeEach(() => {
    usePresetAssistantInfoMock.mockReset();
    acpChatMock.mockClear();
    aionrsChatMock.mockClear();
    switchTabMock.mockClear();
    teamTabsState.activeSlotId = 'slot-a';
  });

  it('prefers preset assistant backend over legacy conversation extra backend', async () => {
    usePresetAssistantInfoMock.mockReturnValue({
      info: {
        name: 'Planner Assistant',
        logo: '📋',
        isEmoji: true,
        backend: 'codex',
      },
    });

    render(
      <TeamChatView
        conversation={{
          id: 'conv-1',
          type: 'acp',
          name: 'Team - Planner',
          created_at: Date.now(),
          updated_at: Date.now(),
          extra: {
            backend: 'claude',
            workspace: '/tmp',
          },
        }}
      />
    );

    expect(await screen.findByTestId('mock-acp-chat')).toBeInTheDocument();
    expect(acpChatMock).toHaveBeenCalled();
    expect(acpChatMock.mock.calls[0]?.[0]).toEqual(
      expect.objectContaining({
        backend: 'codex',
      })
    );
  });

  it('prefers preset assistant name over legacy conversation extra agent_name', async () => {
    usePresetAssistantInfoMock.mockReturnValue({
      info: {
        name: 'Planner Assistant',
        logo: '📋',
        isEmoji: true,
        backend: 'codex',
      },
    });

    render(
      <TeamChatView
        conversation={{
          id: 'conv-1',
          type: 'acp',
          name: 'Team - Planner',
          created_at: Date.now(),
          updated_at: Date.now(),
          extra: {
            agent_name: 'Legacy Runtime Name',
            backend: 'claude',
            workspace: '/tmp',
          },
        }}
      />
    );

    expect(await screen.findByTestId('mock-acp-chat')).toBeInTheDocument();
    expect(acpChatMock).toHaveBeenCalled();
    expect(acpChatMock.mock.calls[0]?.[0]).toEqual(
      expect.objectContaining({
        agent_name: 'Planner Assistant',
      })
    );
  });

  it('does not inject a Team orchestration clear command into the agent slash catalog', async () => {
    usePresetAssistantInfoMock.mockReturnValue({ info: null });

    render(
      <TeamChatView
        team_id='team-1'
        slot_id='worker-1'
        conversation={{
          id: 'conv-1',
          type: 'acp',
          name: 'Team member',
          created_at: Date.now(),
          updated_at: Date.now(),
          extra: { workspace: '/tmp' },
        }}
      />
    );

    expect(await screen.findByTestId('mock-acp-chat')).toBeInTheDocument();
    expect(acpChatMock.mock.calls[0]?.[0]).not.toHaveProperty('extraSlashCommands');
  });

  it('passes loaded skills and MCP snapshot to ACP team chat', async () => {
    usePresetAssistantInfoMock.mockReturnValue({ info: null });
    const mcpStatuses = [{ id: 'office', name: 'office', status: 'loaded' as const }];

    render(
      <TeamChatView
        conversation={{
          id: 'conv-1',
          type: 'acp',
          name: 'Team - Planner',
          created_at: Date.now(),
          updated_at: Date.now(),
          extra: {
            workspace: '/tmp',
            skills: ['excel'],
            mcp_servers: ['office'],
            mcp_statuses: mcpStatuses,
          },
        }}
      />
    );

    expect(await screen.findByTestId('mock-acp-chat')).toBeInTheDocument();
    expect(acpChatMock.mock.calls[0]?.[0]).toEqual(
      expect.objectContaining({
        loadedSkills: ['excel'],
        loadedMcpServers: ['office'],
        loadedMcpStatuses: mcpStatuses,
      })
    );
  });

  it('passes loaded skills and MCP snapshot to AionRS team chat', async () => {
    usePresetAssistantInfoMock.mockReturnValue({ info: null });
    const mcpStatuses = [{ id: 'office', name: 'office', status: 'loaded' as const }];

    render(
      <TeamChatView
        conversation={{
          id: 'conv-1',
          type: 'aionrs',
          name: 'Team - AionRS',
          created_at: Date.now(),
          updated_at: Date.now(),
          extra: {
            workspace: '/tmp',
            skills: ['excel'],
            mcp_servers: ['office'],
            mcp_statuses: mcpStatuses,
          },
          model: {
            id: 'provider-1',
            name: 'Provider',
            type: 'openai',
            api_key: '',
            api_base_url: '',
            use_model: 'model-1',
          },
        }}
      />
    );

    expect(await screen.findByTestId('mock-aionrs-chat')).toBeInTheDocument();
    expect(aionrsChatMock.mock.calls[0]?.[0]).toEqual(
      expect.objectContaining({
        loadedSkills: ['excel'],
        loadedMcpServers: ['office'],
        loadedMcpStatuses: mcpStatuses,
      })
    );
  });

  it.each([
    ['runtime_starting', 'Waiting for this assistant to start…', true],
    ['runtime_failed', 'This assistant failed to start.', false],
    ['removing', 'Removing this assistant…', false],
  ] as const)('maps %s to authoritative team runtime status', async (blockedReason, statusText, canSendMessage) => {
    usePresetAssistantInfoMock.mockReturnValue({ info: null });

    render(
      <TeamChatView
        team_id='team-1'
        slot_id='worker-1'
        conversation={{
          id: 'conv-1',
          type: 'acp',
          name: 'Team member',
          created_at: Date.now(),
          updated_at: Date.now(),
          extra: { workspace: '/tmp' },
        }}
        teamRunView={{
          activeRun: undefined,
          childTurnsBySlot: {},
          slotWorkBySlot: {
            'worker-1': {
              slot_id: 'worker-1',
              role: 'teammate',
              state: 'blocked',
              queued_foreground_count: 1,
              queued_background_count: 2,
              active_turn_id: null,
              active_turn_started_at_ms: null,
              active_turn_elapsed_ms: null,
              active_turn_slow: null,
              active_turn_slow_threshold_ms: null,
              blocked_reason: blockedReason,
              team_run_id: null,
            },
          },
        }}
      />
    );

    expect(await screen.findByTestId('mock-acp-chat')).toBeInTheDocument();
    expect(acpChatMock.mock.calls[0]?.[0]).toEqual(
      expect.objectContaining({
        teamRuntime: expect.objectContaining({
          statusText,
          queuedCount: 3,
          runtimeGate: expect.objectContaining({ canSendMessage, isProcessing: false }),
        }),
      })
    );
  });

  it('keeps sending open for a stale session_stopped slot', async () => {
    usePresetAssistantInfoMock.mockReturnValue({ info: null });

    render(
      <TeamChatView
        team_id='team-1'
        slot_id='worker-1'
        conversation={{
          id: 'conv-1',
          type: 'acp',
          name: 'Team member',
          created_at: Date.now(),
          updated_at: Date.now(),
          extra: { workspace: '/tmp' },
        }}
        teamRunView={{
          activeRun: undefined,
          childTurnsBySlot: {},
          slotWorkBySlot: {
            'worker-1': {
              slot_id: 'worker-1',
              role: 'teammate',
              state: 'blocked',
              queued_foreground_count: 1,
              queued_background_count: 2,
              active_turn_id: null,
              active_turn_started_at_ms: null,
              active_turn_elapsed_ms: null,
              active_turn_slow: null,
              active_turn_slow_threshold_ms: null,
              blocked_reason: 'session_stopped',
              team_run_id: null,
            },
          },
          sessionStopped: false,
        }}
      />
    );

    expect(await screen.findByTestId('mock-acp-chat')).toBeInTheDocument();
    expect(acpChatMock.mock.calls[0]?.[0]).toEqual(
      expect.objectContaining({
        teamRuntime: expect.objectContaining({
          statusText: 'The team session has stopped.',
          runtimeGate: expect.objectContaining({ canSendMessage: true, isProcessing: false }),
        }),
      })
    );
  });

  it('surfaces the stopped prompt and keeps sending open when sessionStopped flag is set', async () => {
    usePresetAssistantInfoMock.mockReturnValue({ info: null });

    render(
      <TeamChatView
        team_id='team-1'
        slot_id='worker-1'
        conversation={{
          id: 'conv-1',
          type: 'acp',
          name: 'Team member',
          created_at: Date.now(),
          updated_at: Date.now(),
          extra: { workspace: '/tmp' },
        }}
        teamRunView={{
          activeRun: undefined,
          childTurnsBySlot: {},
          slotWorkBySlot: {},
          sessionStopped: true,
        }}
      />
    );

    expect(await screen.findByTestId('mock-acp-chat')).toBeInTheDocument();
    expect(acpChatMock.mock.calls[0]?.[0]).toEqual(
      expect.objectContaining({
        teamRuntime: expect.objectContaining({
          statusText: 'The team session has stopped.',
          loading: false,
          runtimeGate: expect.objectContaining({ canSendMessage: true, isProcessing: false }),
        }),
      })
    );
  });

  it('exposes interrupt-and-send only while a teammate has an active turn', async () => {
    usePresetAssistantInfoMock.mockReturnValue({ info: null });
    const interruptSpy = vi.spyOn(ipcBridge.team.interruptAgent, 'invoke').mockResolvedValue({
      outcome: 'interrupted',
      interrupted_turn_id: 'turn-1',
      message_id: 'message-1',
      target: {
        slot_id: 'worker-1',
        role: 'teammate',
        state: 'queued',
        queued_foreground_count: 1,
        queued_background_count: 0,
        active_turn_id: null,
        active_turn_started_at_ms: null,
        active_turn_elapsed_ms: null,
        active_turn_slow: null,
        active_turn_slow_threshold_ms: null,
        blocked_reason: null,
        team_run_id: 'run-1',
      },
    });
    render(
      <TeamChatView
        team_id='team-1'
        slot_id='worker-1'
        conversation={{
          id: 'conv-1',
          type: 'acp',
          name: 'Team member',
          created_at: Date.now(),
          updated_at: Date.now(),
          extra: { workspace: '/tmp' },
        }}
        teamRunView={{
          activeRun: undefined,
          childTurnsBySlot: {},
          slotWorkBySlot: {
            'worker-1': {
              slot_id: 'worker-1',
              role: 'teammate',
              state: 'running',
              queued_foreground_count: 0,
              queued_background_count: 0,
              active_turn_id: 'turn-1',
              active_turn_started_at_ms: Date.now(),
              active_turn_elapsed_ms: 1,
              active_turn_slow: false,
              active_turn_slow_threshold_ms: 60_000,
              blocked_reason: null,
              team_run_id: 'run-1',
            },
          },
          sessionStopped: false,
        }}
      />
    );

    expect(await screen.findByTestId('mock-acp-chat')).toBeInTheDocument();
    expect(acpChatMock.mock.calls[0]?.[0]).toEqual(
      expect.objectContaining({
        teamRuntime: expect.objectContaining({ onInterruptSend: expect.any(Function) }),
      })
    );
    const props = acpChatMock.mock.calls[0]?.[0] as {
      teamRuntime: { onInterruptSend: (payload: { input: string; files: [] }) => Promise<void> };
    };
    await props.teamRuntime.onInterruptSend({ input: 'Use the correction', files: [] });
    expect(interruptSpy).toHaveBeenCalledWith({
      team_id: 'team-1',
      slot_id: 'worker-1',
      input: 'Use the correction',
      files: [],
      reason: 'leader_intervention',
      queued_policy: 'retain',
    });
  });

  it('marks teamRuntime.isActive true when slot matches activeSlotId and wires onFocus to switchTab', async () => {
    usePresetAssistantInfoMock.mockReturnValue({ info: { name: 'A', logo: '📋', isEmoji: true, backend: 'claude' } });
    teamTabsState.activeSlotId = 'slot-a';
    render(
      <TeamChatView
        team_id='team-1'
        slot_id='slot-a'
        conversation={{
          id: 'conv-a',
          type: 'acp',
          name: 'Team - A',
          created_at: Date.now(),
          updated_at: Date.now(),
          extra: { workspace: '/tmp' },
        }}
      />
    );
    await screen.findByTestId('mock-acp-chat');
    const props = acpChatMock.mock.calls[0]?.[0] as { teamRuntime?: { isActive?: boolean; onFocus?: () => void } };
    expect(props.teamRuntime?.isActive).toBe(true);
    props.teamRuntime?.onFocus?.();
    expect(switchTabMock).toHaveBeenCalledWith('slot-a');
  });

  it('marks teamRuntime.isActive false when slot does not match activeSlotId', async () => {
    usePresetAssistantInfoMock.mockReturnValue({ info: { name: 'B', logo: '📋', isEmoji: true, backend: 'claude' } });
    teamTabsState.activeSlotId = 'slot-a';
    render(
      <TeamChatView
        team_id='team-1'
        slot_id='slot-b'
        conversation={{
          id: 'conv-b',
          type: 'acp',
          name: 'Team - B',
          created_at: Date.now(),
          updated_at: Date.now(),
          extra: { workspace: '/tmp' },
        }}
      />
    );
    await screen.findByTestId('mock-acp-chat');
    const props = acpChatMock.mock.calls[0]?.[0] as { teamRuntime?: { isActive?: boolean } };
    expect(props.teamRuntime?.isActive).toBe(false);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('forwards contextResetEpoch, lastAutoIdleResetAtMs, and teamSnapshotSeq to AcpChat', async () => {
    usePresetAssistantInfoMock.mockReturnValue({ info: null });

    render(
      <TeamChatView
        team_id='team-1'
        slot_id='lead-slot'
        contextResetEpoch={2}
        lastAutoIdleResetAtMs={1_760_000_100_000}
        teamSnapshotSeq={5}
        conversation={{
          id: 'conv-lead',
          type: 'antigravity',
          name: 'Team - Leader',
          created_at: Date.now(),
          updated_at: Date.now(),
          extra: { workspace: '/tmp' },
        }}
      />
    );

    expect(await screen.findByTestId('mock-acp-chat')).toBeInTheDocument();
    expect(acpChatMock.mock.calls[0]?.[0]).toEqual(
      expect.objectContaining({
        contextResetEpoch: 2,
        lastAutoIdleResetAtMs: 1_760_000_100_000,
        teamSnapshotSeq: 5,
      })
    );
  });

  it('ticks live elapsed duration for tool_running and quiet phases and disables stop during stopping (046)', async () => {
    vi.useFakeTimers();
    const fixedNow = new Date(2026, 11, 27, 14, 20, 0).getTime();
    const autoStopAt = new Date(2026, 11, 27, 14, 30, 0).getTime();
    vi.setSystemTime(fixedNow);
    usePresetAssistantInfoMock.mockReturnValue({ info: null });

    const baseConversation = {
      id: 'conv-worker',
      type: 'antigravity' as const,
      name: 'Team - Worker',
      created_at: fixedNow,
      updated_at: fixedNow,
      extra: { workspace: '/tmp' },
    };

    const { rerender } = render(
      <TeamChatView
        team_id='team-1'
        slot_id='worker-1'
        conversation={baseConversation}
        teamRunView={{
          activeRun: undefined,
          childTurnsBySlot: {},
          slotWorkBySlot: {
            'worker-1': {
              slot_id: 'worker-1',
              role: 'teammate',
              state: 'running',
              queued_foreground_count: 1,
              queued_background_count: 0,
              active_turn_id: 'turn-1',
              active_turn_started_at_ms: fixedNow - 120_000,
              active_turn_elapsed_ms: null,
              active_turn_slow: null,
              active_turn_slow_threshold_ms: null,
              blocked_reason: null,
              team_run_id: null,
              active_turn_activity: {
                phase: 'tool_running',
                tool_name: 'run_command',
                tool_count: 1,
                since_ms: fixedNow - 65_000,
              },
            },
          },
          sessionStopped: false,
        }}
      />
    );

    await act(async () => {
      await Promise.resolve();
    });
    const firstProps = acpChatMock.mock.calls.at(-1)?.[0] as {
      teamRuntime: { statusText?: string; stopDisabled?: boolean; loading: boolean; statusTone?: string };
    };
    expect(firstProps.teamRuntime.loading).toBe(true);
    expect(firstProps.teamRuntime.stopDisabled).toBe(false);
    expect(firstProps.teamRuntime.statusTone).toBe('default');
    expect(firstProps.teamRuntime.statusText).toContain('run_command');
    expect(firstProps.teamRuntime.statusText).toContain('1m 5s');
    expect(firstProps.teamRuntime.statusText).toContain('1 queued');

    act(() => {
      vi.advanceTimersByTime(3_000);
    });
    const tickedProps = acpChatMock.mock.calls.at(-1)?.[0] as {
      teamRuntime: { statusText?: string };
    };
    expect(tickedProps.teamRuntime.statusText).toContain('1m 8s');

    // Switch to quiet phase with auto_stop_at_ms
    rerender(
      <TeamChatView
        team_id='team-1'
        slot_id='worker-1'
        conversation={baseConversation}
        teamRunView={{
          activeRun: undefined,
          childTurnsBySlot: {},
          slotWorkBySlot: {
            'worker-1': {
              slot_id: 'worker-1',
              role: 'teammate',
              state: 'running',
              queued_foreground_count: 0,
              queued_background_count: 0,
              active_turn_id: 'turn-1',
              active_turn_started_at_ms: fixedNow - 300_000,
              active_turn_elapsed_ms: null,
              active_turn_slow: null,
              active_turn_slow_threshold_ms: null,
              blocked_reason: null,
              team_run_id: null,
              active_turn_activity: {
                phase: 'quiet',
                tool_count: 0,
                since_ms: fixedNow - 180_000,
                auto_stop_at_ms: autoStopAt,
              },
            },
          },
          sessionStopped: false,
        }}
      />
    );
    const quietProps = acpChatMock.mock.calls.at(-1)?.[0] as {
      teamRuntime: { statusText?: string; stopDisabled?: boolean; statusTone?: string };
    };
    expect(quietProps.teamRuntime.statusTone).toBe('warning');
    expect(quietProps.teamRuntime.stopDisabled).toBe(false);
    expect(quietProps.teamRuntime.statusText).toContain('3m 3s');
    expect(quietProps.teamRuntime.statusText).toContain('14:30');

    // Switch to stopping phase: stopDisabled=true and onInterruptSend suppressed
    rerender(
      <TeamChatView
        team_id='team-1'
        slot_id='worker-1'
        conversation={baseConversation}
        teamRunView={{
          activeRun: undefined,
          childTurnsBySlot: {},
          slotWorkBySlot: {
            'worker-1': {
              slot_id: 'worker-1',
              role: 'teammate',
              state: 'running',
              queued_foreground_count: 0,
              queued_background_count: 0,
              active_turn_id: 'turn-1',
              active_turn_started_at_ms: fixedNow - 300_000,
              active_turn_elapsed_ms: null,
              active_turn_slow: null,
              active_turn_slow_threshold_ms: null,
              blocked_reason: null,
              team_run_id: null,
              active_turn_activity: {
                phase: 'stopping',
                tool_count: 0,
                since_ms: fixedNow,
              },
            },
          },
          sessionStopped: false,
        }}
      />
    );
    const stoppingProps = acpChatMock.mock.calls.at(-1)?.[0] as {
      teamRuntime: { statusText?: string; stopDisabled?: boolean; loading: boolean; onInterruptSend?: unknown };
    };
    expect(stoppingProps.teamRuntime.loading).toBe(true);
    expect(stoppingProps.teamRuntime.stopDisabled).toBe(true);
    expect(stoppingProps.teamRuntime.onInterruptSend).toBeUndefined();
    expect(stoppingProps.teamRuntime.statusText).toBe('Stopping…');
  });

  it('distinguishes completed (silent), user_cancelled (neutral), and turn_stalled (warning) terminal states', async () => {
    usePresetAssistantInfoMock.mockReturnValue({ info: null });
    const conv = {
      id: 'conv-worker',
      type: 'antigravity' as const,
      name: 'Team - Worker',
      created_at: 1,
      updated_at: 1,
      extra: { workspace: '/tmp' },
    };

    const { rerender } = render(
      <TeamChatView
        team_id='team-1'
        slot_id='worker-1'
        conversation={conv}
        teamRunView={{
          activeRun: undefined,
          childTurnsBySlot: {},
          slotWorkBySlot: {
            'worker-1': {
              slot_id: 'worker-1',
              role: 'teammate',
              state: 'idle',
              queued_foreground_count: 0,
              queued_background_count: 0,
              active_turn_id: null,
              active_turn_started_at_ms: null,
              active_turn_elapsed_ms: null,
              active_turn_slow: null,
              active_turn_slow_threshold_ms: null,
              blocked_reason: null,
              team_run_id: null,
              last_turn_end: { turn_id: 't1', cause: 'completed', at_ms: 100 },
            },
          },
          sessionStopped: false,
        }}
      />
    );
    await screen.findByTestId('mock-acp-chat');
    const completedCall = acpChatMock.mock.calls.at(-1)?.[0] as { teamRuntime?: { statusText?: string } } | undefined;
    expect(completedCall?.teamRuntime?.statusText).toBeUndefined();

    rerender(
      <TeamChatView
        team_id='team-1'
        slot_id='worker-1'
        conversation={conv}
        teamRunView={{
          activeRun: undefined,
          childTurnsBySlot: {},
          slotWorkBySlot: {
            'worker-1': {
              slot_id: 'worker-1',
              role: 'teammate',
              state: 'paused',
              queued_foreground_count: 0,
              queued_background_count: 0,
              active_turn_id: null,
              active_turn_started_at_ms: null,
              active_turn_elapsed_ms: null,
              active_turn_slow: null,
              active_turn_slow_threshold_ms: null,
              blocked_reason: null,
              team_run_id: null,
              last_turn_end: { turn_id: 't2', cause: 'user_cancelled', at_ms: 200 },
            },
          },
          sessionStopped: false,
        }}
      />
    );
    const cancelledCall = acpChatMock.mock.calls.at(-1)?.[0] as
      | { teamRuntime?: { statusText?: string; statusTone?: string; loading: boolean } }
      | undefined;
    expect(cancelledCall?.teamRuntime?.loading).toBe(false);
    expect(cancelledCall?.teamRuntime?.statusTone).toBe('default');
    expect(cancelledCall?.teamRuntime?.statusText).toBe('Turn stopped.');

    rerender(
      <TeamChatView
        team_id='team-1'
        slot_id='worker-1'
        awaitingContextReset
        conversation={conv}
        teamRunView={{
          activeRun: undefined,
          childTurnsBySlot: {},
          slotWorkBySlot: {
            'worker-1': {
              slot_id: 'worker-1',
              role: 'teammate',
              state: 'queued',
              queued_foreground_count: 0,
              queued_background_count: 1,
              active_turn_id: null,
              active_turn_started_at_ms: null,
              active_turn_elapsed_ms: null,
              active_turn_slow: null,
              active_turn_slow_threshold_ms: null,
              blocked_reason: null,
              team_run_id: null,
              last_turn_end: { turn_id: 't3', cause: 'turn_stalled', at_ms: 300, reset_deferred: 'queued' },
            },
          },
          sessionStopped: false,
        }}
      />
    );
    const stalledCall = acpChatMock.mock.calls.at(-1)?.[0] as
      | { teamRuntime?: { statusText?: string; statusTone?: string; loading: boolean } }
      | undefined;
    expect(stalledCall?.teamRuntime?.statusTone).toBe('warning');
    expect(stalledCall?.teamRuntime?.statusText).toContain('auto-stopped');
    expect(stalledCall?.teamRuntime?.statusText).toContain('delivered');
    expect(stalledCall?.teamRuntime?.statusText).toContain('queued work');

    // Once the successor turn starts, status leaves the stalled warning.
    rerender(
      <TeamChatView
        team_id='team-1'
        slot_id='worker-1'
        awaitingContextReset
        conversation={conv}
        teamRunView={{
          activeRun: undefined,
          childTurnsBySlot: {},
          slotWorkBySlot: {
            'worker-1': {
              slot_id: 'worker-1',
              role: 'teammate',
              state: 'running',
              queued_foreground_count: 0,
              queued_background_count: 1,
              active_turn_id: 't4',
              active_turn_started_at_ms: 400,
              active_turn_elapsed_ms: null,
              active_turn_slow: null,
              active_turn_slow_threshold_ms: null,
              blocked_reason: null,
              team_run_id: null,
              last_turn_end: { turn_id: 't3', cause: 'turn_stalled', at_ms: 300, reset_deferred: 'queued' },
            },
          },
          sessionStopped: false,
        }}
      />
    );
    const resumedCall = acpChatMock.mock.calls.at(-1)?.[0] as
      | { teamRuntime?: { statusText?: string; statusTone?: string; loading: boolean } }
      | undefined;
    expect(resumedCall?.teamRuntime?.loading).toBe(true);
    expect(resumedCall?.teamRuntime?.statusTone).toBe('default');
    expect(resumedCall?.teamRuntime?.statusText).toBe('Processing… 1 queued');
  });

  it('invokes ipcBridge.conversation.stop when activeRun is absent, degrades once only for the same turn, and never cancels replacement turns or superseded snapshots', async () => {
    usePresetAssistantInfoMock.mockReturnValue({ info: null });
    const convStopSpy = vi.spyOn(ipcBridge.conversation.stop, 'invoke').mockResolvedValue({ runtime: {} } as never);
    const stale400 = new BackendHttpError({
      method: 'POST',
      path: '/api/teams/team-1/runs/run-stale/agents/worker-1/pause',
      status: 400,
      body: { code: 'BAD_REQUEST', error: 'team run run-stale is not active' },
    });
    const pauseSpy = vi.spyOn(ipcBridge.team.pauseSlotWork, 'invoke').mockRejectedValue(stale400);
    const onTeamSlotPaused = vi.fn();
    const onRunStateStale = vi.fn<() => Promise<'applied' | 'superseded' | 'failed'>>(async () => 'applied');
    const conv = {
      id: 'conv-worker',
      type: 'antigravity' as const,
      name: 'Team - Worker',
      created_at: 1,
      updated_at: 1,
      extra: { workspace: '/tmp' },
    };

    const staleRun = {
      team_id: 'team-1',
      team_run_id: 'run-stale',
      source: 'user_message' as const,
      has_user_intervention: false,
      target_slot_id: 'worker-1',
      target_role: 'teammate' as const,
      status: 'running' as const,
      queued_intent_count: 0,
      starting_batch_count: 0,
      running_batch_count: 1,
      active_enqueue_lease_count: 0,
      slot_work: [],
    };
    const staleSlotWork = {
      slot_id: 'worker-1',
      role: 'teammate' as const,
      state: 'running' as const,
      queued_foreground_count: 0,
      queued_background_count: 0,
      active_turn_id: 'turn-stale',
      active_turn_started_at_ms: 1_000,
      active_turn_elapsed_ms: null,
      active_turn_slow: null,
      active_turn_slow_threshold_ms: null,
      blocked_reason: null,
      team_run_id: 'run-stale',
    };

    try {
      // Case 1: no activeRun, has active_turn_id
      const { rerender } = render(
        <TeamChatView
          team_id='team-1'
          slot_id='worker-1'
          conversation={conv}
          onTeamSlotPaused={onTeamSlotPaused}
          onRunStateStale={onRunStateStale}
          teamRunView={{
            activeRun: undefined,
            childTurnsBySlot: {},
            slotWorkBySlot: {
              'worker-1': {
                ...staleSlotWork,
                active_turn_id: 'turn-bg',
                team_run_id: null,
              },
            },
            sessionStopped: false,
          }}
        />
      );
      await screen.findByTestId('mock-acp-chat');
      const props1 = acpChatMock.mock.calls.at(-1)?.[0] as { teamRuntime: { onStop?: () => Promise<void> } };
      await props1.teamRuntime.onStop?.();
      expect(convStopSpy).toHaveBeenCalledWith({ conversation_id: 'conv-worker', turn_id: 'turn-bg' });
      expect(onTeamSlotPaused).toHaveBeenCalledWith({
        slotId: 'worker-1',
        turnId: 'turn-bg',
        teamRunId: null,
      });

      // Case 2: activeRun is stale -> pauseSlotWork returns 400 -> reconcile applied with SAME turn_id -> degrade once
      convStopSpy.mockClear();
      pauseSpy.mockClear();
      onTeamSlotPaused.mockClear();
      const sameTurnPostReconcileView = {
        activeRun: undefined,
        childTurnsBySlot: {},
        slotWorkBySlot: {
          'worker-1': {
            ...staleSlotWork,
            active_turn_id: 'turn-stale',
            team_run_id: null,
          },
        },
        sessionStopped: false,
      };
      rerender(
        <TeamChatView
          team_id='team-1'
          slot_id='worker-1'
          conversation={conv}
          onTeamSlotPaused={onTeamSlotPaused}
          onRunStateStale={onRunStateStale}
          getLatestRunView={() => sameTurnPostReconcileView}
          teamRunView={{
            activeRun: staleRun,
            childTurnsBySlot: {},
            slotWorkBySlot: { 'worker-1': staleSlotWork },
            sessionStopped: false,
          }}
        />
      );
      const props2 = acpChatMock.mock.calls.at(-1)?.[0] as { teamRuntime: { onStop?: () => Promise<void> } };
      await props2.teamRuntime.onStop?.();
      expect(pauseSpy).toHaveBeenCalledOnce();
      expect(convStopSpy).toHaveBeenCalledWith({ conversation_id: 'conv-worker', turn_id: 'turn-stale' });
      expect(onTeamSlotPaused).toHaveBeenCalledWith({
        slotId: 'worker-1',
        turnId: 'turn-stale',
        teamRunId: null,
      });

      // Case 3: reconciled snapshot moved to a replacement turn B -> zero conversation.stop calls
      convStopSpy.mockClear();
      pauseSpy.mockClear();
      onTeamSlotPaused.mockClear();
      const replacementTurnPostReconcileView = {
        activeRun: undefined,
        childTurnsBySlot: {},
        slotWorkBySlot: {
          'worker-1': {
            ...staleSlotWork,
            active_turn_id: 'turn-next',
            active_turn_started_at_ms: 2_000,
            team_run_id: null,
          },
        },
        sessionStopped: false,
      };
      rerender(
        <TeamChatView
          team_id='team-1'
          slot_id='worker-1'
          conversation={conv}
          onTeamSlotPaused={onTeamSlotPaused}
          onRunStateStale={onRunStateStale}
          getLatestRunView={() => replacementTurnPostReconcileView}
          teamRunView={{
            activeRun: staleRun,
            childTurnsBySlot: {},
            slotWorkBySlot: { 'worker-1': staleSlotWork },
            sessionStopped: false,
          }}
        />
      );
      const props3 = acpChatMock.mock.calls.at(-1)?.[0] as { teamRuntime: { onStop?: () => Promise<void> } };
      await props3.teamRuntime.onStop?.();
      expect(pauseSpy).toHaveBeenCalledOnce();
      expect(convStopSpy).not.toHaveBeenCalled();
      expect(onTeamSlotPaused).not.toHaveBeenCalled();

      // Case 4: reconcile returns superseded -> zero conversation.stop calls
      convStopSpy.mockClear();
      pauseSpy.mockClear();
      onRunStateStale.mockResolvedValueOnce('superseded');
      rerender(
        <TeamChatView
          team_id='team-1'
          slot_id='worker-1'
          conversation={conv}
          onTeamSlotPaused={onTeamSlotPaused}
          onRunStateStale={onRunStateStale}
          getLatestRunView={() => sameTurnPostReconcileView}
          teamRunView={{
            activeRun: staleRun,
            childTurnsBySlot: {},
            slotWorkBySlot: { 'worker-1': staleSlotWork },
            sessionStopped: false,
          }}
        />
      );
      const props4 = acpChatMock.mock.calls.at(-1)?.[0] as { teamRuntime: { onStop?: () => Promise<void> } };
      await props4.teamRuntime.onStop?.();
      expect(pauseSpy).toHaveBeenCalledOnce();
      expect(convStopSpy).not.toHaveBeenCalled();
      expect(onTeamSlotPaused).not.toHaveBeenCalled();

      // Case 5: reconciled snapshot shows a replacement activeRun -> zero conversation.stop calls
      convStopSpy.mockClear();
      pauseSpy.mockClear();
      const replacementRunPostReconcileView = {
        activeRun: { ...staleRun, team_run_id: 'run-replacement' },
        childTurnsBySlot: {},
        slotWorkBySlot: {
          'worker-1': {
            ...staleSlotWork,
            active_turn_id: 'turn-stale',
            team_run_id: 'run-replacement',
          },
        },
        sessionStopped: false,
      };
      rerender(
        <TeamChatView
          team_id='team-1'
          slot_id='worker-1'
          conversation={conv}
          onTeamSlotPaused={onTeamSlotPaused}
          onRunStateStale={onRunStateStale}
          getLatestRunView={() => replacementRunPostReconcileView}
          teamRunView={{
            activeRun: staleRun,
            childTurnsBySlot: {},
            slotWorkBySlot: { 'worker-1': staleSlotWork },
            sessionStopped: false,
          }}
        />
      );
      const props5 = acpChatMock.mock.calls.at(-1)?.[0] as { teamRuntime: { onStop?: () => Promise<void> } };
      await props5.teamRuntime.onStop?.();
      expect(pauseSpy).toHaveBeenCalledOnce();
      expect(convStopSpy).not.toHaveBeenCalled();
      expect(onTeamSlotPaused).not.toHaveBeenCalled();
    } finally {
      convStopSpy.mockRestore();
      pauseSpy.mockRestore();
    }
  });

  it('displays prominent warning backlog copy with live wait-minute ticking for leader and preserves stop flow', async () => {
    vi.useFakeTimers();
    const fixedNow = new Date(2026, 11, 31, 12, 30, 0).getTime();
    vi.setSystemTime(fixedNow);
    usePresetAssistantInfoMock.mockReturnValue({ info: null });

    const leadConversation = {
      id: 'conv-lead',
      type: 'antigravity' as const,
      name: 'Team - Lead',
      created_at: fixedNow,
      updated_at: fixedNow,
      extra: { workspace: '/tmp' },
    };

    const backlogSlotWork = {
      slot_id: 'lead-1',
      role: 'lead' as const,
      state: 'running' as const,
      queued_foreground_count: 2,
      queued_background_count: 0,
      active_turn_id: 'turn-lead-1',
      active_turn_started_at_ms: fixedNow - 300_000,
      active_turn_elapsed_ms: null,
      active_turn_slow: null,
      active_turn_slow_threshold_ms: null,
      blocked_reason: null,
      team_run_id: null,
      active_turn_activity: {
        phase: 'tool_running' as const,
        tool_name: 'run_command',
        tool_count: 1,
        since_ms: fixedNow - 240_000,
      },
      active_turn_backlog: {
        oldest_queued_at_ms: fixedNow - 180_000,
        count: 2,
      },
    };

    const { rerender } = render(
      <TeamChatView
        team_id='team-1'
        slot_id='lead-1'
        isLeader
        conversation={leadConversation}
        teamRunView={{
          activeRun: undefined,
          childTurnsBySlot: {},
          slotWorkBySlot: { 'lead-1': backlogSlotWork },
          sessionStopped: false,
        }}
      />
    );

    await act(async () => {
      await Promise.resolve();
    });

    const initialProps = acpChatMock.mock.calls.at(-1)?.[0] as {
      teamRuntime: {
        loading: boolean;
        stopDisabled?: boolean;
        statusTone?: string;
        statusText?: string;
        startedAtMs: number | null;
        onStop?: () => Promise<void>;
      };
    };
    expect(initialProps.teamRuntime.loading).toBe(true);
    expect(initialProps.teamRuntime.stopDisabled).toBe(false);
    expect(initialProps.teamRuntime.statusTone).toBe('warning');
    expect(initialProps.teamRuntime.startedAtMs).toBeNull();
    expect(initialProps.teamRuntime.statusText).toContain('2 message(s)');
    expect(initialProps.teamRuntime.statusText).toContain('3 min');
    expect(initialProps.teamRuntime.statusText).toContain('Stop');
    expect(typeof initialProps.teamRuntime.onStop).toBe('function');

    // Live timer advances wait minutes from 3 min -> 4 min
    act(() => {
      vi.advanceTimersByTime(60_000);
    });
    const tickedProps = acpChatMock.mock.calls.at(-1)?.[0] as {
      teamRuntime: { statusText?: string; statusTone?: string };
    };
    expect(tickedProps.teamRuntime.statusTone).toBe('warning');
    expect(tickedProps.teamRuntime.statusText).toContain('4 min');

    // Legacy payload without active_turn_backlog keeps original tool_running display with default tone
    rerender(
      <TeamChatView
        team_id='team-1'
        slot_id='lead-1'
        isLeader
        conversation={leadConversation}
        teamRunView={{
          activeRun: undefined,
          childTurnsBySlot: {},
          slotWorkBySlot: {
            'lead-1': {
              ...backlogSlotWork,
              active_turn_backlog: undefined,
            },
          },
          sessionStopped: false,
        }}
      />
    );
    const legacyProps = acpChatMock.mock.calls.at(-1)?.[0] as {
      teamRuntime: { statusText?: string; statusTone?: string };
    };
    expect(legacyProps.teamRuntime.statusTone).toBe('default');
    expect(legacyProps.teamRuntime.statusText).toContain('run_command');
  });
});
