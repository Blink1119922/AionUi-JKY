/**
 * @vitest-environment node
 */

import { beforeEach, describe, expect, it, vi } from 'vitest';
import type {
  ICreateCronJobParams,
  ICronDelivery,
  ICronDeliveryReason,
  ICronDeliveryStatus,
  ICronJob,
  ICronJobUpdateParams,
} from '@/common/adapter/ipcBridge';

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
        return {} as Data;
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

type AssertTrue<T extends true> = T;

// Compile-time contract guards (enforced by `tsc --noEmit`).
export type CronDeliveryContractGuards = [
  AssertTrue<'delivery' extends keyof ICreateCronJobParams ? false : true>,
  AssertTrue<'delivery' extends keyof ICronJobUpdateParams ? false : true>,
  AssertTrue<
    [ICronDeliveryStatus] extends ['sending' | 'accepted' | 'failed' | 'unknown']
      ? ['sending' | 'accepted' | 'failed' | 'unknown'] extends [ICronDeliveryStatus]
        ? true
        : false
      : false
  >,
  AssertTrue<
    [ICronDeliveryReason] extends [
      | 'rejected'
      | 'http_error'
      | 'not_running'
      | 'unreachable'
      | 'no_context'
      | 'unauthorized'
      | 'bot_changed'
      | 'no_text'
      | 'unconfirmed'
      | 'interrupted',
    ]
      ? [
          | 'rejected'
          | 'http_error'
          | 'not_running'
          | 'unreachable'
          | 'no_context'
          | 'unauthorized'
          | 'bot_changed'
          | 'no_text'
          | 'unconfirmed'
          | 'interrupted',
        ] extends [ICronDeliveryReason]
        ? true
        : false
      : false
  >,
  AssertTrue<ICronJob['delivery'] extends ICronDelivery | undefined ? true : false>,
];

describe('ipcBridge cron delivery read-only contract and write allowlist', () => {
  beforeEach(() => {
    httpBridgeMocks.calls.length = 0;
  });

  it('strips delivery from updateJob PUT payload even if forced at runtime', async () => {
    const { cron } = await import('@/common/adapter/ipcBridge');

    const forcedUpdates = {
      name: 'Morning brief',
      enabled: true,
      schedule: { kind: 'cron', expr: '0 9 * * *', tz: 'Asia/Tokyo', description: 'Daily' },
      target: { payload: { kind: 'message', text: 'Summarize news' }, execution_mode: 'new_conversation' },
      metadata: {
        conversation_title: 'Daily',
        agent_config: { name: 'Helper', assistant_id: 'assistant-1' },
      },
      state: { max_retries: 1, queue_enabled: false },
      delivery: { channel: 'weixin', user_id: 'auth-row-1' },
    } as ICronJobUpdateParams & { delivery: ICronDelivery };

    await cron.updateJob.invoke({ job_id: 'job-1', updates: forcedUpdates });

    expect(httpBridgeMocks.calls).toHaveLength(1);
    expect(httpBridgeMocks.calls[0].method).toBe('PUT');
    expect(httpBridgeMocks.calls[0].path).toBe('/api/cron/jobs/job-1');
    expect(httpBridgeMocks.calls[0].body).not.toHaveProperty('delivery');
    expect(Object.keys(httpBridgeMocks.calls[0].body as Record<string, unknown>)).not.toContain('delivery');
  });
});
