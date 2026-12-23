/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */
import { describe, expect, it, vi, beforeEach } from 'vitest';
import { renderHook } from '@testing-library/react';

const navigate = vi.fn();
const clickedHandlers: Array<(payload: { conversation_id?: string; team_id?: string }) => void> = [];
const markTeamViewed = vi.fn();

vi.mock('react-router-dom', () => ({
  useNavigate: () => navigate,
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    notification: {
      clicked: {
        on: (handler: (payload: { conversation_id?: string; team_id?: string }) => void) => {
          clickedHandlers.push(handler);
          return () => {};
        },
      },
    },
  },
}));

vi.mock('@/renderer/pages/team/hooks/useTeamCompletionStore', () => ({
  markTeamCompletionViewedAction: (...args: unknown[]) => markTeamViewed(...args),
}));

import { useNotificationClick } from '@/renderer/hooks/system/notification/useNotificationClick';

describe('useNotificationClick', () => {
  beforeEach(() => {
    navigate.mockClear();
    markTeamViewed.mockClear();
    clickedHandlers.length = 0;
  });

  it('navigates to team route and marks completion viewed when team_id is provided', () => {
    renderHook(() => useNotificationClick());
    expect(clickedHandlers).toHaveLength(1);

    clickedHandlers[0]({ team_id: 'team-42' });

    expect(navigate).toHaveBeenCalledWith('/team/team-42');
    expect(markTeamViewed).toHaveBeenCalledWith('team-42');
  });

  it('navigates to conversation route when only conversation_id is provided', () => {
    renderHook(() => useNotificationClick());

    clickedHandlers[0]({ conversation_id: 'conv-7' });

    expect(navigate).toHaveBeenCalledWith('/conversation/conv-7');
    expect(markTeamViewed).not.toHaveBeenCalled();
  });

  it('prioritizes team_id when both team_id and conversation_id are present', () => {
    renderHook(() => useNotificationClick());

    clickedHandlers[0]({ team_id: 'team-9', conversation_id: 'conv-lead' });

    expect(navigate).toHaveBeenCalledWith('/team/team-9');
    expect(markTeamViewed).toHaveBeenCalledWith('team-9');
  });
});
