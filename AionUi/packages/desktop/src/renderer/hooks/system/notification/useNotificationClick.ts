/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { useCallback, useEffect } from 'react';
import { useNavigate } from 'react-router-dom';
import { ipcBridge } from '@/common';
import type { NotificationNavigationTarget } from '@/common/adapter/ipcBridge';
import { markTeamCompletionViewedAction } from '@renderer/pages/team/hooks/useTeamCompletionStore';

/**
 * Hook to listen for notification click events from main process.
 * Navigates to the corresponding team or conversation page when a notification
 * is clicked. Shared by team completion notifications (035) and cross-team
 * notifications (033).
 */
export const useNotificationClick = () => {
  const navigate = useNavigate();

  const handler = useCallback(
    (payload: NotificationNavigationTarget) => {
      console.log('[useNotificationClick] Received notification click:', payload);
      if (payload.team_id) {
        console.log('[useNotificationClick] Navigating to team:', payload.team_id);
        // Leader active-turn backlog alerts must stay orthogonal to 035 completion unread
        // tracking; clicking them only navigates, letting normal foreground visit rules apply.
        if (payload.kind !== 'team_backlog') {
          markTeamCompletionViewedAction(payload.team_id);
        }
        void navigate(`/team/${payload.team_id}`);
      } else if (payload.conversation_id) {
        // Navigate to the conversation page / 导航到会话页面
        console.log('[useNotificationClick] Navigating to conversation:', payload.conversation_id);
        void navigate(`/conversation/${payload.conversation_id}`);
      } else {
        console.warn('[useNotificationClick] No team_id or conversation_id in payload');
      }
    },
    [navigate]
  );

  useEffect(() => {
    console.log('[useNotificationClick] Registering notification click handler');
    return ipcBridge.notification.clicked.on(handler);
  }, [handler]);
};
