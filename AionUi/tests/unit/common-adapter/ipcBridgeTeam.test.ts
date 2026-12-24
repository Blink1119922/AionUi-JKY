/**
 * @vitest-environment node
 */

import { beforeEach, describe, expect, it, vi } from 'vitest';

type HttpCall = {
  method: 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE';
  path: string;
  body?: unknown;
};

const httpBridgeMocks = vi.hoisted(() => {
  const calls: HttpCall[] = [];
  const provider =
    (method: HttpCall['method']) =>
    <Data, Params = undefined>(path: string | ((params: Params) => string), mapBody?: (params: Params) => unknown) => ({
      provider: vi.fn(),
      invoke: vi.fn(async (params?: Params) => {
        const resolvedPath = typeof path === 'function' ? path(params as Params) : path;
        calls.push({
          method,
          path: resolvedPath,
          body: mapBody && params !== undefined ? mapBody(params as Params) : undefined,
        });
        return {
          active_run: null,
          binding_state: 'backend_bound',
          new_backend_session_id: 'ses_mock_1',
          handoff_state: 'none',
          boot_generation: 1,
          state_version: 1,
        } as unknown as Data;
      }),
    });
  const emitter = () => ({ on: vi.fn(() => vi.fn()), emit: vi.fn() });

  return {
    calls,
    httpGet: provider('GET'),
    httpPost: provider('POST'),
    httpPut: provider('PUT'),
    httpPatch: provider('PATCH'),
    httpDelete: provider('DELETE'),
    httpRequest: vi.fn(),
    stubProvider: vi.fn((name: string, defaultValue: unknown) => ({
      provider: vi.fn(),
      invoke: vi.fn(async () => defaultValue),
    })),
    withResponseMap: vi.fn(
      (
        inner: { provider: unknown; invoke: (params?: unknown) => Promise<unknown> },
        map: (raw: unknown) => unknown
      ) => ({
        provider: inner.provider,
        invoke: vi.fn(async (params?: unknown) => map(await inner.invoke(params))),
      })
    ),
    wsEmitter: vi.fn(emitter),
    wsMappedEmitter: vi.fn(emitter),
    stubEmitter: vi.fn(emitter),
  };
});

vi.mock('@/common/adapter/httpBridge', () => httpBridgeMocks);

describe('ipcBridge team adapter', () => {
  beforeEach(() => {
    httpBridgeMocks.calls.length = 0;
  });

  it('getRunState calls GET /api/teams/{team_id}/run-state', async () => {
    const { team } = await import('@/common/adapter/ipcBridge');

    await team.getRunState.invoke({ team_id: 'team-1' });

    expect(httpBridgeMocks.calls).toContainEqual({
      method: 'GET',
      path: '/api/teams/team-1/run-state',
      body: undefined,
    });
  });

  it('updateAgentModel persists the observed model through the team agent route', async () => {
    const { team } = await import('@/common/adapter/ipcBridge');

    await team.updateAgentModel.invoke({ team_id: 'team-1', slot_id: 'worker-1', model_id: 'gpt-5.6-sol' });

    expect(httpBridgeMocks.calls).toContainEqual({
      method: 'PATCH',
      path: '/api/teams/team-1/agents/worker-1/model',
      body: { model_id: 'gpt-5.6-sol' },
    });
  });

  it('interruptAgent posts the durable replacement message to the member interrupt route', async () => {
    const { team } = await import('@/common/adapter/ipcBridge');

    await team.interruptAgent.invoke({
      team_id: 'team-1',
      slot_id: 'worker-1',
      input: 'Use the corrected requirement',
      files: [{ kind: 'local', path: '/tmp/spec.md' }],
      reason: 'leader_intervention',
    });

    expect(httpBridgeMocks.calls).toContainEqual({
      method: 'POST',
      path: '/api/teams/team-1/agents/worker-1/interrupt',
      body: {
        message: 'Use the corrected requirement',
        files: [{ kind: 'local', path: '/tmp/spec.md' }],
        reason: 'leader_intervention',
        queued_policy: 'retain',
      },
    });
  });

  it('team.create posts canonical agents payload', async () => {
    const { team } = await import('@/common/adapter/ipcBridge');

    await team.create.invoke({
      user_id: 'user-1',
      name: 'Alpha',
      workspace: '/tmp/ws',
      workspace_mode: 'shared',
      agents: [
        {
          role: 'leader',
          assistant_name: 'Lead',
          assistant_id: 'assistant-lead',
          model: 'claude-sonnet-4',
        },
      ],
    });

    expect(httpBridgeMocks.calls).toContainEqual({
      method: 'POST',
      path: '/api/teams',
      body: {
        name: 'Alpha',
        workspace: '/tmp/ws',
        agents: [
          {
            name: 'Lead',
            role: 'lead',
            model: 'claude-sonnet-4',
            assistant_id: 'assistant-lead',
          },
        ],
      },
    });
    expect(JSON.stringify(httpBridgeMocks.calls.at(-1)?.body)).not.toContain('assistants');
  });

  describe('context reset & handoff routes (Ticket 14)', () => {
    it('wires team member reset, leader self-reset, and handoff retry/skip with clean JSON bodies', async () => {
      const { team } = await import('@/common/adapter/ipcBridge');

      await team.resetAgentContext.invoke({
        team_id: 'team-1',
        slot_id: 'worker-1',
        handoff_path: '.scratch/handoff.md',
        idempotency_key: 'idem-member-1',
      });
      await team.selfResetAgentContext.invoke({
        team_id: 'team-1',
        slot_id: 'leader-1',
        idempotency_key: 'idem-leader-1',
      });
      await team.retryAgentContextHandoff.invoke({
        team_id: 'team-1',
        slot_id: 'worker-1',
        handoff_path: '.scratch/handoff-v2.md',
        idempotency_key: 'idem-retry-1',
      });
      await team.skipAgentContextHandoff.invoke({
        team_id: 'team-1',
        slot_id: 'worker-1',
        idempotency_key: 'idem-skip-1',
      });

      expect(httpBridgeMocks.calls).toEqual([
        {
          method: 'POST',
          path: '/api/teams/team-1/agents/worker-1/context/reset',
          body: { handoff_path: '.scratch/handoff.md', idempotency_key: 'idem-member-1' },
        },
        {
          method: 'POST',
          path: '/api/teams/team-1/agents/leader-1/context/self-reset',
          body: { idempotency_key: 'idem-leader-1' },
        },
        {
          method: 'POST',
          path: '/api/teams/team-1/agents/worker-1/context/handoff/retry',
          body: { handoff_path: '.scratch/handoff-v2.md', idempotency_key: 'idem-retry-1' },
        },
        {
          method: 'POST',
          path: '/api/teams/team-1/agents/worker-1/context/handoff/skip',
          body: { idempotency_key: 'idem-skip-1' },
        },
      ]);
    });

    it('wires standalone conversation context/reset, reset-status, and handoff retry/skip without touching legacy /reset', async () => {
      const { conversation } = await import('@/common/adapter/ipcBridge');

      await conversation.resetContext.invoke({
        id: 'conv-agy-1',
        handoff_path: '.scratch/single-handoff.md',
        idempotency_key: 'idem-conv-1',
      });
      await conversation.getContextResetStatus.invoke({ id: 'conv-agy-1' });
      await conversation.retryContextHandoff.invoke({
        id: 'conv-agy-1',
        handoff_path: '.scratch/single-handoff-2.md',
        idempotency_key: 'idem-conv-retry',
      });
      await conversation.skipContextHandoff.invoke({
        id: 'conv-agy-1',
        idempotency_key: 'idem-conv-skip',
      });
      await conversation.reset.invoke({ id: 'conv-legacy-1' });

      expect(httpBridgeMocks.calls).toEqual([
        {
          method: 'POST',
          path: '/api/conversations/conv-agy-1/context/reset',
          body: { handoff_path: '.scratch/single-handoff.md', idempotency_key: 'idem-conv-1' },
        },
        {
          method: 'GET',
          path: '/api/conversations/conv-agy-1/context/reset-status',
          body: undefined,
        },
        {
          method: 'POST',
          path: '/api/conversations/conv-agy-1/context/handoff/retry',
          body: { handoff_path: '.scratch/single-handoff-2.md', idempotency_key: 'idem-conv-retry' },
        },
        {
          method: 'POST',
          path: '/api/conversations/conv-agy-1/context/handoff/skip',
          body: { idempotency_key: 'idem-conv-skip' },
        },
        {
          method: 'POST',
          path: '/api/conversations/conv-legacy-1/reset',
          body: undefined,
        },
      ]);
    });

    it('registers the team.agentGovernanceChanged WS emitter channel and matches Core unlock & metadata-only usage contracts', async () => {
      const { conversation, team } = await import('@/common/adapter/ipcBridge');

      expect(team.agentGovernanceChanged).toBeDefined();
      expect(httpBridgeMocks.wsEmitter).toHaveBeenCalledWith('team.agentGovernanceChanged');

      // Contract check: AionCore unlock events explicitly serialize null for
      // completed_module_task_id and completed_module_subject (never omitted).
      const unlockPayload: import('@/common/types/team/teamTypes').TeamAgentGovernanceChangedPayload = {
        team_id: 'team-1',
        slot_id: 'worker-1',
        awaiting_context_reset: false,
        completed_module_task_id: null,
        completed_module_subject: null,
        context_reset_epoch: 2,
        compaction_count: 0,
        context_warning: 'none',
      };
      expect(unlockPayload.completed_module_task_id).toBeNull();
      expect(unlockPayload.completed_module_subject).toBeNull();

      // Contract check: GET /api/conversations/{id}/usage may return a metadata-only
      // snapshot omitting `used` when only size/cost/_meta was persisted.
      const metadataOnlyUsage: NonNullable<Awaited<ReturnType<typeof conversation.getUsage.invoke>>> = {
        size: 1_048_576,
        cost: { amount: 0.01, currency: 'USD' },
        _meta: { cached_read_tokens: 1024 },
      };
      expect(metadataOnlyUsage.used).toBeUndefined();
      expect(metadataOnlyUsage.size).toBe(1_048_576);
    });
  });

  describe('deputy leader route and WS channel (022)', () => {
    it('wires team.setDeputy to PUT /api/teams/{team_id}/deputy, maps response via fromBackendTeam, and registers team.deputyChanged', async () => {
      const { team } = await import('@/common/adapter/ipcBridge');

      expect(team.deputyChanged).toBeDefined();
      expect(httpBridgeMocks.wsEmitter).toHaveBeenCalledWith('team.deputyChanged');

      const mappedAssign = await team.setDeputy.invoke({ team_id: 'team/1', slot_id: 'worker-1' });
      expect(mappedAssign).toMatchObject({ assistants: [] });

      await team.setDeputy.invoke({ team_id: 'team-1', slot_id: null });

      expect(httpBridgeMocks.calls).toEqual([
        {
          method: 'PUT',
          path: '/api/teams/team%2F1/deputy',
          body: { slot_id: 'worker-1' },
        },
        {
          method: 'PUT',
          path: '/api/teams/team-1/deputy',
          body: { slot_id: null },
        },
      ]);
    });
  });

  describe('leader idle auto-reset policy routes and receipt contract (028)', () => {
    it('wires global GET/PUT /api/settings/leader-idle-reset-policy with strict deny_unknown_fields bodies and hour clamping', async () => {
      const { systemSettings } = await import('@/common/adapter/ipcBridge');

      const fetched = await systemSettings.getLeaderIdleResetPolicy.invoke();
      expect(fetched).toEqual({
        enabled: false,
        idle_hours: 12,
        require_no_active_tasks: true,
      });

      const payloadWithExtra = {
        enabled: true,
        idle_hours: 999,
        require_no_active_tasks: false,
        extra_ignored: 'must-not-be-sent',
      } as unknown as import('@/common/types/team/teamTypes').LeaderIdleResetGlobalPolicy;
      await systemSettings.setLeaderIdleResetPolicy.invoke(payloadWithExtra);

      expect(httpBridgeMocks.calls).toEqual([
        {
          method: 'GET',
          path: '/api/settings/leader-idle-reset-policy',
          body: undefined,
        },
        {
          method: 'PUT',
          path: '/api/settings/leader-idle-reset-policy',
          body: {
            enabled: true,
            idle_hours: 720,
            require_no_active_tasks: false,
          },
        },
      ]);
      expect(httpBridgeMocks.calls[1]?.body).not.toHaveProperty('extra_ignored');
    });

    it('wires per-team GET/PUT /api/teams/{id}/leader-idle-reset-policy for inherit, disabled, and custom variants without extra keys', async () => {
      const { team } = await import('@/common/adapter/ipcBridge');

      const fetched = await team.getLeaderIdleResetPolicy.invoke({ team_id: 'team/42' });
      expect(fetched).toEqual({ mode: 'inherit' });

      await team.setLeaderIdleResetPolicy.invoke({
        team_id: 'team/42',
        policy: {
          mode: 'inherit',
          idle_hours: 12,
        } as unknown as import('@/common/types/team/teamTypes').TeamLeaderIdleResetPolicy,
      });
      await team.setLeaderIdleResetPolicy.invoke({
        team_id: 'team-1',
        policy: {
          mode: 'disabled',
          require_no_active_tasks: false,
        } as unknown as import('@/common/types/team/teamTypes').TeamLeaderIdleResetPolicy,
      });
      await team.setLeaderIdleResetPolicy.invoke({
        team_id: 'team-1',
        policy: {
          mode: 'custom',
          idle_hours: 0,
          require_no_active_tasks: false,
          unknown: true,
        } as unknown as import('@/common/types/team/teamTypes').TeamLeaderIdleResetPolicy,
      });

      expect(httpBridgeMocks.calls).toEqual([
        {
          method: 'GET',
          path: '/api/teams/team%2F42/leader-idle-reset-policy',
          body: undefined,
        },
        {
          method: 'PUT',
          path: '/api/teams/team%2F42/leader-idle-reset-policy',
          body: { mode: 'inherit' },
        },
        {
          method: 'PUT',
          path: '/api/teams/team-1/leader-idle-reset-policy',
          body: { mode: 'disabled' },
        },
        {
          method: 'PUT',
          path: '/api/teams/team-1/leader-idle-reset-policy',
          body: { mode: 'custom', idle_hours: 1, require_no_active_tasks: false },
        },
      ]);

      // Contract check: WS governance event supports optional authoritative last_auto_idle_reset receipt.
      const autoIdlePayload: import('@/common/types/team/teamTypes').TeamAgentGovernanceChangedPayload = {
        team_id: 'team-1',
        slot_id: 'lead-1',
        awaiting_context_reset: false,
        completed_module_task_id: null,
        completed_module_subject: null,
        context_reset_epoch: 1,
        compaction_count: 0,
        context_warning: 'none',
        last_auto_idle_reset: {
          reset_at_ms: 1_700_000_000_000,
          idle_hours: 12,
          reason: 'idle_timeout',
        },
      };
      expect(autoIdlePayload.last_auto_idle_reset?.reason).toBe('idle_timeout');
    });
  });

  describe('cross-team inbox realtime WS channel and refresh options (042)', () => {
    it('registers team.crossTeamInboxChanged WS emitter and loops desktopRefresh provider payloads end-to-end', async () => {
      const { bridge } = await import('@/common/platform/bridge');
      const { crossTeamInbox } = await import('@/common/adapter/ipcBridge');

      expect(crossTeamInbox.changed).toBeDefined();
      expect(httpBridgeMocks.wsEmitter).toHaveBeenCalledWith('team.crossTeamInboxChanged');

      const wireFrames: Array<{ name: string; data: unknown }> = [];
      let loopbackEmitter: import('@/common/platform/bridge').BridgeEventEmitter | null = null;
      bridge.adapter({
        emit(name, data, ...args) {
          // Simulate JSON wire transport (Electron IPC / WS strips undefined keys)
          const wireData = data === undefined ? undefined : JSON.parse(JSON.stringify(data));
          wireFrames.push({ name, data: wireData });
          loopbackEmitter?.emit(name, wireData, ...args);
        },
        on(emitter) {
          loopbackEmitter = emitter;
          return () => {
            loopbackEmitter = null;
          };
        },
      });

      const receivedPayloads: Array<import('@/common/types/team/crossTeamInbox').CrossTeamRefreshOptions | void> = [];
      const providerHandler = vi.fn(
        (
          options: import('@/common/types/team/crossTeamInbox').CrossTeamRefreshOptions | void
        ): import('@/common/types/team/crossTeamInbox').CrossTeamInboxState => {
          receivedPayloads.push(options);
          return {
            userKey: 'local',
            stateSeq: receivedPayloads.length,
            snapshot: null,
            stale: false,
            errorCode: null,
            lastSuccessAt: null,
            lastErrorAt: null,
            hasLoadedOnce: false,
          };
        }
      );
      const disposeProvider = crossTeamInbox.desktopRefresh.provider(providerHandler);

      try {
        const bareResult = await crossTeamInbox.desktopRefresh.invoke();
        const minRevResult = await crossTeamInbox.desktopRefresh.invoke({ minRevision: 7 });

        expect(providerHandler).toHaveBeenCalledTimes(2);
        expect(receivedPayloads).toEqual([undefined, { minRevision: 7 }]);
        expect(bareResult.stateSeq).toBe(1);
        expect(minRevResult.stateSeq).toBe(2);

        const requestFrames = wireFrames.filter((frame) => frame.name === 'subscribe-cross-team-inbox:refresh');
        expect(requestFrames).toHaveLength(2);
        expect(requestFrames[0]?.data).toEqual({ id: expect.any(String) });
        expect(requestFrames[1]?.data).toEqual({ id: expect.any(String), data: { minRevision: 7 } });
      } finally {
        disposeProvider();
        bridge.adapter({ emit: () => undefined, on: () => undefined });
      }

      const changedPayload: import('@/common/types/team/crossTeamInbox').CrossTeamInboxChangedEvent = {
        user_id: 'user-1',
        revision: 7,
      };
      expect(changedPayload.revision).toBe(7);
    });
  });
});
