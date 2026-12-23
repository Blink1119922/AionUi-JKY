import { describe, expect, it, vi } from 'vitest';
import { parseDeepLinkUrl } from '@process/utils/deepLink';
import { buildNavigationLink, parseNavigationLink } from '@renderer/utils/deepLink';

vi.mock('@/common', () => ({ ipcBridge: {} }));
const base = 'https://example.org/app/?token=secret#/guid';
describe('navigation links', () => {
  it.each(['team', 'conversation'] as const)('round trips %s through desktop and WebUI', (type) => {
    const id = 'abc-12_X';
    const route = '/' + type + '/' + id;
    const desktop = buildNavigationLink(type, id);
    expect(desktop).toBe('aionui://navigate?route=' + encodeURIComponent(route));
    expect(parseDeepLinkUrl(desktop)).toEqual({ action: 'navigate', params: { route } });
    expect(parseNavigationLink(desktop)).toEqual({ type, id, route });
    const web = buildNavigationLink(type, id, base);
    expect(web).toBe('https://example.org/app/#' + route);
    expect(parseNavigationLink(web, base)).toEqual({ type, id, route });
    expect(parseNavigationLink(web, 'https://other.org/app/')).toBeNull();
  });
  it.each([
    'aionui://add-provider?route=/team/a',
    'aionui://navigate?route=/settings/model',
    'aionui://navigate?route=/team/..',
    'aionui://navigate?route=/team/x%252Fy',
    'aionui://navigate?route=/team/a&route=/team/b',
    'aionui://navigate?route=/team/x&data=abc',
    'aionui://navigate?route=/conversation/x%23foo',
    'aionui://navigate?route=/team/x/y',
  ])('rejects %s', (link) => {
    expect(parseNavigationLink(link, base)).toBeNull();
  });
  it('rejects invalid ids', () => expect(() => buildNavigationLink('team', 'bad/id')).toThrow());
});
