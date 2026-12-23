import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { promises as fs } from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import type { AddressInfo } from 'node:net';
import type { Duplex } from 'node:stream';
import { startStaticServer, type StaticServerHandle } from './static-server.js';

const SESSION_COOKIES = [
  'aionui-session=local-access; Path=/; HttpOnly',
  'aionui-refresh=local-refresh; Path=/api/auth/refresh; HttpOnly',
];
const WS_UPGRADE_REQUEST = 'GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n';

function fetchFromWebHost(url: string, options?: RequestInit): Promise<Response> {
  const headers = new Headers(options?.headers);
  headers.set('connection', 'close');
  return fetch(url, { ...options, headers });
}

async function mkRendererFixture(): Promise<string> {
  const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'ws-static-'));
  await fs.writeFile(path.join(dir, 'index.html'), '<!doctype html><title>root</title>');
  await fs.mkdir(path.join(dir, 'assets'));
  await fs.writeFile(path.join(dir, 'assets', 'main.js'), 'console.log("hi")');
  return dir;
}

async function startMockBackend(
  handler: (req: http.IncomingMessage, res: http.ServerResponse) => void,
  upgrade?: (req: http.IncomingMessage, socket: Duplex) => void
): Promise<{ port: number; close: () => Promise<void> }> {
  const server = http.createServer(handler);
  if (upgrade) server.on('upgrade', upgrade);
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', () => resolve()));
  const port = (server.address() as AddressInfo).port;
  return {
    port,
    close: () => new Promise<void>((r) => server.close(() => r())),
  };
}

async function startMockTcpBackend(
  onConnection: (socket: net.Socket) => void
): Promise<{ port: number; close: () => Promise<void> }> {
  const server = net.createServer({ allowHalfOpen: true }, onConnection);
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  return {
    port: (server.address() as AddressInfo).port,
    close: () => new Promise<void>((resolve) => server.close(() => resolve())),
  };
}

describe('static-server', () => {
  let handle: StaticServerHandle | null = null;
  let stopBackend: (() => Promise<void>) | null = null;
  let staticDir = '';

  beforeEach(async () => {
    staticDir = await mkRendererFixture();
  });

  afterEach(async () => {
    if (handle) {
      await handle.stop();
      handle = null;
    }
    if (stopBackend) {
      await stopBackend();
      stopBackend = null;
    }
    await fs.rm(staticDir, { recursive: true, force: true });
  });

  it('serves static index.html at /', async () => {
    const backend = await startMockBackend((_req, res) => res.end('nope'));
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });
    const r = await fetchFromWebHost(`${handle.localUrl}/`);
    expect(r.status).toBe(200);
    const text = await r.text();
    expect(text).toContain('<title>root</title>');
  });

  it('SPA fallback: /chat/123 returns index.html', async () => {
    const backend = await startMockBackend((_req, res) => res.end('nope'));
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });
    const r = await fetchFromWebHost(`${handle.localUrl}/chat/123`);
    expect(r.status).toBe(200);
    expect(await r.text()).toContain('<title>root</title>');
  });

  it('static asset /assets/main.js served', async () => {
    const backend = await startMockBackend((_req, res) => res.end('nope'));
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });
    const r = await fetchFromWebHost(`${handle.localUrl}/assets/main.js`);
    expect(r.status).toBe(200);
    expect(await r.text()).toContain('hi');
  });

  it('/api/* reverse-proxies to backend and stamps x-aionui-proxy: web-host', async () => {
    const backend = await startMockBackend((req, res) => {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          path: req.url,
          method: req.method,
          proxyHeader: req.headers['x-aionui-proxy'],
          hostHeader: req.headers.host,
        })
      );
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });
    const r = await fetchFromWebHost(`${handle.localUrl}/api/quota`);
    expect(r.status).toBe(200);
    const json = (await r.json()) as {
      path: string;
      method: string;
      proxyHeader?: string;
      hostHeader?: string;
    };
    expect(json.path).toBe('/api/quota');
    expect(json.proxyHeader).toBe('web-host');
    expect(json.hostHeader).toBe(`127.0.0.1:${backend.port}`);
  });

  it('overwrites any client-spoofed X-AionUi-Proxy header when forwarding to backend', async () => {
    const backend = await startMockBackend((req, res) => {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          proxyHeader: req.headers['x-aionui-proxy'],
          rawHeaders: req.rawHeaders,
        })
      );
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });
    const r = await fetchFromWebHost(`${handle.localUrl}/api/quota/accounts/switch`, {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        'X-AionUi-Proxy': 'desktop-spoof',
      },
      body: JSON.stringify({ provider: 'antigravity', accountKey: 'abc' }),
    });
    expect(r.status).toBe(200);
    const json = (await r.json()) as { proxyHeader?: string; rawHeaders: string[] };
    expect(json.proxyHeader).toBe('web-host');
    expect(json.rawHeaders).not.toContain('desktop-spoof');
  });

  it('/login reverse-proxies to backend (no local handler)', async () => {
    const backend = await startMockBackend((req, res) => {
      if (req.url === '/login' && req.method === 'POST') {
        res.writeHead(200, {
          'content-type': 'application/json',
          'set-cookie': 'aionui-session=backend-token; Path=/; HttpOnly',
        });
        res.end(JSON.stringify({ success: true, proxied: true }));
        return;
      }
      res.writeHead(404).end();
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });

    const r = await fetchFromWebHost(`${handle.localUrl}/login`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ username: 'admin', password: 'anything' }),
    });
    expect(r.status).toBe(200);
    expect(r.headers.get('set-cookie')).toMatch(/aionui-session=backend-token/);
    const json = (await r.json()) as { proxied: boolean };
    expect(json.proxied).toBe(true);
  });

  it('/api/auth/user reverse-proxies to backend (no local handler)', async () => {
    const backend = await startMockBackend((req, res) => {
      if (req.url === '/api/auth/user' && req.method === 'GET') {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ success: true, user: { username: 'from-backend', id: 'from-backend' } }));
        return;
      }
      res.writeHead(404).end();
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });

    const r = await fetchFromWebHost(`${handle.localUrl}/api/auth/user`);
    expect(r.status).toBe(200);
    const json = (await r.json()) as { user: { username: string } };
    expect(json.user.username).toBe('from-backend');
  });

  it('/logout reverse-proxies to backend (no local handler)', async () => {
    const backend = await startMockBackend((req, res) => {
      if (req.url === '/logout' && req.method === 'POST') {
        res.writeHead(200, {
          'content-type': 'application/json',
          'set-cookie': 'aionui-session=; Path=/; Max-Age=0',
        });
        res.end(JSON.stringify({ success: true, proxied: true }));
        return;
      }
      res.writeHead(404).end();
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });

    const r = await fetchFromWebHost(`${handle.localUrl}/logout`, { method: 'POST' });
    expect(r.status).toBe(200);
    expect(r.headers.get('set-cookie')).toMatch(/Max-Age=0/);
  });

  it('/api proxy returns 502 when backend unreachable', async () => {
    // allocate a port then free it
    const placeholder = await startMockBackend((_req, res) => res.end());
    const freePort = placeholder.port;
    await placeholder.close();

    handle = await startStaticServer({ staticDir, backendPort: freePort, port: 0 });
    const r = await fetchFromWebHost(`${handle.localUrl}/api/anything`);
    expect(r.status).toBe(502);
  });

  it.each([
    '/api/webui',
    '/api/webui/auto-session?first=1',
    '/api/%77ebui/auto-session',
    '/api%2fwebui%2fauto-session',
    '/api/example%2f..%2fwebui/auto-session',
    '/api//webui/auto-session',
  ])('rejects the private route %s before proxying', async (url) => {
    const reachedBackend = vi.fn();
    const backend = await startMockBackend((req, res) => {
      reachedBackend(req.url);
      res.end('private route');
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });

    const response = await fetchFromWebHost(`${handle.localUrl}${url}`, { method: 'POST' });
    expect(response.status).toBe(403);
    expect(await response.json()).toEqual({ error: 'FORBIDDEN' });
    expect(reachedBackend).not.toHaveBeenCalled();
  });

  it.each(['/', '/api/auth/user', '/api/quota'])('starts a local session on a first visit to %s', async (url) => {
    const mint = vi.fn();
    const backend = await startMockBackend((req, res) => {
      if (req.url === '/api/webui/auto-session') {
        mint(req.method, req.headers['x-aionui-proxy'], req.headers.origin);
        res.writeHead(200, { 'set-cookie': SESSION_COOKIES }).end('{}');
      } else if (req.headers.cookie === 'theme=dark; aionui-session=local-access; aionui-refresh=local-refresh') {
        res.writeHead(200).end('owner');
      } else {
        res.writeHead(401).end();
      }
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });

    const response = await fetchFromWebHost(`${handle.localUrl}${url}`, {
      headers: { cookie: 'theme=dark; aionui-refresh=old-refresh', origin: handle.localUrl },
    });
    expect(response.status).toBe(200);
    expect(response.headers.getSetCookie()).toEqual(SESSION_COOKIES);
    expect(await response.text()).toContain(url === '/' ? '<title>root</title>' : 'owner');
    expect(mint.mock.calls).toEqual([['POST', undefined, undefined]]);
  });

  it.each([200, 401])('retries an expired user session only once when the retry returns %s', async (retryStatus) => {
    const requests: (string | undefined)[] = [];
    const backend = await startMockBackend((req, res) => {
      requests.push(req.headers.cookie);
      if (req.url === '/api/webui/auto-session') {
        res.writeHead(200, { 'set-cookie': SESSION_COOKIES }).end('{}');
      } else {
        res.writeHead(req.headers.cookie?.includes('aionui-session=local-access') ? retryStatus : 401).end();
      }
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });

    const oldCookies = 'aionui-session=expired; theme=dark; aionui-refresh=old-refresh';
    const response = await fetchFromWebHost(`${handle.localUrl}/api/auth/user?source=web`, {
      headers: { cookie: oldCookies },
    });
    expect(response.status).toBe(retryStatus);
    expect(response.headers.getSetCookie()).toEqual(SESSION_COOKIES);
    expect(requests).toEqual([
      oldCookies,
      undefined,
      'theme=dark; aionui-session=local-access; aionui-refresh=local-refresh',
    ]);
  });

  it.each([
    '/api/background-tasks/summary',
    '/api/background-tasks/status?force=1',
    '/api/background-tasks/tasks/aionui_cli_auto_update',
    '/api/quota',
    '/api/quota/accounts',
  ])('renews a rejected local owner session once on GET %s', async (url) => {
    const requests: Array<{ url?: string; cookie?: string }> = [];
    const backend = await startMockBackend((req, res) => {
      requests.push({ url: req.url, cookie: req.headers.cookie });
      if (req.url === '/api/webui/auto-session') {
        res.writeHead(200, { 'set-cookie': SESSION_COOKIES }).end('{}');
      } else if (req.headers.cookie === 'theme=dark; aionui-session=local-access; aionui-refresh=local-refresh') {
        res.writeHead(200, { 'content-type': 'application/json' }).end(JSON.stringify({ ok: true, url: req.url }));
      } else {
        res.writeHead(401, { 'content-type': 'application/json' }).end(JSON.stringify({ code: 'UNAUTHORIZED' }));
      }
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });

    const oldCookies = 'aionui-session=legacy-aionpro; theme=dark; aionui-refresh=old-refresh';
    const response = await fetchFromWebHost(`${handle.localUrl}${url}`, {
      headers: { cookie: oldCookies },
    });
    expect(response.status).toBe(200);
    expect(response.headers.getSetCookie()).toEqual(SESSION_COOKIES);
    expect(response.headers.get('cache-control')).toBe('no-store');
    expect(await response.json()).toEqual({ ok: true, url });
    expect(requests).toEqual([
      { url, cookie: oldCookies },
      { url: '/api/webui/auto-session', cookie: undefined },
      { url, cookie: 'theme=dark; aionui-session=local-access; aionui-refresh=local-refresh' },
    ]);
  });

  it.each([
    { method: 'POST', url: '/api/background-tasks/refresh' },
    { method: 'POST', url: '/api/quota/refresh' },
    { method: 'GET', url: '/api/background-tasks-preview' },
    { method: 'GET', url: '/api/quota-preview' },
  ])('does not auto-renew on 401 for $method $url', async ({ method, url }) => {
    const mint = vi.fn();
    const backend = await startMockBackend((req, res) => {
      if (req.url === '/api/webui/auto-session') {
        mint();
        res.writeHead(200, { 'set-cookie': SESSION_COOKIES }).end('{}');
      } else {
        res.writeHead(401, { 'content-type': 'application/json' }).end(JSON.stringify({ code: 'UNAUTHORIZED' }));
      }
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });

    const response = await fetchFromWebHost(`${handle.localUrl}${url}`, {
      method,
      headers: { cookie: 'aionui-session=legacy-aionpro' },
    });
    expect(response.status).toBe(401);
    expect(response.headers.getSetCookie()).toEqual([]);
    expect(mint).not.toHaveBeenCalled();
  });

  it.each(['/api/background-tasks/summary', '/api/quota'])(
    'stops after one retry when renewed GET %s still returns 401 and preserves 401 when minting returns 403',
    async (url) => {
      let autoSessionStatus = 200;
      const requests: Array<{ url?: string; cookie?: string }> = [];
      const backend = await startMockBackend((req, res) => {
        requests.push({ url: req.url, cookie: req.headers.cookie });
        if (req.url === '/api/webui/auto-session') {
          if (autoSessionStatus === 200) {
            res.writeHead(200, { 'set-cookie': SESSION_COOKIES }).end('{}');
          } else {
            res.writeHead(autoSessionStatus).end();
          }
        } else {
          res.writeHead(401, { 'content-type': 'application/json' }).end(JSON.stringify({ code: 'UNAUTHORIZED' }));
        }
      });
      stopBackend = backend.close;
      handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });

      const retry401 = await fetchFromWebHost(`${handle.localUrl}${url}`, {
        headers: { cookie: 'aionui-session=legacy-aionpro' },
      });
      expect(retry401.status).toBe(401);
      expect(requests).toEqual([
        { url, cookie: 'aionui-session=legacy-aionpro' },
        { url: '/api/webui/auto-session', cookie: undefined },
        { url, cookie: 'aionui-session=local-access; aionui-refresh=local-refresh' },
      ]);

      requests.length = 0;
      autoSessionStatus = 403;
      const nonLocal401 = await fetchFromWebHost(`${handle.localUrl}${url}`, {
        headers: { cookie: 'aionui-session=legacy-aionpro' },
      });
      expect(nonLocal401.status).toBe(401);
      expect(nonLocal401.headers.getSetCookie()).toEqual([]);
      expect(requests).toEqual([
        { url, cookie: 'aionui-session=legacy-aionpro' },
        { url: '/api/webui/auto-session', cookie: undefined },
      ]);
    }
  );

  it('shares one pending auto-session renewal across overlapping stale-cookie owner GET requests', async () => {
    const mint = vi.fn();
    let staleCount = 0;
    let releaseMint: (() => void) | undefined;
    const bothStaleSeen = new Promise<void>((resolve) => {
      releaseMint = resolve;
    });
    const backend = await startMockBackend((req, res) => {
      if (req.url === '/api/webui/auto-session') {
        mint();
        void Promise.race([bothStaleSeen, new Promise<void>((resolve) => setTimeout(resolve, 2000))]).then(() => {
          setTimeout(() => {
            res.writeHead(200, { 'set-cookie': SESSION_COOKIES }).end('{}');
          }, 50);
        });
      } else if (req.headers.cookie?.includes('aionui-session=local-access')) {
        res.writeHead(200).end(req.url);
      } else {
        staleCount += 1;
        res.writeHead(401).end();
        if (staleCount === 2) releaseMint?.();
      }
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });

    const [bg, quota] = await Promise.all([
      fetchFromWebHost(`${handle.localUrl}/api/background-tasks/summary`, {
        headers: { cookie: 'aionui-session=legacy-aionpro' },
      }),
      fetchFromWebHost(`${handle.localUrl}/api/quota`, {
        headers: { cookie: 'aionui-session=legacy-aionpro' },
      }),
    ]);
    expect(bg.status).toBe(200);
    expect(quota.status).toBe(200);
    expect(bg.headers.getSetCookie()).toEqual(SESSION_COOKIES);
    expect(quota.headers.getSetCookie()).toEqual(SESSION_COOKIES);
    expect(mint).toHaveBeenCalledTimes(1);
  });

  it.each([403, 404, 'disconnect'] as const)(
    'preserves the original 401 when session minting returns %s',
    async (result) => {
      const backend = await startMockBackend((req, res) => {
        if (req.url === '/api/webui/auto-session') {
          if (result === 'disconnect') req.socket.destroy();
          else res.writeHead(result).end();
        } else {
          res.writeHead(401).end(req.headers.cookie);
        }
      });
      stopBackend = backend.close;
      handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });

      const url = `${handle.localUrl}/api/auth/user`;
      await Promise.all(
        ['theme=dark', 'aionui-session=expired'].map(async (cookie) => {
          const response = await fetchFromWebHost(url, { headers: { cookie } });
          expect(response.status).toBe(401);
          expect(response.headers.getSetCookie()).toEqual([]);
          expect(await response.text()).toBe(cookie);
        })
      );
    }
  );

  it('skips session minting on static assets and explicit logout', async () => {
    const reachedBackend = vi.fn();
    const backend = await startMockBackend((req, res) => {
      reachedBackend(req.url);
      res.end();
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });

    const asset = await fetchFromWebHost(`${handle.localUrl}/assets/main.js?v=1`);
    const logout = await fetchFromWebHost(`${handle.localUrl}/logout?source=web`, { method: 'POST' });
    expect(asset.headers.getSetCookie()).toEqual([]);
    expect(logout.headers.getSetCookie()).toEqual([]);
    expect(reachedBackend.mock.calls).toEqual([['/logout?source=web']]);
  });

  it('opens a WebSocket with the cookies from the first page visit when remote access is enabled', async () => {
    const receivedConnection = vi.fn();
    const backend = await startMockBackend(
      (req, res) => {
        if (req.method === 'POST' && req.url === '/api/webui/auto-session') {
          res.writeHead(200, { 'set-cookie': SESSION_COOKIES }).end('{}');
        } else {
          res.writeHead(404).end();
        }
      },
      (req, socket) => {
        const connection = req.headers.connection;
        receivedConnection(connection);
        if (req.url === '/ws' && req.headers.cookie === 'aionui-session=local-access') {
          // Hyper replaces the 101 Connection header when the request asks to close.
          const responseConnection = connection?.split(',').some((token) => token.trim().toLowerCase() === 'close')
            ? 'close'
            : 'Upgrade';
          socket.end(
            `HTTP/1.1 101 Switching Protocols\r\nConnection: ${responseConnection}\r\nUpgrade: websocket\r\n\r\n`
          );
        } else {
          socket.end('HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: 0\r\n\r\n');
        }
      }
    );
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0, allowRemote: true });
    const base = handle.networkUrl ?? handle.localUrl;

    const page = await fetchFromWebHost(base);
    expect(page.status).toBe(200);
    expect(page.headers.getSetCookie()).toEqual(SESSION_COOKIES);
    await page.text();
    const sessionCookie = page.headers.getSetCookie()[0].split(';')[0];

    const handshake = await new Promise<{ status?: number; connection?: string }>((resolve, reject) => {
      const request = http.get(`${base}/ws`, {
        headers: {
          cookie: sessionCookie,
          connection: 'Upgrade',
          upgrade: 'websocket',
          'sec-websocket-version': '13',
          'sec-websocket-key': 'dGhlIHNhbXBsZSBub25jZQ==',
        },
      });
      request.on('upgrade', (response, socket) => {
        socket.destroy();
        resolve({ status: response.statusCode, connection: response.headers.connection });
      });
      request.on('response', (response) => {
        response.resume();
        resolve({ status: response.statusCode, connection: response.headers.connection });
      });
      request.on('error', reject);
      request.setTimeout(3000, () => request.destroy(new Error('timeout waiting for WebSocket upgrade')));
    });
    expect(receivedConnection).toHaveBeenCalledExactlyOnceWith('Upgrade');
    expect(handshake).toEqual({ status: 101, connection: 'Upgrade' });
  });

  it.each([
    ['a bare LF in the request line', WS_UPGRADE_REQUEST.replace('\r\n', '\n') + '\r\n'],
    ['a bare LF inside the header block', WS_UPGRADE_REQUEST + 'X-Test: one\nX-Other: two\r\n\r\n'],
    ['a bare LF after CRLF at the end of the headers', WS_UPGRADE_REQUEST + '\n'],
    ['two bare LFs at the end of the headers', WS_UPGRADE_REQUEST.slice(0, -2) + '\n\n'],
    ['a control byte inside a header value', WS_UPGRADE_REQUEST + 'X-Test: one\u0000two\r\n\r\n'],
    ['whitespace before a header colon', WS_UPGRADE_REQUEST + 'X-Test : value\r\n\r\n'],
    ['an HTTP message body', WS_UPGRADE_REQUEST + 'Content-Length: 7\r\n\r\n'],
  ])('keeps an upgrade with %s off the raw backend connection', async (_case, request) => {
    const reachedBackend = vi.fn();
    const backend = await startMockTcpBackend((socket) => {
      reachedBackend();
      socket.resume();
      socket.end('HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n');
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });
    const { port } = handle;

    await new Promise<void>((resolve, reject) => {
      const socket = net.connect({ host: '127.0.0.1', port }, () => socket.write(request));
      socket.resume();
      socket.on('close', () => resolve());
      socket.on('error', reject);
      socket.setTimeout(3000, () => socket.destroy(new Error('timeout waiting for invalid upgrade to close')));
    });
    expect(reachedBackend).not.toHaveBeenCalled();
  });

  it('closes the backend write side on upgrade rejection and relays the response body', async () => {
    const requestHead = WS_UPGRADE_REQUEST + '\r\n';
    const frame = Buffer.from([0x81, 0x80, 1, 2, 3, 4]);
    const received: Buffer[] = [];
    const backend = await startMockTcpBackend((socket) => {
      socket.on('data', (chunk: Buffer) => received.push(chunk));
      socket.once('data', () => {
        socket.write('HTTP/1.1 401 Unauthorized\r\nContent-Length: 7\r\n\r\n');
      });
      socket.once('end', () => socket.end('denied!'));
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });
    const { port } = handle;

    const response = await new Promise<string>((resolve, reject) => {
      const socket = net.connect({ host: '127.0.0.1', port }, () => {
        socket.write(Buffer.concat([Buffer.from(requestHead), frame]));
      });
      let responseText = '';
      socket.setEncoding('ascii').on('data', (chunk: string) => (responseText += chunk));
      socket.on('end', () => resolve(responseText));
      socket.on('error', reject);
      socket.setTimeout(3000, () => socket.destroy(new Error('timeout waiting for upgrade rejection')));
    });

    expect(response).toBe('HTTP/1.1 401 Unauthorized\r\nContent-Length: 7\r\n\r\ndenied!');
    expect(Buffer.concat(received)).toEqual(Buffer.from(requestHead));
  });

  it('forwards buffered and subsequent WebSocket frames in order after the complete 101', async () => {
    const requestHead = WS_UPGRADE_REQUEST + '\r\n';
    const earlyFrame = Buffer.from([0x81, 0x80, 1, 2, 3, 4]);
    const nextFrame = Buffer.from([0x81, 0x80, 5, 6, 7, 8]);
    const responseHead = 'HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n';
    const received: Buffer[] = [];
    let finishHandshake: (() => void) | undefined;
    let receivedBefore101: Buffer | undefined;
    const backend = await startMockTcpBackend((socket) => {
      socket.on('data', (chunk: Buffer) => {
        received.push(chunk);
        const receivedLength = Buffer.concat(received).length;
        if (!finishHandshake && receivedLength >= requestHead.length) {
          finishHandshake = () => socket.write('\r\n');
          socket.write(responseHead);
        }
        if (receivedLength >= requestHead.length + earlyFrame.length + nextFrame.length) socket.end();
      });
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });
    const { port } = handle;

    await new Promise<void>((resolve, reject) => {
      const socket = net.connect({ host: '127.0.0.1', port }, () => {
        socket.write(Buffer.concat([Buffer.from(requestHead), earlyFrame]));
      });
      let response = '';
      socket.setEncoding('ascii').on('data', (chunk: string) => {
        response += chunk;
        if (response === responseHead) {
          receivedBefore101 = Buffer.concat(received);
          finishHandshake?.();
          socket.write(nextFrame);
        }
      });
      socket.on('end', () => resolve());
      socket.on('error', reject);
      socket.setTimeout(3000, () => socket.destroy(new Error('timeout waiting for WebSocket frames')));
    });
    expect(receivedBefore101).toEqual(Buffer.from(requestHead));
    expect(Buffer.concat(received)).toEqual(Buffer.concat([Buffer.from(requestHead), earlyFrame, nextFrame]));
  });

  it('keeps a non-WebSocket STT request on the HTTP proxy', async () => {
    const backend = await startMockBackend((req, res) => {
      if (req.url === '/api/stt/stream') {
        res.writeHead(426).end(req.headers['x-aionui-proxy']);
      } else {
        res.writeHead(403).end();
      }
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });

    const response = await fetchFromWebHost(`${handle.localUrl}/api/stt/stream`);
    expect(response.status).toBe(426);
    expect(await response.text()).toBe('web-host');
  });

  it('shares one pending mint across overlapping first API requests', async () => {
    const mint = vi.fn();
    const backend = await startMockBackend((req, res) => {
      if (req.url === '/api/webui/auto-session') {
        mint();
        res.writeHead(200, { 'set-cookie': SESSION_COOKIES }).end('{}');
      } else {
        res.writeHead(req.headers.cookie?.includes('aionui-session=local-access') ? 200 : 401).end();
      }
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });
    const port = handle.port;

    // Both requests enter the HTTP parser before the loopback POST completes.
    const replies = await new Promise<string>((resolve, reject) => {
      const socket = net.connect({ host: '127.0.0.1', port }, () => {
        socket.write(
          'GET /api/auth/user HTTP/1.1\r\nHost: localhost\r\n\r\n' +
            'GET /api/quota HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n'
        );
      });
      let content = '';
      socket.setEncoding('utf8');
      socket.on('data', (chunk) => {
        content += chunk;
      });
      socket.on('end', () => resolve(content));
      socket.on('error', reject);
      socket.setTimeout(3000, () => socket.destroy(new Error('timeout waiting for both HTTP responses')));
    });
    expect(replies.match(/^HTTP\/1\.1 200 OK$/gm)).toHaveLength(2);
    expect(mint).toHaveBeenCalledTimes(1);
  });

  it('/ws accepts Upgrade across multiple Connection header lines and relays 101', async () => {
    // Mock backend that accepts any WebSocket upgrade and replies with 101.
    // We don't run a real ws protocol — just verify the upgrade response makes
    // it back through the TCP-splice proxy. This is the exact regression path
    // that bun 1.3's http-compat upgrade handler broke.
    const { createHash } = await import('node:crypto');
    const httpMod = await import('node:http');
    const backendServer = httpMod.createServer();
    backendServer.on('upgrade', (req, socket) => {
      const wsKey = (req.headers['sec-websocket-key'] as string) || '';
      const accept = createHash('sha1')
        .update(wsKey + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11')
        .digest('base64');
      socket.write('HTTP/1.1 101 Switching Protocols\r\n');
      socket.write('Upgrade: websocket\r\n');
      socket.write('Connection: Upgrade\r\n');
      socket.write(`Sec-WebSocket-Accept: ${accept}\r\n\r\n`);
      // Send a single 0-length WS text frame as a liveness marker then close.
      socket.write(Buffer.from([0x81, 0x00]));
      socket.end();
    });
    await new Promise<void>((r) => backendServer.listen(0, '127.0.0.1', () => r()));
    stopBackend = () => new Promise<void>((r) => backendServer.close(() => r()));
    const backendPort = (backendServer.address() as { port: number }).port;

    handle = await startStaticServer({ staticDir, backendPort, port: 0 });

    // Speak raw HTTP/1.1 upgrade over a TCP socket against the public listener.
    const { port: publicPort } = handle;
    const status: string = await new Promise((resolve, reject) => {
      const sock = net.connect({ host: '127.0.0.1', port: publicPort }, () => {
        sock.write(
          'GET /ws HTTP/1.1\r\n' +
            `Host: 127.0.0.1:${publicPort}\r\n` +
            'Upgrade: websocket\r\n' +
            'Connection: keep-alive\r\n' +
            'Connection: Upgrade\r\n' +
            'Sec-WebSocket-Version: 13\r\n' +
            'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n' +
            '\r\n'
        );
      });
      let buf = Buffer.alloc(0);
      sock.on('data', (d) => {
        buf = Buffer.concat([buf, d]);
        const headEnd = buf.indexOf('\r\n\r\n');
        if (headEnd >= 0) {
          const firstLine = buf.slice(0, buf.indexOf(0x0a)).toString('ascii');
          sock.destroy();
          resolve(firstLine.trim());
        }
      });
      sock.on('error', reject);
      setTimeout(() => {
        sock.destroy();
        reject(new Error('timeout waiting for 101'));
      }, 3000).unref();
    });
    expect(status).toMatch(/HTTP\/1\.1 101/i);
  });

  it('/api/stt/stream WebSocket upgrade is spliced to backend and 101 is relayed', async () => {
    // Same as /ws test but for STT streaming endpoint.
    const { createHash } = await import('node:crypto');
    const httpMod = await import('node:http');
    const backendServer = httpMod.createServer();
    backendServer.on('upgrade', (req, socket) => {
      const wsKey = (req.headers['sec-websocket-key'] as string) || '';
      const accept = createHash('sha1')
        .update(wsKey + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11')
        .digest('base64');
      socket.write('HTTP/1.1 101 Switching Protocols\r\n');
      socket.write('Upgrade: websocket\r\n');
      socket.write('Connection: Upgrade\r\n');
      socket.write(`Sec-WebSocket-Accept: ${accept}\r\n\r\n`);
      socket.write(Buffer.from([0x81, 0x00]));
      socket.end();
    });
    await new Promise<void>((r) => backendServer.listen(0, '127.0.0.1', () => r()));
    stopBackend = () => new Promise<void>((r) => backendServer.close(() => r()));
    const backendPort = (backendServer.address() as { port: number }).port;

    handle = await startStaticServer({ staticDir, backendPort, port: 0 });

    const { port: publicPort } = handle;
    const status: string = await new Promise((resolve, reject) => {
      const sock = net.connect({ host: '127.0.0.1', port: publicPort }, () => {
        sock.write(
          'GET /api/stt/stream HTTP/1.1\r\n' +
            `Host: 127.0.0.1:${publicPort}\r\n` +
            'Upgrade: websocket\r\n' +
            'Connection: Upgrade\r\n' +
            'Sec-WebSocket-Version: 13\r\n' +
            'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n' +
            '\r\n'
        );
      });
      let buf = Buffer.alloc(0);
      sock.on('data', (d) => {
        buf = Buffer.concat([buf, d]);
        const headEnd = buf.indexOf('\r\n\r\n');
        if (headEnd >= 0) {
          const firstLine = buf.slice(0, buf.indexOf(0x0a)).toString('ascii');
          sock.destroy();
          resolve(firstLine.trim());
        }
      });
      sock.on('error', reject);
      setTimeout(() => {
        sock.destroy();
        reject(new Error('timeout waiting for 101'));
      }, 3000).unref();
    });
    expect(status).toMatch(/HTTP\/1\.1 101/i);
  });

  it('/api/stt/stream with query params is spliced to backend', async () => {
    const { createHash } = await import('node:crypto');
    const httpMod = await import('node:http');
    const backendServer = httpMod.createServer();
    backendServer.on('upgrade', (req, socket) => {
      const wsKey = (req.headers['sec-websocket-key'] as string) || '';
      const accept = createHash('sha1')
        .update(wsKey + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11')
        .digest('base64');
      socket.write('HTTP/1.1 101 Switching Protocols\r\n');
      socket.write('Upgrade: websocket\r\n');
      socket.write('Connection: Upgrade\r\n');
      socket.write(`Sec-WebSocket-Accept: ${accept}\r\n\r\n`);
      socket.write(Buffer.from([0x81, 0x00]));
      socket.end();
    });
    await new Promise<void>((r) => backendServer.listen(0, '127.0.0.1', () => r()));
    stopBackend = () => new Promise<void>((r) => backendServer.close(() => r()));
    const backendPort = (backendServer.address() as { port: number }).port;

    handle = await startStaticServer({ staticDir, backendPort, port: 0 });

    const { port: publicPort } = handle;
    const status: string = await new Promise((resolve, reject) => {
      const sock = net.connect({ host: '127.0.0.1', port: publicPort }, () => {
        sock.write(
          'GET /api/stt/stream?lang=en&model=default HTTP/1.1\r\n' +
            `Host: 127.0.0.1:${publicPort}\r\n` +
            'Upgrade: websocket\r\n' +
            'Connection: Upgrade\r\n' +
            'Sec-WebSocket-Version: 13\r\n' +
            'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n' +
            '\r\n'
        );
      });
      let buf = Buffer.alloc(0);
      sock.on('data', (d) => {
        buf = Buffer.concat([buf, d]);
        const headEnd = buf.indexOf('\r\n\r\n');
        if (headEnd >= 0) {
          const firstLine = buf.slice(0, buf.indexOf(0x0a)).toString('ascii');
          sock.destroy();
          resolve(firstLine.trim());
        }
      });
      sock.on('error', reject);
      setTimeout(() => {
        sock.destroy();
        reject(new Error('timeout waiting for 101'));
      }, 3000).unref();
    });
    expect(status).toMatch(/HTTP\/1\.1 101/i);
  });

  it('POST body with a large payload is fully forwarded to backend (no byte drop during splice)', async () => {
    // Regression for #4058: WebUI uploads hang forever at 100%. When the routing
    // decision fired on the first chunk, the pre-router removed its 'data'
    // listener but left the socket in flowing mode; body bytes arriving before
    // the async `client.pipe(upstream)` was wired had no consumer and were
    // silently dropped. The backend then waited forever for the missing bytes,
    // so the browser upload sat at 100% and never returned. A body large enough
    // to span multiple TCP segments reproduces the race deterministically.
    const BODY_LEN = 512 * 1024; // 512 KB — spans several TCP segments

    const backend = await startMockBackend((req, res) => {
      let received = 0;
      req.on('data', (chunk: Buffer) => {
        received += chunk.length;
      });
      req.on('end', () => {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ received }));
      });
    });
    stopBackend = backend.close;
    handle = await startStaticServer({ staticDir, backendPort: backend.port, port: 0 });

    const { port: publicPort } = handle;
    const body = Buffer.alloc(BODY_LEN, 0x61); // 512 KB of 'a'

    const received: number = await new Promise((resolve, reject) => {
      const request = http.request(
        {
          host: '127.0.0.1',
          port: publicPort,
          method: 'POST',
          path: '/api/fs/upload',
          headers: {
            'content-type': 'application/octet-stream',
            'content-length': BODY_LEN,
          },
        },
        (res) => {
          let raw = '';
          res.setEncoding('utf8');
          res.on('data', (c) => {
            raw += c;
          });
          res.on('end', () => {
            try {
              resolve((JSON.parse(raw) as { received: number }).received);
            } catch (e) {
              reject(e as Error);
            }
          });
        }
      );
      request.on('error', reject);
      request.setTimeout(5000, () => {
        request.destroy(new Error('timeout: backend never received the full body (bytes dropped in splice)'));
      });
      request.end(body);
    });

    expect(received).toBe(BODY_LEN);
  });

  it('network URL populated only when allowRemote=true', async () => {
    const backend = await startMockBackend((_req, res) => res.end('nope'));
    stopBackend = backend.close;
    const h1 = await startStaticServer({
      staticDir,
      backendPort: backend.port,
      port: 0,
      allowRemote: false,
    });
    expect(h1.networkUrl).toBeUndefined();
    await h1.stop();

    const h2 = await startStaticServer({
      staticDir,
      backendPort: backend.port,
      port: 0,
      allowRemote: true,
    });
    // may still be undefined on CI machines without a LAN interface
    expect(typeof h2.networkUrl === 'string' || h2.networkUrl === undefined).toBe(true);
    await h2.stop();
  });
});
