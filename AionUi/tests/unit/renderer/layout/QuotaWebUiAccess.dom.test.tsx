/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React from 'react';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string) => key,
    i18n: { language: 'zh-CN', resolvedLanguage: 'zh-CN' },
  }),
}));

vi.mock('@icon-park/react', async () => {
  const ReactModule = await vi.importActual<typeof import('react')>('react');
  const icon = (name: string) =>
    function MockIcon(props: Record<string, unknown>) {
      return ReactModule.createElement('span', { ...props, 'data-mock-icon': name });
    };
  return {
    ArrowCircleLeft: icon('ArrowCircleLeft'),
    ChartPie: icon('ChartPie'),
    CloseOne: icon('CloseOne'),
    Moon: icon('Moon'),
    SettingTwo: icon('SettingTwo'),
    SunOne: icon('SunOne'),
  };
});

vi.mock('@arco-design/web-react', async () => {
  const ReactModule = await vi.importActual<typeof import('react')>('react');
  const { Popover } = await vi.importActual<typeof import('@arco-design/web-react')>('@arco-design/web-react');
  return {
    Popover,
    Button: ({
      children,
      onClick,
      ...rest
    }: React.ButtonHTMLAttributes<HTMLButtonElement> & { type?: string; size?: string }) =>
      ReactModule.createElement('button', { ...rest, type: 'button', onClick }, children),
    Tooltip: ({ children }: { children?: React.ReactNode }) =>
      ReactModule.createElement(ReactModule.Fragment, null, children),
  };
});

vi.mock('@renderer/pages/conversation/Preview/context/PreviewContext', () => ({
  usePreviewContext: () => ({
    closePreview: vi.fn(),
    clearPreviewForScope: vi.fn(),
  }),
}));

vi.mock('@renderer/hooks/context/AuthContext', () => ({
  useAuth: () => ({
    status: 'authenticated',
    user: { id: 'admin', username: 'admin' },
    logout: vi.fn(),
  }),
}));

vi.mock('@renderer/hooks/context/LayoutContext', () => ({
  useLayoutContext: () => ({ isMobile: false }),
}));

vi.mock('@renderer/hooks/context/ThemeContext', () => ({
  useThemeContext: () => ({ theme: 'light', setTheme: vi.fn(), fontScale: 1 }),
}));

vi.mock('@/renderer/hooks/system/useCrossSessionRateLimitNotice', () => ({
  useCrossSessionRateLimitNotice: () => {},
}));

vi.mock('@renderer/components/layout/AppLoader', () => ({
  default: () => <div data-testid='app-loader' />,
}));

vi.mock('@renderer/components/layout/DocumentTitle', () => ({
  default: () => null,
}));

vi.mock('@renderer/components/layout/Sider/SiderNav', () => ({
  SiderToolbar: () => null,
  SiderSearchEntry: () => null,
  SiderScheduledEntry: () => null,
  SiderBackgroundTasksEntry: () => null,
  SiderAssistantEntry: () => null,
}));

vi.mock('@renderer/pages/conversation/GroupedHistory', () => ({
  default: () => <div data-testid='grouped-history' />,
}));

vi.mock('@renderer/components/layout/Sider/TeamSiderSection', () => ({
  default: () => null,
}));

vi.mock('@renderer/pages/guid', () => ({
  default: () => <div data-testid='guid-page'>Guid Page</div>,
}));

vi.mock('@renderer/pages/quota', () => ({
  default: () => <div data-testid='quota-page'>Quota Page</div>,
}));

import { MemoryRouter, Outlet } from 'react-router-dom';
import Sider from '@renderer/components/layout/Sider';
import PanelRoute from '@renderer/components/layout/Router';

describe('WebUI quota entry and route without window.electronAPI', () => {
  const originalElectronApi = window.electronAPI;

  beforeEach(() => {
    delete (window as { electronAPI?: unknown }).electronAPI;
  });

  afterEach(() => {
    cleanup();
    window.electronAPI = originalElectronApi;
    window.location.hash = '';
  });

  it('renders the quota button in Sider footer when window.electronAPI is undefined', async () => {
    render(
      <MemoryRouter initialEntries={['/guid']}>
        <Sider />
      </MemoryRouter>
    );

    await screen.findByTestId('grouped-history');
    const quotaButton = screen.getByRole('button', { name: 'common.quota.title' });
    expect(quotaButton).toBeVisible();
    fireEvent.click(quotaButton);
    expect(screen.getByRole('button', { name: 'common.quota.title' })).toHaveAttribute('aria-current', 'page');
  });

  it('renders QuotaPage at #/quota instead of redirecting to /guid when window.electronAPI is undefined', async () => {
    window.location.hash = '#/quota';
    render(<PanelRoute layout={<Outlet />} />);

    expect(await screen.findByTestId('quota-page')).toBeVisible();
    expect(screen.queryByTestId('guid-page')).toBeNull();
  });
});
