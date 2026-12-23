/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { beforeEach, describe, expect, it, vi } from 'vitest';

const fetchMock = vi.fn();

describe('ipcBridge.skillGovernance HTTP contract', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.stubGlobal('fetch', fetchMock);
    fetchMock.mockResolvedValue({
      ok: true,
      status: 200,
      headers: { get: () => 'application/json' },
      json: async () => ({ success: true, data: { ok: true } }),
    });
  });

  it('calls all 6 /api/skill-governance/* routes with exact HTTP methods and camelCase bodies', async () => {
    const { skillGovernance } = await import('@/common/adapter/ipcBridge');

    await skillGovernance.overview.invoke();
    expect(fetchMock).toHaveBeenLastCalledWith(
      expect.stringMatching(/\/api\/skill-governance\/overview$/),
      expect.objectContaining({ method: 'GET', body: undefined })
    );

    const previewPayload = {
      expectedRevision: 5,
      action: {
        type: 'sync_role' as const,
        role: 'scout' as const,
        skills: ['ast-grep'],
        disabledAutoInjectSkills: [],
        syncMode: 'preserve_overrides' as const,
      },
    };
    await skillGovernance.preview.invoke(previewPayload);
    expect(fetchMock).toHaveBeenLastCalledWith(
      expect.stringMatching(/\/api\/skill-governance\/preview$/),
      expect.objectContaining({
        method: 'POST',
        body: JSON.stringify(previewPayload),
      })
    );

    await skillGovernance.apply.invoke(previewPayload);
    expect(fetchMock).toHaveBeenLastCalledWith(
      expect.stringMatching(/\/api\/skill-governance\/apply$/),
      expect.objectContaining({
        method: 'POST',
        body: JSON.stringify(previewPayload),
      })
    );

    await skillGovernance.rollback.invoke({ expectedRevision: 6, force: true });
    expect(fetchMock).toHaveBeenLastCalledWith(
      expect.stringMatching(/\/api\/skill-governance\/rollback$/),
      expect.objectContaining({
        method: 'POST',
        body: JSON.stringify({ expectedRevision: 6, force: true }),
      })
    );

    await skillGovernance.refreshSuggestions.invoke();
    expect(fetchMock).toHaveBeenLastCalledWith(
      expect.stringMatching(/\/api\/skill-governance\/suggestions\/refresh$/),
      expect.objectContaining({
        method: 'POST',
        body: JSON.stringify({}),
      })
    );

    const coldPayload = {
      expectedRevision: 7,
      action: 'archive' as const,
      skillName: 'old-rare',
      dryRun: true,
    };
    await skillGovernance.coldStandby.invoke(coldPayload);
    expect(fetchMock).toHaveBeenLastCalledWith(
      expect.stringMatching(/\/api\/skill-governance\/cold-standby$/),
      expect.objectContaining({
        method: 'POST',
        body: JSON.stringify(coldPayload),
      })
    );
  });
});
