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
          id: 'team-1',
          assistants: [],
          slot_id: 'slot-1',
          conversation_id: 'conv-1',
          role: 'teammate',
          assistant_backend: 'codex',
          assistant_name: 'Worker',
          status: 'idle',
          context_reset: { supported: true, availability: 'ready' },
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
    stubProvider: vi.fn((_name: string, defaultValue: unknown) => ({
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

vi.mock('@/common/platform/bridge', () => ({
  bridge: {
    buildProvider: vi.fn(() => ({ provider: vi.fn(), invoke: vi.fn() })),
    buildEmitter: vi.fn(() => ({ on: vi.fn(() => vi.fn()), emit: vi.fn() })),
  },
}));

describe('ipcBridge C1/C2 driver profiles, driver switch, and assistant rules contracts', () => {
  beforeEach(() => {
    httpBridgeMocks.calls.length = 0;
  });

  it('wires assistant driver-profiles GET/PUT/DELETE without unknown body fields', async () => {
    const { assistants } = await import('@/common/adapter/ipcBridge');

    await assistants.getDriverProfiles.invoke({ id: 'builtin/helper' });
    await assistants.updateDriverProfile.invoke({
      id: 'builtin/helper',
      driverId: 'codex',
      ruleContent: '# Codex rule',
      defaultModelMode: 'fixed',
      defaultModelValue: 'gpt-6.2-astra',
    });
    await assistants.deleteDriverProfile.invoke({ id: 'builtin/helper', driverId: 'codex' });

    expect(httpBridgeMocks.calls).toEqual([
      {
        method: 'GET',
        path: '/api/assistants/builtin%2Fhelper/driver-profiles',
        body: undefined,
      },
      {
        method: 'PUT',
        path: '/api/assistants/builtin%2Fhelper/driver-profiles/codex',
        body: {
          ruleContent: '# Codex rule',
          defaultModelMode: 'fixed',
          defaultModelValue: 'gpt-6.2-astra',
        },
      },
      {
        method: 'DELETE',
        path: '/api/assistants/builtin%2Fhelper/driver-profiles/codex',
        body: undefined,
      },
    ]);
    expect(httpBridgeMocks.calls[1].body).not.toHaveProperty('id');
    expect(httpBridgeMocks.calls[1].body).not.toHaveProperty('driverId');
  });

  it('wires team driver-options, backend override on create/addAgent, switchAgentDriver, and assistant-rules sync', async () => {
    const { team } = await import('@/common/adapter/ipcBridge');

    await team.getDriverOptions.invoke(undefined);
    await team.getDriverOptions.invoke({ assistant_id: 'custom-dev' });
    await team.create.invoke({
      user_id: 'u1',
      name: 'Multi Driver Team',
      workspace: '/ws',
      workspace_mode: 'shared',
      agents: [
        {
          role: 'leader',
          assistant_name: 'Lead',
          assistant_id: 'custom-lead',
          backend: 'codex',
          model: 'gpt-6.2-astra',
        },
      ],
    });
    await team.addAgent.invoke({
      team_id: 'team-1',
      assistant: {
        role: 'teammate',
        assistant_name: 'Worker',
        assistant_id: 'custom-worker',
        backend: 'claude',
        model: 'claude-sonnet-4',
      },
    });
    await team.switchAgentDriver.invoke({
      team_id: 'team-1',
      slot_id: 'slot-1',
      backend: 'antigravity',
      model: 'gemini-4-neon',
      handoffPath: '.scratch/handoff.md',
      interruptRunning: true,
    });
    await team.getAssistantRulesStatus.invoke({ team_id: 'team-1' });
    await team.applyAgentAssistantRules.invoke({ team_id: 'team-1', slot_id: 'slot-1' });
    await team.applyTeamAssistantRules.invoke({ team_id: 'team-1' });
    await team.applyTeamAssistantRules.invoke({ team_id: 'team-1', slotIds: ['slot-1', 'slot-2'] });

    expect(httpBridgeMocks.calls).toEqual([
      {
        method: 'GET',
        path: '/api/teams/driver-options',
        body: undefined,
      },
      {
        method: 'GET',
        path: '/api/teams/driver-options?assistant_id=custom-dev',
        body: undefined,
      },
      {
        method: 'POST',
        path: '/api/teams',
        body: {
          name: 'Multi Driver Team',
          workspace: '/ws',
          agents: [
            {
              name: 'Lead',
              role: 'lead',
              model: 'gpt-6.2-astra',
              assistant_id: 'custom-lead',
              backend: 'codex',
            },
          ],
        },
      },
      {
        method: 'POST',
        path: '/api/teams/team-1/agents',
        body: {
          assistant: {
            name: 'Worker',
            role: 'teammate',
            model: 'claude-sonnet-4',
            assistant_id: 'custom-worker',
            backend: 'claude',
          },
        },
      },
      {
        method: 'POST',
        path: '/api/teams/team-1/agents/slot-1/driver',
        body: {
          backend: 'antigravity',
          model: 'gemini-4-neon',
          handoffPath: '.scratch/handoff.md',
          interruptRunning: true,
        },
      },
      {
        method: 'GET',
        path: '/api/teams/team-1/assistant-rules/status',
        body: undefined,
      },
      {
        method: 'POST',
        path: '/api/teams/team-1/agents/slot-1/assistant-rules/apply',
        body: {},
      },
      {
        method: 'POST',
        path: '/api/teams/team-1/assistant-rules/apply',
        body: {},
      },
      {
        method: 'POST',
        path: '/api/teams/team-1/assistant-rules/apply',
        body: { slotIds: ['slot-1', 'slot-2'] },
      },
    ]);
  });
});
