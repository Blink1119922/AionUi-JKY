import React, { StrictMode } from 'react';
import { render, screen, fireEvent } from '@testing-library/react';
import { describe, expect, it, vi, beforeEach } from 'vitest';
import { MemoryRouter, Routes, Route } from 'react-router-dom';
import { SWRConfig } from 'swr';
import { BackendHttpError } from '@/common/adapter/httpBridge';
import TeamIndex from '@renderer/pages/team';

const { get, warning } = vi.hoisted(() => ({ get: vi.fn(), warning: vi.fn() }));
vi.mock('@/common', () => ({ ipcBridge: { team: { get: { invoke: get } } } }));
vi.mock('@arco-design/web-react', () => ({ Message: { warning }, Spin: () => <span>loading</span>, Button: 'button' }));
vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock('@renderer/pages/team/TeamPage', () => ({ default: () => <span>team page</span> }));
function openTeam(cached = false) {
  return render(
    <StrictMode>
      <SWRConfig
        value={{
          provider: () => new Map(),
          dedupingInterval: 0,
          shouldRetryOnError: false,
          fallback: cached ? { 'team/t1': { id: 't1' } } : {},
        }}
      >
        <MemoryRouter initialEntries={['/team/t1']}>
          <Routes>
            <Route path='/team/:id' element={<TeamIndex />} />
            <Route path='/guid' element={<span>home</span>} />
          </Routes>
        </MemoryRouter>
      </SWRConfig>
    </StrictMode>
  );
}
describe('team link fallback', () => {
  beforeEach(() => {
    get.mockReset();
    warning.mockClear();
  });
  it.each([null, 403, 404])('warns once and returns home for %s', async (status) => {
    if (status) get.mockRejectedValue(new BackendHttpError({ method: 'GET', path: '/api/teams/t1', status, body: {} }));
    else get.mockResolvedValue(null);
    openTeam();
    expect(screen.getByText('loading')).toBeInTheDocument();
    expect(await screen.findByText('home')).toBeInTheDocument();
    expect(warning).toHaveBeenCalledExactlyOnceWith('team.notFound');
  });
  it.each([403, 404])('invalidates a cached team on %i', async (status) => {
    get.mockRejectedValue(new BackendHttpError({ method: 'GET', path: '/api/teams/t1', status, body: {} }));
    openTeam(true);
    expect(await screen.findByText('home')).toBeInTheDocument();
    expect(screen.queryByText('team page')).toBeNull();
    expect(warning).toHaveBeenCalledExactlyOnceWith('team.notFound');
  });
  it('lets the user retry transient errors', async () => {
    get.mockRejectedValueOnce(new Error('offline')).mockResolvedValue({ id: 't1' });
    openTeam();
    fireEvent.click(await screen.findByText('common.retry'));
    expect(await screen.findByText('team page')).toBeInTheDocument();
    expect(warning).not.toHaveBeenCalled();
  });
  it('preserves cached teams during failed refresh', async () => {
    get.mockRejectedValue(new Error('offline'));
    openTeam(true);
    expect(await screen.findByText('team page')).toBeInTheDocument();
    expect(warning).not.toHaveBeenCalled();
  });
});
