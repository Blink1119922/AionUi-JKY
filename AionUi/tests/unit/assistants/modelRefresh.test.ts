import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it, vi } from 'vitest';
import type { ManagedAgent } from '@/renderer/utils/model/agentTypes';
import { resolveDriverModelOptions } from '@/renderer/utils/model/driverModelOptions';

import { refreshModelPicker } from '@/renderer/utils/model/refreshModelPicker';
import { mutate } from 'swr';

vi.mock('swr', () => ({ mutate: vi.fn().mockResolvedValue(undefined) }));

function options(currentModelValue: string, source = 'builtin', models = ['new']) {
  return resolveDriverModelOptions({
    driverId: 'codex',
    managedAgents: [
      {
        backend: 'codex',
        id: 'agent-codex',
        agent_source: source,
        available_models: { available_models: models.map((id) => ({ id, label: id })) },
      } as ManagedAgent,
    ],
    providers: [],
    getAvailableModels: () => [],
    currentModelValue,
  });
}

describe('CLI catalog refresh', () => {
  it('has readable unavailable-model text in every locale', () => {
    const root = 'packages/desktop/src/renderer/services/i18n/locales';
    const locales = readdirSync(root, { withFileTypes: true }).filter((entry) => entry.isDirectory());
    expect(locales.length).toBeGreaterThan(0);
    for (const { name } of locales) {
      const settings = JSON.parse(readFileSync(join(root, name, 'settings.json'), 'utf8'));
      expect.soft(settings.assistantModelUnavailable, name).toMatch(/^[^?�]+$/);
      if (name === 'zh-CN') expect.soft(settings.assistantModelUnavailable).toBe('已不可用');
    }
  });

  it('revalidates the managed catalog on open only', () => {
    refreshModelPicker(false);
    expect(mutate).not.toHaveBeenCalled();
    refreshModelPicker(true);
    expect(mutate).toHaveBeenCalledWith(
      'agents.managed',
      expect.any(Promise),
      expect.objectContaining({ revalidate: false })
    );
  });

  it('retains the last known catalog when the bridge returns the empty failure fallback', () => {
    refreshModelPicker(true);
    const lastCall = vi.mocked(mutate).mock.calls.at(-1);
    if (!lastCall) throw new Error('Expected catalog refresh');
    const { populateCache } = lastCall[2] as {
      populateCache: (rows: unknown[], old: unknown[]) => unknown[];
    };
    const old = [{ id: 'codex', available_models: ['saved'] }];
    expect(populateCache([], old)).toBe(old);
    const fresh = [{ id: 'codex', available_models: ['fresh'] }];
    expect(populateCache(fresh, old)).toBe(fresh);
  });

  it('keeps removed values only as disabled selections', () => {
    expect(options('old')).toMatchObject([{ value: 'new' }, { value: 'old', disabled: true }]);
    expect(options('new').map((o) => o.value)).toEqual(['new']);
    expect(options('new')[0].disabled).toBeFalsy();
  });

  it('does not infer removal from a missing catalog or custom agent', () => {
    expect(options('old', 'builtin', [])[0].disabled).toBeFalsy();
    expect(options('old', 'custom')[1].disabled).toBeFalsy();
  });
});
