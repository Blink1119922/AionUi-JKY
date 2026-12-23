/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import fs from 'node:fs';
import path from 'node:path';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import React from 'react';
import { Link, MemoryRouter, Route, Routes } from 'react-router-dom';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { Assistant } from '@/common/types/agent/assistantTypes';
import type { ICronDelivery, ICronDeliveryReason, ICronDeliveryStatus, ICronJob } from '@/common/adapter/ipcBridge';
import type { TChatConversation } from '@/common/config/storage';
import { formatDateTime } from '@/renderer/services/i18n/format';

const getJobInvokeMock = vi.fn();
const updateJobInvokeMock = vi.fn();
const runNowInvokeMock = vi.fn();
const removeJobInvokeMock = vi.fn();
const getConversationInvokeMock = vi.fn();
const removeConversationInvokeMock = vi.fn();
const updateConversationInvokeMock = vi.fn();
const navigateMock = vi.fn();
let mockTranslate: ((key: string, options?: Record<string, unknown>) => string) | null = null;
let onJobUpdatedHandler: ((job: ICronJob) => void) | null = null;
let onJobExecutedHandler:
  | ((data: { job_id: string; status: 'ok' | 'error' | 'skipped' | 'missed'; error?: string }) => void)
  | null = null;
let onRealtimeReconnectedHandler: ((event: { timestamp: number }) => void) | null = null;
const { useCronJobConversationsMock } = vi.hoisted(() => ({
  useCronJobConversationsMock: vi.fn(),
}));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: Record<string, unknown>) =>
      mockTranslate ? mockTranslate(key, options) : options ? `${key} ${JSON.stringify(options)}` : key,
    // The page formats next-run timestamps against the app language, so the
    // mock has to expose `i18n` the way the real hook does.
    i18n: { language: 'en-US' },
  }),
}));

// TaskDetailPage renders CreateTaskDialog, which now mounts through AionModal
// and reads ThemeContext for font scaling. Provide a minimal theme so it mounts
// without a full ThemeProvider (which pulls in IPC-backed theme loading).
vi.mock('@/renderer/hooks/context/ThemeContext', () => ({
  useThemeContext: () => ({ theme: 'light', fontScale: 1 }),
}));

vi.mock('react-router-dom', async () => {
  const actual = await vi.importActual<typeof import('react-router-dom')>('react-router-dom');
  return {
    ...actual,
    useNavigate: () => navigateMock,
  };
});

vi.mock('@arco-design/web-react', async () => {
  const actual = await vi.importActual<typeof import('@arco-design/web-react')>('@arco-design/web-react');
  const Modal = Object.assign(actual.Modal, {
    confirm: vi.fn((config: { onOk?: () => unknown }) => {
      void config.onOk?.();
      return {
        close: vi.fn(),
        update: vi.fn(),
      };
    }),
  });
  return {
    ...actual,
    Modal,
    Message: {
      success: vi.fn(),
      error: vi.fn(),
      warning: vi.fn(),
    },
  };
});

vi.mock('@/common', () => ({
  ipcBridge: {
    cron: {
      getJob: { invoke: (...args: unknown[]) => getJobInvokeMock(...args) },
      onJobUpdated: {
        on: (handler: (job: ICronJob) => void) => {
          onJobUpdatedHandler = handler;
          return () => {
            if (onJobUpdatedHandler === handler) onJobUpdatedHandler = null;
          };
        },
      },
      onJobExecuted: {
        on: (
          handler: (data: { job_id: string; status: 'ok' | 'error' | 'skipped' | 'missed'; error?: string }) => void
        ) => {
          onJobExecutedHandler = handler;
          return () => {
            if (onJobExecutedHandler === handler) onJobExecutedHandler = null;
          };
        },
      },
      updateJob: { invoke: (...args: unknown[]) => updateJobInvokeMock(...args) },
      runNow: { invoke: (...args: unknown[]) => runNowInvokeMock(...args) },
      removeJob: { invoke: (...args: unknown[]) => removeJobInvokeMock(...args) },
    },
    realtime: {
      reconnected: {
        on: (handler: (event: { timestamp: number }) => void) => {
          onRealtimeReconnectedHandler = handler;
          return () => {
            if (onRealtimeReconnectedHandler === handler) onRealtimeReconnectedHandler = null;
          };
        },
      },
    },
    conversation: {
      get: { invoke: (...args: unknown[]) => getConversationInvokeMock(...args) },
      remove: { invoke: (...args: unknown[]) => removeConversationInvokeMock(...args) },
      update: { invoke: (...args: unknown[]) => updateConversationInvokeMock(...args) },
      listChanged: { on: () => vi.fn() },
    },
  },
}));

vi.mock('@renderer/pages/conversation/hooks/useConversationAssistants', () => ({
  useConversationAssistants: () => ({
    presetAssistants: assistants(),
  }),
}));

vi.mock('@renderer/pages/cron/useCronJobs', () => ({
  useCronJobConversations: (...args: unknown[]) => useCronJobConversationsMock(...args),
}));

vi.mock('@renderer/pages/cron/repairCronJobTimeZone', () => ({
  repairCronJobTimeZone: async (cronJob: ICronJob) => cronJob,
}));

vi.mock('@renderer/pages/conversation/utils/conversationCreateError', () => ({
  getConversationRuntimeWorkspaceErrorMessage: (error: unknown) => String(error),
}));

import TaskDetailPage from '@/renderer/pages/cron/ScheduledTasksPage/TaskDetailPage';

describe('TaskDetailPage', () => {
  beforeEach(() => {
    getJobInvokeMock.mockReset();
    getJobInvokeMock.mockResolvedValue(job());
    updateJobInvokeMock.mockReset();
    updateJobInvokeMock.mockResolvedValue(job());
    runNowInvokeMock.mockReset();
    runNowInvokeMock.mockResolvedValue({});
    removeJobInvokeMock.mockReset();
    removeJobInvokeMock.mockResolvedValue(undefined);
    getConversationInvokeMock.mockReset();
    getConversationInvokeMock.mockResolvedValue(null);
    removeConversationInvokeMock.mockReset();
    removeConversationInvokeMock.mockResolvedValue(true);
    updateConversationInvokeMock.mockReset();
    updateConversationInvokeMock.mockResolvedValue(true);
    navigateMock.mockReset();
    mockTranslate = null;
    onJobUpdatedHandler = null;
    if (typeof window !== 'undefined' && typeof window.matchMedia !== 'function') {
      Object.defineProperty(window, 'matchMedia', {
        writable: true,
        configurable: true,
        value: vi.fn().mockImplementation((query: string) => ({
          matches: false,
          media: query,
          onchange: null,
          addListener: vi.fn(),
          removeListener: vi.fn(),
          addEventListener: vi.fn(),
          removeEventListener: vi.fn(),
          dispatchEvent: vi.fn(),
        })),
      });
    }
    onJobExecutedHandler = null;
    onRealtimeReconnectedHandler = null;
    useCronJobConversationsMock.mockReset();
    useCronJobConversationsMock.mockReturnValue({ conversations: [] });
  });

  it('triggers run-now only once when the button is clicked twice in quick succession', async () => {
    // Keep the in-flight run pending so the button stays in its running state
    // across both clicks. The second click must be blocked by the re-entry
    // guard rather than firing another backend invocation.
    runNowInvokeMock.mockReturnValue(new Promise(() => {}));

    render(
      <MemoryRouter initialEntries={['/scheduled/job-1']}>
        <Routes>
          <Route path='/scheduled/:job_id' element={<TaskDetailPage />} />
        </Routes>
      </MemoryRouter>
    );

    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledWith({ job_id: 'job-1' }));

    const runButton = await screen.findByText('cron.detail.runNow');
    fireEvent.click(runButton);
    fireEvent.click(runButton);

    expect(runNowInvokeMock).toHaveBeenCalledTimes(1);
  });

  it('renders preset assistant identity instead of backing runtime identity', async () => {
    render(
      <MemoryRouter initialEntries={['/scheduled/job-1']}>
        <Routes>
          <Route path='/scheduled/:job_id' element={<TaskDetailPage />} />
        </Routes>
      </MemoryRouter>
    );

    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledWith({ job_id: 'job-1' }));

    expect(await screen.findByText('问好助手')).toBeInTheDocument();
    expect(screen.getByText('cron.detail.assistant')).toBeInTheDocument();
    expect(screen.queryByText('cron.detail.agent')).not.toBeInTheDocument();

    const assistantAvatar = screen.getByAltText('问好助手');
    expect(assistantAvatar).toHaveAttribute('src', 'data:image/svg+xml;base64,assistant-avatar');
    expect(screen.queryByText('Codex CLI')).not.toBeInTheDocument();
  });

  it('renames run-now conversations with the execution date in new conversation mode', async () => {
    runNowInvokeMock.mockResolvedValue({ conversation_id: 'conv-run' });
    getConversationInvokeMock.mockResolvedValue(
      conversation({
        id: 'conv-run',
        name: '问好',
        created_at: Date.UTC(2026, 6, 1, 12, 0, 0),
        updated_at: Date.UTC(2026, 6, 1, 12, 0, 0),
        extra: {
          workspace: '/tmp/project',
        },
      })
    );

    render(
      <MemoryRouter initialEntries={['/scheduled/job-1']}>
        <Routes>
          <Route path='/scheduled/:job_id' element={<TaskDetailPage />} />
        </Routes>
      </MemoryRouter>
    );

    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledWith({ job_id: 'job-1' }));

    fireEvent.click(await screen.findByText('cron.detail.runNow'));

    await waitFor(() =>
      expect(updateConversationInvokeMock).toHaveBeenCalledWith({
        id: 'conv-run',
        updates: { name: '问好 07/01/26' },
      })
    );
    expect(navigateMock).toHaveBeenCalledWith('/conversation/conv-run');
  });

  it('shows the latest execution error when hovering the failed status', async () => {
    getJobInvokeMock.mockResolvedValue(
      job({
        enabled: true,
        state: {
          last_status: 'error',
          last_error: 'ACP init failed: config file is invalid',
        },
      })
    );

    render(
      <MemoryRouter initialEntries={['/scheduled/job-1']}>
        <Routes>
          <Route path='/scheduled/:job_id' element={<TaskDetailPage />} />
        </Routes>
      </MemoryRouter>
    );

    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledWith({ job_id: 'job-1' }));

    const status = await screen.findByText('cron.status.error');

    expect(screen.queryByText('cron.lastError')).not.toBeInTheDocument();
    expect(screen.queryByText('ACP init failed: config file is invalid')).not.toBeInTheDocument();

    fireEvent.mouseEnter(status);

    expect(await screen.findByText('cron.lastError')).toBeInTheDocument();
    expect(screen.getByText('ACP init failed: config file is invalid')).toBeInTheDocument();
  });

  it('still renders assistant identity when legacy agent_type is absent but assistant_id exists', async () => {
    getJobInvokeMock.mockResolvedValue(
      job({
        metadata: {
          agent_type: '',
        },
      })
    );

    render(
      <MemoryRouter initialEntries={['/scheduled/job-1']}>
        <Routes>
          <Route path='/scheduled/:job_id' element={<TaskDetailPage />} />
        </Routes>
      </MemoryRouter>
    );

    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledWith({ job_id: 'job-1' }));

    expect(await screen.findByText('问好助手')).toBeInTheDocument();
    expect(screen.getByText('cron.detail.assistant')).toBeInTheDocument();
    expect(screen.getByAltText('问好助手')).toHaveAttribute('src', 'data:image/svg+xml;base64,assistant-avatar');
  });

  it('still renders assistant identity for legacy jobs that only stored custom_agent_id', async () => {
    getJobInvokeMock.mockResolvedValue(
      job({
        metadata: {
          agent_config: {
            backend: 'codex',
            name: '问好助手',
            is_preset: true,
            custom_agent_id: 'assistant-1',
            preset_agent_type: 'codex',
          },
        },
      })
    );

    render(
      <MemoryRouter initialEntries={['/scheduled/job-1']}>
        <Routes>
          <Route path='/scheduled/:job_id' element={<TaskDetailPage />} />
        </Routes>
      </MemoryRouter>
    );

    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledWith({ job_id: 'job-1' }));

    expect(await screen.findByText('问好助手')).toBeInTheDocument();
    expect(screen.getByText('cron.detail.assistant')).toBeInTheDocument();
    expect(screen.getByAltText('问好助手')).toHaveAttribute('src', 'data:image/svg+xml;base64,assistant-avatar');
  });

  it('opens the owning team from execution history when the conversation belongs to a team', async () => {
    useCronJobConversationsMock.mockReturnValue({
      conversations: [
        conversation({
          id: 'conv-team-member',
          name: 'Team member run',
          extra: {
            team_id: 'team-1',
          },
        }),
      ],
    });

    render(
      <MemoryRouter initialEntries={['/scheduled/job-1']}>
        <Routes>
          <Route path='/scheduled/:job_id' element={<TaskDetailPage />} />
        </Routes>
      </MemoryRouter>
    );

    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledWith({ job_id: 'job-1' }));

    fireEvent.click(await screen.findByText('Team member run'));

    expect(navigateMock).toHaveBeenCalledWith('/team/team-1');
  });

  it('keeps opening non-team execution history conversations directly', async () => {
    useCronJobConversationsMock.mockReturnValue({
      conversations: [
        conversation({
          id: 'conv-standalone',
          name: 'Standalone run',
        }),
      ],
    });

    render(
      <MemoryRouter initialEntries={['/scheduled/job-1']}>
        <Routes>
          <Route path='/scheduled/:job_id' element={<TaskDetailPage />} />
        </Routes>
      </MemoryRouter>
    );

    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledWith({ job_id: 'job-1' }));

    fireEvent.click(await screen.findByText('Standalone run'));

    expect(navigateMock).toHaveBeenCalledWith('/conversation/conv-standalone');
  });

  it('batch deletes execution history conversations without deleting the scheduled task', async () => {
    useCronJobConversationsMock.mockReturnValue({
      conversations: [
        conversation({ id: 'conv-run-1', name: 'Run 1' }),
        conversation({ id: 'conv-run-2', name: 'Run 2' }),
      ],
      refetch: vi.fn(),
    });

    render(
      <MemoryRouter initialEntries={['/scheduled/job-1']}>
        <Routes>
          <Route path='/scheduled/:job_id' element={<TaskDetailPage />} />
        </Routes>
      </MemoryRouter>
    );

    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledWith({ job_id: 'job-1' }));

    fireEvent.click(await screen.findByText('conversation.history.batchManage'));
    fireEvent.click(screen.getByText('conversation.history.selectAll'));
    const batchDeleteButton = screen.getByText('conversation.history.batchDelete').closest('button');
    await waitFor(() => expect(batchDeleteButton).not.toBeDisabled());
    fireEvent.click(batchDeleteButton!);

    await waitFor(() => {
      expect(removeConversationInvokeMock).toHaveBeenCalledWith({ id: 'conv-run-1' });
      expect(removeConversationInvokeMock).toHaveBeenCalledWith({ id: 'conv-run-2' });
    });
    expect(removeJobInvokeMock).not.toHaveBeenCalled();
  });

  it('hides the weixin delivery section when delivery is not configured', async () => {
    renderTaskDetail();

    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledWith({ job_id: 'job-1' }));
    await screen.findByText('cron.detail.runNow');

    expect(screen.queryByTestId('task-detail-weixin-delivery')).not.toBeInTheDocument();
  });

  it('renders read-only not-sent-yet state when delivery is configured without last receipt', async () => {
    getJobInvokeMock.mockResolvedValue(
      job({
        delivery: {
          channel: 'weixin',
          user_id: 'auth-row-1',
        },
      })
    );

    renderTaskDetail();

    const section = await screen.findByTestId('task-detail-weixin-delivery');
    expect(within(section).getByText('cron.delivery.title')).toBeInTheDocument();
    expect(within(section).getByText('cron.delivery.notSentYet')).toBeInTheDocument();
    expect(section.querySelectorAll('button, input, select, textarea, [role="switch"]')).toHaveLength(0);
  });

  it('renders all 4 delivery statuses and 10 reasons with safe numeric codes and partial/retry hints', async () => {
    const statuses: ICronDeliveryStatus[] = ['sending', 'accepted', 'failed', 'unknown'];
    const reasons: ICronDeliveryReason[] = [
      'rejected',
      'http_error',
      'not_running',
      'unreachable',
      'no_context',
      'unauthorized',
      'bot_changed',
      'no_text',
      'unconfirmed',
      'interrupted',
    ];
    const atMs = 1766448000000;
    const waitingUntilMs = Date.now() + 3_600_000;

    const { unmount } = renderTaskDetail();
    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledTimes(1));

    for (const status of statuses) {
      act(() => {
        onJobUpdatedHandler?.(
          job({
            delivery: deliverySnapshot({
              at_ms: atMs,
              status,
              partial: false,
              accepted_parts: 1,
              redelivered: false,
            }),
          })
        );
      });
      const section = screen.getByTestId('task-detail-weixin-delivery');
      expect(within(section).getByText(`cron.delivery.status.${status}`)).toBeInTheDocument();
      expect(within(section).getByText(formatDateTime(atMs, 'en-US'))).toBeInTheDocument();
      expect(within(section).queryByText('cron.delivery.redelivered')).not.toBeInTheDocument();
      expect(section.querySelectorAll('button, input, select, textarea, [role="switch"]')).toHaveLength(0);
    }

    for (const reason of reasons) {
      act(() => {
        onJobUpdatedHandler?.(
          job({
            delivery: deliverySnapshot({
              at_ms: atMs,
              status: 'failed',
              reason,
              http_status: 200,
              code: -2,
              partial: false,
              accepted_parts: 0,
              redelivered: false,
            }),
          })
        );
      });
      const section = screen.getByTestId('task-detail-weixin-delivery');
      expect(within(section).getByText(`cron.delivery.reason.${reason}`)).toBeInTheDocument();
      expect(within(section).getByText('cron.delivery.httpStatus {"status":200}')).toBeInTheDocument();
      expect(within(section).getByText('cron.delivery.errorCode {"code":-2}')).toBeInTheDocument();
    }

    // Partial delivery, redelivered badge, and pending retry deadline
    act(() => {
      onJobUpdatedHandler?.(
        job({
          delivery: deliverySnapshot({
            at_ms: atMs,
            status: 'failed',
            reason: 'rejected',
            http_status: 200,
            code: -2,
            partial: true,
            accepted_parts: 1,
            redelivered: true,
            waiting_until_ms: waitingUntilMs,
          }),
        })
      );
    });
    let section = await screen.findByTestId('task-detail-weixin-delivery');
    expect(within(section).getByText('cron.delivery.partialWithParts {"count":1}')).toBeInTheDocument();
    expect(within(section).getByText('cron.delivery.redelivered')).toBeInTheDocument();
    expect(
      within(section).getByText(
        `cron.delivery.waitingRetryUntil ${JSON.stringify({ time: formatDateTime(waitingUntilMs, 'en-US') })}`
      )
    ).toBeInTheDocument();

    // Completed multi-part delivery
    act(() => {
      onJobUpdatedHandler?.(
        job({
          delivery: deliverySnapshot({
            at_ms: atMs,
            status: 'accepted',
            partial: false,
            accepted_parts: 3,
            redelivered: false,
          }),
        })
      );
    });
    section = await screen.findByTestId('task-detail-weixin-delivery');
    expect(within(section).getByText('cron.delivery.partsCount {"count":3}')).toBeInTheDocument();

    // Unsafe runtime values must not leak raw text
    act(() => {
      onJobUpdatedHandler?.(
        job({
          delivery: {
            channel: 'weixin',
            user_id: 'auth-row-1',
            last: {
              at_ms: atMs,
              status: 'unknown',
              reason: 'raw-secret-token-leak' as ICronDeliveryReason,
              http_status: '500 body secret' as unknown as number,
              code: 'ERR_TOKEN' as unknown as number,
              partial: false,
              accepted_parts: 0,
              redelivered: false,
            },
          },
        })
      );
    });
    section = await screen.findByTestId('task-detail-weixin-delivery');
    expect(section.textContent).not.toContain('raw-secret-token-leak');
    expect(section.textContent).not.toContain('500 body secret');
    expect(section.textContent).not.toContain('ERR_TOKEN');
    unmount();
  });

  it('does not send delivery when toggling enabled switch', async () => {
    getJobInvokeMock.mockResolvedValue(
      job({
        enabled: true,
        delivery: deliverySnapshot({
          at_ms: 1766448000000,
          status: 'accepted',
          partial: false,
          accepted_parts: 1,
          redelivered: false,
        }),
      })
    );

    renderTaskDetail();

    await screen.findByTestId('task-detail-weixin-delivery');
    const switches = screen.getAllByRole('switch');
    fireEvent.click(switches[0]);

    await waitFor(() => expect(updateJobInvokeMock).toHaveBeenCalledTimes(1));
    const [{ updates }] = updateJobInvokeMock.mock.calls[0];
    expect(updates).toEqual({ enabled: false });
    expect(updates).not.toHaveProperty('delivery');
  });

  it('ignores stale fetchJob response triggered by onJobExecuted when onJobUpdated arrives first', async () => {
    const initial = job({
      delivery: deliverySnapshot({
        at_ms: 1766448000000,
        status: 'sending',
        partial: false,
        accepted_parts: 0,
        redelivered: false,
      }),
    });
    const staleExecutedFetch = deferred<ICronJob | null>();
    getJobInvokeMock.mockResolvedValueOnce(initial).mockReturnValueOnce(staleExecutedFetch.promise);

    renderTaskDetail();

    const section = await screen.findByTestId('task-detail-weixin-delivery');
    expect(within(section).getByText('cron.delivery.status.sending')).toBeInTheDocument();

    act(() => {
      onJobExecutedHandler?.({ job_id: 'job-1', status: 'ok' });
    });
    expect(getJobInvokeMock).toHaveBeenCalledTimes(2);

    act(() => {
      onJobUpdatedHandler?.(
        job({
          delivery: deliverySnapshot({
            at_ms: 1766448005000,
            status: 'accepted',
            partial: false,
            accepted_parts: 1,
            redelivered: false,
          }),
        })
      );
    });
    expect(
      within(screen.getByTestId('task-detail-weixin-delivery')).getByText('cron.delivery.status.accepted')
    ).toBeInTheDocument();

    await act(async () => {
      staleExecutedFetch.resolve(initial);
      await staleExecutedFetch.promise;
    });

    expect(
      within(screen.getByTestId('task-detail-weixin-delivery')).getByText('cron.delivery.status.accepted')
    ).toBeInTheDocument();
  });

  it('refreshes silently on websocket reconnect and ignores stale reconnect responses', async () => {
    const initial = job({
      delivery: deliverySnapshot({
        at_ms: 1766448000000,
        status: 'failed',
        reason: 'not_running',
        partial: false,
        accepted_parts: 0,
        redelivered: false,
      }),
    });
    const reconnectFetch = deferred<ICronJob | null>();
    getJobInvokeMock.mockResolvedValueOnce(initial).mockReturnValueOnce(reconnectFetch.promise);

    renderTaskDetail();

    await screen.findByTestId('task-detail-weixin-delivery');

    act(() => {
      onRealtimeReconnectedHandler?.({ timestamp: Date.now() });
    });
    expect(getJobInvokeMock).toHaveBeenCalledTimes(2);
    // Silent refresh must keep rendering the detail page instead of unmounting behind a full spinner.
    expect(screen.getByTestId('task-detail-weixin-delivery')).toBeInTheDocument();

    act(() => {
      onJobUpdatedHandler?.(
        job({
          delivery: deliverySnapshot({
            at_ms: 1766448010000,
            status: 'accepted',
            partial: false,
            accepted_parts: 1,
            redelivered: true,
          }),
        })
      );
    });

    await act(async () => {
      reconnectFetch.resolve(initial);
      await reconnectFetch.promise;
    });

    const section = screen.getByTestId('task-detail-weixin-delivery');
    expect(within(section).getByText('cron.delivery.status.accepted')).toBeInTheDocument();
    expect(within(section).getByText('cron.delivery.redelivered')).toBeInTheDocument();
  });

  it('ignores stale initial fetchJob response when onJobUpdated arrives while loading', async () => {
    const initialFetch = deferred<ICronJob | null>();
    getJobInvokeMock.mockReturnValueOnce(initialFetch.promise);

    renderTaskDetail();

    act(() => {
      onJobUpdatedHandler?.(
        job({
          delivery: deliverySnapshot({
            at_ms: 1766448020000,
            status: 'accepted',
            partial: false,
            accepted_parts: 1,
            redelivered: false,
          }),
        })
      );
    });

    expect(
      within(await screen.findByTestId('task-detail-weixin-delivery')).getByText('cron.delivery.status.accepted')
    ).toBeInTheDocument();

    await act(async () => {
      initialFetch.resolve(job());
      await initialFetch.promise;
    });

    expect(
      within(screen.getByTestId('task-detail-weixin-delivery')).getByText('cron.delivery.status.accepted')
    ).toBeInTheDocument();
  });

  it('clears stale delivery section when onJobUpdated or reconnect snapshot omits delivery', async () => {
    const withDelivery = job({
      delivery: deliverySnapshot({
        at_ms: 1766448000000,
        status: 'accepted',
        partial: false,
        accepted_parts: 1,
        redelivered: false,
      }),
    });
    const withoutDelivery = job();
    getJobInvokeMock.mockResolvedValueOnce(withDelivery).mockResolvedValueOnce(withoutDelivery);

    renderTaskDetail();

    await screen.findByTestId('task-detail-weixin-delivery');

    act(() => {
      onJobUpdatedHandler?.(withoutDelivery);
    });
    expect(screen.queryByTestId('task-detail-weixin-delivery')).not.toBeInTheDocument();

    // Restore delivery via push event, then verify reconnect fetch omitting delivery clears it too.
    act(() => {
      onJobUpdatedHandler?.(withDelivery);
    });
    await screen.findByTestId('task-detail-weixin-delivery');

    act(() => {
      onRealtimeReconnectedHandler?.({ timestamp: Date.now() });
    });
    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(screen.queryByTestId('task-detail-weixin-delivery')).not.toBeInTheDocument());
  });

  it('ships complete delivery copy across all 13 locales without claiming accepted messages are delivered', () => {
    const localesDir = path.resolve(process.cwd(), 'packages/desktop/src/renderer/services/i18n/locales');
    const i18nConfig = JSON.parse(
      fs.readFileSync(path.resolve(process.cwd(), 'packages/desktop/src/common/config/i18n-config.json'), 'utf8')
    ) as { supportedLanguages: string[] };
    const enCron = JSON.parse(fs.readFileSync(path.join(localesDir, 'en-US/cron.json'), 'utf8')) as {
      delivery?: Record<string, unknown>;
    };
    const requiredKeys = flattenLeafKeys(enCron.delivery ?? {});

    expect(i18nConfig.supportedLanguages).toHaveLength(13);
    expect(requiredKeys.length).toBeGreaterThanOrEqual(22);

    const forbiddenAcceptedTerms = [/已送达/, /已送達/, /\bdelivered\b/i, /配達済み/];
    for (const lang of i18nConfig.supportedLanguages) {
      const cronJson = JSON.parse(fs.readFileSync(path.join(localesDir, lang, 'cron.json'), 'utf8')) as {
        delivery?: Record<string, unknown>;
      };
      const langKeys = flattenLeafKeys(cronJson.delivery ?? {});
      expect(langKeys, `missing delivery keys in ${lang}`).toEqual(requiredKeys);

      const acceptedText = String((cronJson.delivery?.status as Record<string, unknown>)?.accepted ?? '');
      expect(acceptedText.trim().length, `empty accepted label in ${lang}`).toBeGreaterThan(0);
      for (const pattern of forbiddenAcceptedTerms) {
        expect(acceptedText, `${lang} accepted copy must not claim delivered`).not.toMatch(pattern);
      }

      const redeliveredText = String(cronJson.delivery?.redelivered ?? '');
      expect(redeliveredText.trim().length, `empty redelivered label in ${lang}`).toBeGreaterThan(0);
      const forbiddenRedeliveredTerms = [
        /已送达/,
        /已送達/,
        /送达/,
        /送達/,
        /已补发/,
        /已補發/,
        /\bredelivered\b/i,
        /\bdelivered\b/i,
        /再送済み/,
        /재전송됨/,
      ];
      for (const pattern of forbiddenRedeliveredTerms) {
        expect(redeliveredText, `${lang} redelivered copy must use neutral retry-attempt wording`).not.toMatch(pattern);
      }
    }
  });

  it('clears loading when onJobExecuted arrives during initial fetch with no subsequent job-updated', async () => {
    const initialFetch = deferred<ICronJob | null>();
    const executedFetch = deferred<ICronJob | null>();
    getJobInvokeMock.mockReturnValueOnce(initialFetch.promise).mockReturnValueOnce(executedFetch.promise);

    renderTaskDetail();
    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledTimes(1));

    act(() => {
      onJobExecutedHandler?.({ job_id: 'job-1', status: 'ok' });
    });
    expect(getJobInvokeMock).toHaveBeenCalledTimes(2);

    const resolvedJob = job({
      delivery: deliverySnapshot({
        at_ms: 1766448000000,
        status: 'accepted',
        partial: false,
        accepted_parts: 1,
        redelivered: false,
      }),
    });

    await act(async () => {
      initialFetch.resolve(job());
      await initialFetch.promise;
    });
    await act(async () => {
      executedFetch.resolve(resolvedJob);
      await executedFetch.promise;
    });

    const section = await screen.findByTestId('task-detail-weixin-delivery');
    expect(within(section).getByText('cron.delivery.status.accepted')).toBeInTheDocument();
  });

  it('clears loading when realtime reconnect arrives during initial fetch with no subsequent job-updated', async () => {
    const initialFetch = deferred<ICronJob | null>();
    const reconnectFetch = deferred<ICronJob | null>();
    getJobInvokeMock.mockReturnValueOnce(initialFetch.promise).mockReturnValueOnce(reconnectFetch.promise);

    renderTaskDetail();
    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledTimes(1));

    act(() => {
      onRealtimeReconnectedHandler?.({ timestamp: Date.now() });
    });
    expect(getJobInvokeMock).toHaveBeenCalledTimes(2);

    const resolvedJob = job({
      delivery: deliverySnapshot({
        at_ms: 1766448000000,
        status: 'failed',
        reason: 'not_running',
        partial: false,
        accepted_parts: 0,
        redelivered: false,
      }),
    });

    await act(async () => {
      initialFetch.resolve(job());
      await initialFetch.promise;
    });
    await act(async () => {
      reconnectFetch.resolve(resolvedJob);
      await reconnectFetch.promise;
    });

    const section = await screen.findByTestId('task-detail-weixin-delivery');
    expect(within(section).getByText('cron.delivery.status.failed')).toBeInTheDocument();
  });

  it('ignores delayed toggle PUT callback after switching route from job-a to job-b', async () => {
    const jobA = job({ id: 'job-a', name: 'JOB-A', enabled: true });
    const jobB = job({ id: 'job-b', name: 'JOB-B', enabled: true });
    const putA = deferred<ICronJob>();
    getJobInvokeMock.mockImplementation(async ({ job_id }: { job_id: string }) => (job_id === 'job-a' ? jobA : jobB));
    updateJobInvokeMock.mockReturnValueOnce(putA.promise).mockResolvedValueOnce({ ...jobB, enabled: false });

    render(
      <MemoryRouter initialEntries={['/scheduled/job-a']}>
        <Link to='/scheduled/job-b'>switch-to-b</Link>
        <Routes>
          <Route path='/scheduled/:job_id' element={<TaskDetailPage />} />
        </Routes>
      </MemoryRouter>
    );

    expect(await screen.findByRole('heading', { name: 'JOB-A' })).toBeInTheDocument();
    fireEvent.click(screen.getAllByRole('switch')[0]);
    expect(updateJobInvokeMock).toHaveBeenCalledWith({ job_id: 'job-a', updates: { enabled: false } });

    fireEvent.click(screen.getByText('switch-to-b'));
    expect(await screen.findByRole('heading', { name: 'JOB-B' })).toBeInTheDocument();
    const callsBeforePutAResolves = getJobInvokeMock.mock.calls.length;

    await act(async () => {
      putA.resolve({ ...jobA, enabled: false });
      await putA.promise;
    });

    expect(getJobInvokeMock).toHaveBeenCalledTimes(callsBeforePutAResolves);
    expect(screen.getByRole('heading', { name: 'JOB-B' })).toBeInTheDocument();
    expect(screen.queryByRole('heading', { name: 'JOB-A' })).not.toBeInTheDocument();

    fireEvent.click(screen.getAllByRole('switch')[0]);
    await waitFor(() => expect(updateJobInvokeMock).toHaveBeenCalledTimes(2));
    expect(updateJobInvokeMock).toHaveBeenLastCalledWith({ job_id: 'job-b', updates: { enabled: false } });
  });

  it('ignores delayed batch history delete finally callback after switching route from job-a to job-b', async () => {
    const jobA = job({ id: 'job-a', name: 'JOB-A', enabled: true });
    const jobB = job({ id: 'job-b', name: 'JOB-B', enabled: true });
    const removeConvA = deferred<boolean>();
    const refetchMock = vi.fn().mockResolvedValue(undefined);
    useCronJobConversationsMock.mockImplementation((id?: string) => ({
      conversations:
        id === 'job-a'
          ? [conversation({ id: 'conv-a-1', name: 'Run A1' })]
          : [conversation({ id: 'conv-b-1', name: 'Run B1' })],
      refetch: refetchMock,
    }));
    getJobInvokeMock.mockImplementation(async ({ job_id }: { job_id: string }) => (job_id === 'job-a' ? jobA : jobB));
    removeConversationInvokeMock.mockReturnValueOnce(removeConvA.promise);

    render(
      <MemoryRouter initialEntries={['/scheduled/job-a']}>
        <Link to='/scheduled/job-b'>switch-to-b</Link>
        <Routes>
          <Route path='/scheduled/:job_id' element={<TaskDetailPage />} />
        </Routes>
      </MemoryRouter>
    );

    expect(await screen.findByRole('heading', { name: 'JOB-A' })).toBeInTheDocument();
    fireEvent.click(await screen.findByText('conversation.history.batchManage'));
    fireEvent.click(screen.getByText('conversation.history.selectAll'));
    const batchDeleteButton = screen.getByText('conversation.history.batchDelete').closest('button');
    await waitFor(() => expect(batchDeleteButton).not.toBeDisabled());
    fireEvent.click(batchDeleteButton!);
    await waitFor(() => expect(removeConversationInvokeMock).toHaveBeenCalledWith({ id: 'conv-a-1' }));

    fireEvent.click(screen.getByText('switch-to-b'));
    expect(await screen.findByRole('heading', { name: 'JOB-B' })).toBeInTheDocument();
    const callsBeforeDeleteResolves = getJobInvokeMock.mock.calls.length;

    await act(async () => {
      removeConvA.resolve(true);
      await removeConvA.promise;
    });

    expect(getJobInvokeMock).toHaveBeenCalledTimes(callsBeforeDeleteResolves);
    expect(screen.getByRole('heading', { name: 'JOB-B' })).toBeInTheDocument();
    expect(screen.queryByRole('heading', { name: 'JOB-A' })).not.toBeInTheDocument();
  });

  it('preserves unsaved edit dialog draft during onJobUpdated and realtime reconnect refreshes', async () => {
    const initial = job({
      id: 'job-1',
      name: 'JOB-INITIAL',
      delivery: deliverySnapshot({
        at_ms: 1766448000000,
        status: 'sending',
        partial: false,
        accepted_parts: 0,
        redelivered: false,
      }),
    });
    const reconnected = job({
      id: 'job-1',
      name: 'JOB-RECONNECTED',
      delivery: deliverySnapshot({
        at_ms: 1766448020000,
        status: 'accepted',
        partial: false,
        accepted_parts: 1,
        redelivered: false,
      }),
    });
    getJobInvokeMock.mockResolvedValueOnce(initial).mockResolvedValueOnce(reconnected);

    renderTaskDetail();
    const runButton = await screen.findByText('cron.detail.runNow');
    const actionButtons = runButton.closest('button')!.parentElement!.querySelectorAll('button');
    fireEvent.click(actionButtons[0]);

    const nameInput = (await screen.findByPlaceholderText('cron.page.form.namePlaceholder')) as HTMLInputElement;
    expect(nameInput.value).toBe('JOB-INITIAL');

    fireEvent.change(nameInput, { target: { value: 'draftName' } });
    expect(nameInput.value).toBe('draftName');

    act(() => {
      onJobUpdatedHandler?.(
        job({
          id: 'job-1',
          name: 'JOB-UPDATED',
          delivery: deliverySnapshot({
            at_ms: 1766448010000,
            status: 'failed',
            reason: 'not_running',
            partial: false,
            accepted_parts: 0,
            redelivered: false,
          }),
        })
      );
    });
    expect(await screen.findByRole('heading', { name: 'JOB-UPDATED' })).toBeInTheDocument();
    expect(nameInput.value).toBe('draftName');

    act(() => {
      onRealtimeReconnectedHandler?.({ timestamp: Date.now() });
    });
    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledTimes(2));
    expect(await screen.findByRole('heading', { name: 'JOB-RECONNECTED' })).toBeInTheDocument();
    expect(nameInput.value).toBe('draftName');

    // Close and reopen: should load the latest background-refreshed job snapshot.
    fireEvent.click(screen.getByText('cron.page.cancel'));
    await waitFor(() =>
      expect(screen.queryByPlaceholderText('cron.page.form.namePlaceholder')).not.toBeInTheDocument()
    );
    fireEvent.click(actionButtons[0]);
    const reopenedInput = (await screen.findByPlaceholderText('cron.page.form.namePlaceholder')) as HTMLInputElement;
    expect(reopenedInput.value).toBe('JOB-RECONNECTED');
  });

  it('renders English delivery block without claiming redelivered or delivered for retry attempts', async () => {
    const enCron = JSON.parse(
      fs.readFileSync(
        path.resolve(process.cwd(), 'packages/desktop/src/renderer/services/i18n/locales/en-US/cron.json'),
        'utf8'
      )
    ) as Record<string, unknown>;
    mockTranslate = createLocaleTranslator(enCron);

    const { unmount } = renderTaskDetail();
    await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledTimes(1));

    act(() => {
      onJobUpdatedHandler?.(
        job({
          delivery: deliverySnapshot({
            at_ms: 1766448000000,
            status: 'accepted',
            partial: false,
            accepted_parts: 1,
            redelivered: true,
          }),
        })
      );
    });
    let section = screen.getByTestId('task-detail-weixin-delivery');
    expect(section.textContent).toContain('Accepted by WeChat (check phone for receipt)');
    expect(section.textContent).toContain('Retry attempt');
    expect(section.textContent).not.toMatch(/\bredelivered\b/i);
    expect(section.textContent).not.toMatch(/\bdelivered\b/i);

    act(() => {
      onJobUpdatedHandler?.(
        job({
          delivery: deliverySnapshot({
            at_ms: 1766448010000,
            status: 'failed',
            reason: 'rejected',
            http_status: 200,
            code: -2,
            partial: false,
            accepted_parts: 0,
            redelivered: true,
          }),
        })
      );
    });
    section = screen.getByTestId('task-detail-weixin-delivery');
    expect(section.textContent).toContain('Send failed');
    expect(section.textContent).toContain('Retry attempt');
    expect(section.textContent).not.toMatch(/\bredelivered\b/i);
    expect(section.textContent).not.toMatch(/\bdelivered\b/i);
    unmount();
  });

  it('hides pending retry hint once waiting_until_ms has expired while keeping the receipt', async () => {
    const fixedNow = 1797996000000;
    const nowSpy = vi.spyOn(Date, 'now').mockReturnValue(fixedNow);
    try {
      const { unmount } = renderTaskDetail();
      await waitFor(() => expect(getJobInvokeMock).toHaveBeenCalledTimes(1));

      act(() => {
        onJobUpdatedHandler?.(
          job({
            delivery: deliverySnapshot({
              at_ms: fixedNow - 60_000,
              status: 'failed',
              reason: 'not_running',
              partial: false,
              accepted_parts: 0,
              redelivered: false,
              waiting_until_ms: fixedNow + 60_000,
            }),
          })
        );
      });
      let section = screen.getByTestId('task-detail-weixin-delivery');
      expect(section.textContent).toContain('cron.delivery.waitingRetryUntil');

      act(() => {
        onJobUpdatedHandler?.(
          job({
            delivery: deliverySnapshot({
              at_ms: fixedNow - 60_000,
              status: 'failed',
              reason: 'not_running',
              partial: false,
              accepted_parts: 0,
              redelivered: false,
              waiting_until_ms: fixedNow,
            }),
          })
        );
      });
      section = screen.getByTestId('task-detail-weixin-delivery');
      expect(within(section).getByText('cron.delivery.status.failed')).toBeInTheDocument();
      expect(within(section).getByText('cron.delivery.reason.not_running')).toBeInTheDocument();
      expect(section.textContent).not.toContain('cron.delivery.waitingRetryUntil');

      act(() => {
        onJobUpdatedHandler?.(
          job({
            delivery: deliverySnapshot({
              at_ms: fixedNow - 60_000,
              status: 'failed',
              reason: 'not_running',
              partial: false,
              accepted_parts: 0,
              redelivered: false,
              waiting_until_ms: fixedNow - 1,
            }),
          })
        );
      });
      section = screen.getByTestId('task-detail-weixin-delivery');
      expect(within(section).getByText('cron.delivery.status.failed')).toBeInTheDocument();
      expect(section.textContent).not.toContain('cron.delivery.waitingRetryUntil');
      unmount();
    } finally {
      nowSpy.mockRestore();
    }
  });
});

function createLocaleTranslator(cronLocale: Record<string, unknown>) {
  return (key: string, options?: Record<string, unknown>): string => {
    const stripped = key.startsWith('cron.') ? key.slice('cron.'.length) : key;
    const parts = stripped.split('.');
    let current: unknown = cronLocale;
    for (const part of parts) {
      if (current && typeof current === 'object' && part in (current as Record<string, unknown>)) {
        current = (current as Record<string, unknown>)[part];
      } else {
        return key;
      }
    }
    if (typeof current !== 'string') return key;
    if (!options) return current;
    return current.replace(/\{\{(\w+)\}\}/g, (_match, name: string) => String(options[name] ?? ''));
  };
}

function renderTaskDetail() {
  return render(
    <MemoryRouter initialEntries={['/scheduled/job-1']}>
      <Routes>
        <Route path='/scheduled/:job_id' element={<TaskDetailPage />} />
      </Routes>
    </MemoryRouter>
  );
}

function deliverySnapshot(last: NonNullable<ICronDelivery['last']>): ICronDelivery {
  return {
    channel: 'weixin',
    user_id: 'auth-row-1',
    last,
  };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function flattenLeafKeys(obj: Record<string, unknown>, prefix = ''): string[] {
  const keys: string[] = [];
  for (const [key, value] of Object.entries(obj)) {
    const fullKey = prefix ? `${prefix}.${key}` : key;
    if (value && typeof value === 'object' && !Array.isArray(value)) {
      keys.push(...flattenLeafKeys(value as Record<string, unknown>, fullKey));
    } else {
      keys.push(fullKey);
    }
  }
  return keys.toSorted();
}

function conversation(overrides?: Partial<TChatConversation>): TChatConversation {
  return {
    id: 'conv-1',
    type: 'acp',
    name: 'Cron run',
    created_at: 1,
    updated_at: 1,
    extra: {},
    ...overrides,
  } as TChatConversation;
}

function job(overrides?: Partial<ICronJob>): ICronJob {
  const metadataOverrides = overrides?.metadata;
  const { agent_config: agentConfigOverrides, ...metadataRestOverrides } = metadataOverrides ?? {};
  const targetOverrides = overrides?.target;
  const { payload: payloadOverrides, ...targetRestOverrides } = targetOverrides ?? {};

  return {
    id: 'job-1',
    name: '问好',
    description: '想我问好',
    enabled: false,
    schedule: {
      kind: 'cron',
      expr: '0 10 * * *',
      timezone: 'Asia/Shanghai',
      description: '每天10点向我问好',
    },
    ...overrides,
    metadata: {
      created_at_ms: 1,
      updated_at_ms: 1,
      next_run_at_ms: 1,
      last_run_at_ms: undefined,
      status: 'paused',
      agent_type: 'acp',
      ...metadataRestOverrides,
      agent_config: {
        backend: 'codex',
        name: '问好助手',
        is_preset: true,
        assistant_id: 'assistant-1',
        preset_agent_type: 'codex',
        ...agentConfigOverrides,
      },
    },
    target: {
      execution_mode: 'new_conversation',
      ...targetRestOverrides,
      payload: {
        text: '每天10点向我问好',
        ...payloadOverrides,
      },
    },
    state: {
      next_run_at_ms: 1,
      last_run_at_ms: undefined,
      run_count: 0,
      retry_count: 0,
      max_retries: 0,
      ...overrides?.state,
    },
  } as ICronJob;
}

function assistants(): Assistant[] {
  return [
    {
      id: 'assistant-1',
      source: 'user',
      name: '问好助手',
      name_i18n: {},
      description_i18n: {},
      avatar: 'data:image/svg+xml;base64,assistant-avatar',
      enabled: true,
      sort_order: 0,
      preset_agent_type: 'codex',
      enabled_skills: [],
      custom_skill_names: [],
      disabled_builtin_skills: [],
      context_i18n: {},
      prompts: [],
      prompts_i18n: {},
      models: [],
    },
  ];
}
