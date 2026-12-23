/**
 * WebUI static server.
 *
 * Serves out/renderer/ as the SPA and reverse-proxies /api/*, /ws, /api/stt/stream,
 * /login and /logout to aioncore. The private /api/webui routes are reserved for
 * direct loopback calls. All auth goes to backend's aionui-auth crate;
 * /login and /logout are aionui-auth's top-level paths, the rest live under
 * /api/auth/*. /ws and /api/stt/stream are WebSocket/stream upgrades spliced at
 * TCP level; /api/stt/stream is the STT streaming endpoint.
 *
 * Design: Node native http + serve-handler. No Express. No business routes.
 */

import http, { type IncomingMessage, type Server, type ServerResponse } from 'node:http';
import { networkInterfaces } from 'node:os';
import net, { type Socket } from 'node:net';
import { posix } from 'node:path';
import serveHandler from 'serve-handler';

export type StaticServerOptions = {
  staticDir: string;
  backendPort: number;
  port?: number;
  allowRemote?: boolean;
};

export type StaticServerHandle = {
  port: number;
  url: string;
  localUrl: string;
  networkUrl?: string;
  lanIP?: string;
  stop: () => Promise<void>;
};

const DEFAULT_PORT = 25808;
const PRIVATE_WEBUI_PATH = '/api/webui';
const SESSION_COOKIE = 'aionui-session';
const REFRESH_COOKIE = 'aionui-refresh';

function isPrivateWebUiPath(pathname: string): boolean {
  return pathname === PRIVATE_WEBUI_PATH || pathname.startsWith(PRIVATE_WEBUI_PATH + '/');
}

function isPrivateWebUiTarget(pathname: string): boolean {
  if (isPrivateWebUiPath(pathname)) return true;
  const path = /^https?:\/\//i.test(pathname) ? new URL(pathname).pathname : pathname;
  const decodedPath = decodeURIComponent(path);
  return isPrivateWebUiPath(decodedPath) || isPrivateWebUiPath(posix.normalize(decodedPath));
}

function isLocalRenewTarget(pathname: string): boolean {
  return (
    pathname === '/api/auth/user' ||
    pathname === '/api/quota' ||
    pathname.startsWith('/api/quota/') ||
    pathname === '/api/background-tasks' ||
    pathname.startsWith('/api/background-tasks/')
  );
}

type LocalAutoSession = { setCookies: string[]; requestCookies: string[] };
type GetLocalAutoSession = () => Promise<LocalAutoSession | null>;

function cookieName(pair: string): string {
  const separator = pair.indexOf('=');
  return separator < 0 ? '' : pair.slice(0, separator).trim();
}

function isSessionCookie(pair: string): boolean {
  const name = cookieName(pair);
  return name === SESSION_COOKIE || name === REFRESH_COOKIE;
}

function hasCookie(pairs: string[], name: string): boolean {
  return pairs.some((pair) => cookieName(pair) === name && pair.slice(pair.indexOf('=') + 1).trim() !== '');
}

function mintLocalAutoSession(backendPort: number): Promise<LocalAutoSession | null> {
  return new Promise((resolve) => {
    const request = http.request(
      {
        hostname: '127.0.0.1',
        port: backendPort,
        path: PRIVATE_WEBUI_PATH + '/auto-session',
        method: 'POST',
        signal: AbortSignal.timeout(5000),
      },
      (response) => {
        response.on('error', () => resolve(null));
        response.resume();
        const setCookies = (response.headers['set-cookie'] ?? []).filter(isSessionCookie);
        const requestCookies = setCookies.map((cookie) => cookie.split(';', 1)[0]);
        if (
          response.statusCode !== 200 ||
          !hasCookie(requestCookies, SESSION_COOKIE) ||
          !hasCookie(requestCookies, REFRESH_COOKIE)
        ) {
          resolve(null);
          return;
        }
        resolve({ setCookies, requestCookies });
      }
    );
    request.on('error', () => resolve(null));
    request.end();
  });
}

// Ranges that are non-internal IPv4 yet never a reachable LAN address, so we
// must never advertise them as the WebUI access URL even when they are the only
// non-loopback interface present:
//   169.254.0.0/16  link-local / APIPA (host got no DHCP lease)
//   198.18.0.0/15   RFC 2544 benchmarking range — handed out by utility tunnels
//                   such as Cloudflare WARP; this is the address that showed up
//                   on a multi-NIC machine instead of the real LAN IP.
const isUnreachableLanRange = (addr: string): boolean => addr.startsWith('169.254.') || /^198\.(18|19)\./.test(addr);

// Rank candidate LAN addresses by how likely they are the network the user
// actually reaches the desktop on. Lower is better. Private (RFC 1918) home /
// office ranges win over anything else; 192.168/16 is the most common LAN, then
// the 172.16/12 block, then 10/8 (frequently carved up by VPNs / corp routing).
const rankLanCandidate = (addr: string): number => {
  if (addr.startsWith('192.168.')) return 0;
  if (/^172\.(1[6-9]|2\d|3[01])\./.test(addr)) return 1;
  if (addr.startsWith('10.')) return 2;
  return 3;
};

// Pick the best LAN IPv4 to advertise. Pure over the interface map so it can be
// unit-tested against real multi-NIC layouts. Iterating and returning the first
// non-internal hit (the old behavior) picks whatever the OS lists first, which
// on a multi-NIC box can be a VPN / benchmark adapter rather than the LAN.
export function pickLanIP(nets: ReturnType<typeof networkInterfaces>): string | null {
  const candidates: string[] = [];
  for (const name of Object.keys(nets)) {
    for (const iface of nets[name] || []) {
      if (iface.family !== 'IPv4' || iface.internal) continue;
      if (isUnreachableLanRange(iface.address)) continue;
      candidates.push(iface.address);
    }
  }
  // Stable sort keeps OS interface order among equally-ranked addresses (e.g. a
  // physical NIC listed before a VPN when both are 10/8).
  candidates.sort((a, b) => rankLanCandidate(a) - rankLanCandidate(b));
  return candidates[0] ?? null;
}

function getLanIP(): string | null {
  return pickLanIP(networkInterfaces());
}

function forwardToBackend(
  req: IncomingMessage,
  res: ServerResponse,
  backendPort: number,
  initialSession: LocalAutoSession | null,
  renewSession?: GetLocalAutoSession
): void {
  const forwardedHeaders: http.OutgoingHttpHeaders = {};
  for (const [key, value] of Object.entries(req.headers)) {
    const lower = key.toLowerCase();
    if (lower === 'host' || lower === 'x-aionui-proxy') continue;
    forwardedHeaders[key] = value;
  }
  forwardedHeaders.host = `127.0.0.1:${backendPort}`;
  forwardedHeaders['x-aionui-proxy'] = 'web-host';

  const options: http.RequestOptions = {
    hostname: '127.0.0.1',
    port: backendPort,
    path: req.url,
    method: req.method,
    headers: forwardedHeaders,
  };
  const send = (session: LocalAutoSession | null, retry = false): void => {
    const headers = { ...forwardedHeaders };
    if (session) {
      const otherCookies = (req.headers.cookie ?? '')
        .split(';')
        .map((pair) => pair.trim())
        .filter((pair) => pair && !isSessionCookie(pair));
      headers.cookie = [...otherCookies, ...session.requestCookies].join('; ');
    }
    if (retry) {
      // The original request stream has already been consumed. This GET needs no body.
      delete headers['content-length'];
      delete headers['transfer-encoding'];
    }
    const proxy = http.request({ ...options, headers }, async (proxyRes) => {
      proxyRes.on('error', () => res.destroy());
      if (!retry && proxyRes.statusCode === 401 && renewSession) {
        const renewed = await renewSession();
        if (renewed) {
          proxyRes.resume();
          if (!res.destroyed) send(renewed, true);
          return;
        }
      }
      if (res.destroyed) {
        proxyRes.resume();
        return;
      }
      if (session) {
        proxyRes.headers['set-cookie'] = [...session.setCookies, ...(proxyRes.headers['set-cookie'] ?? [])];
        proxyRes.headers['cache-control'] = 'no-store';
      }
      res.writeHead(proxyRes.statusCode ?? 502, proxyRes.headers);
      proxyRes.pipe(res);
    });
    proxy.on('error', () => {
      if (!res.headersSent) {
        res.writeHead(502, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: 'BACKEND_UNREACHABLE' }));
      } else {
        res.destroy();
      }
    });
    if (retry) proxy.end();
    else req.pipe(proxy);
  };
  send(initialSession);
}

// Max bytes we peek before forcing a routing decision. An HTTP request-line
// on its own is typically < 100 bytes; a full header block is < 2 KB. If we
// haven't seen a newline after 4 KB the client is sending something weird —
// hand it to the internal HTTP server and let it return 400.
const PEEK_LIMIT_BYTES = 4096;

/**
 * Splice the connection to the internal HTTP listener or to the backend for a
 * WebSocket upgrade. Replay any bytes consumed while selecting the route.
 */
function spliceToTcpEndpoint(client: Socket, targetPort: number, initialBytes: Buffer, upgradeHeaderEnd: number): void {
  client.setNoDelay(true);
  client.setKeepAlive(true);
  client.setTimeout(0);
  // Pause after peeking so bytes arriving before the pipe is ready are buffered
  // by the socket. This preserves uploads (issue #4058) and keeps bytes after
  // a WebSocket request off the backend connection during the handshake.
  client.pause();
  const upstream = net.connect({ host: '127.0.0.1', port: targetPort });
  upstream.setNoDelay(true);
  upstream.setKeepAlive(true);
  const tearDown = (): void => {
    client.destroy();
    upstream.destroy();
  };
  upstream.once('connect', () => {
    upstream.pipe(client);
    if (!upgradeHeaderEnd) {
      upstream.write(initialBytes);
      client.pipe(upstream);
      return;
    }

    // Give the backend only the initial request head until the upgrade succeeds.
    // Hyper uses Connection: close on a 101 if the request asks it to close.
    let responseHead = Buffer.alloc(0);
    const onResponse = (chunk: Buffer): void => {
      const headBytes = chunk.subarray(0, http.maxHeaderSize - responseHead.length);
      responseHead = Buffer.concat([responseHead, headBytes]);
      if (responseHead.indexOf('\r\n\r\n') < 0) {
        if (responseHead.length === http.maxHeaderSize) tearDown();
        return;
      }
      upstream.off('data', onResponse);
      const statusLine = responseHead.toString('latin1', 0, responseHead.indexOf('\r\n'));
      if (!/^HTTP\/1\.1 101(?: [^\r\n]*)?$/.test(statusLine)) {
        upstream.end();
        return;
      }
      upstream.setTimeout(0);
      upstream.write(initialBytes.subarray(upgradeHeaderEnd));
      client.pipe(upstream);
    };
    upstream.on('data', onResponse);
    upstream.setTimeout(5000, tearDown);
    upstream.write(initialBytes.subarray(0, upgradeHeaderEnd));
  });
  upstream.on('error', tearDown);
  client.on('error', tearDown);
  upstream.on('close', () => {
    if (upgradeHeaderEnd && upstream.readableEnded) client.end(() => client.destroy());
    else tearDown();
  });
  client.on('close', tearDown);
}

/**
 * Return the end of an eligible WebSocket header, -1 to reject a malformed
 * upgrade candidate, 0 for the HTTP proxy, or null to keep peeking.
 */
function peekWsRoute(buf: Buffer): number | null {
  const newlineIdx = buf.indexOf(0x0a); // \n
  if (newlineIdx < 0) return buf.length < PEEK_LIMIT_BYTES ? null : 0;
  if (buf[newlineIdx - 1] !== 0x0d) return 0;
  const firstLine = buf.toString('latin1', 0, newlineIdx - 1);
  if (!/^GET \/(?:ws|api\/stt\/stream)(?:\?[!-~]*)? HTTP\/1\.1$/.test(firstLine)) return 0;

  const headerEnd = buf.indexOf('\r\n\r\n', newlineIdx - 1);
  if (headerEnd < 0) {
    const partialHead = buf.toString('latin1', newlineIdx + 1, http.maxHeaderSize);
    return buf.length < http.maxHeaderSize && !/(^|[^\r])\n/.test(partialHead) ? null : -1;
  }
  if (headerEnd < newlineIdx) return 0;
  if (headerEnd + 4 > http.maxHeaderSize) return -1;
  const headerLines = buf.toString('latin1', newlineIdx + 1, headerEnd).split('\r\n');
  const connectionTokens: string[] = [];
  let upgrade: string | undefined;
  let contentLength: string | undefined;
  let hasTransferEncoding = false;
  for (const line of headerLines) {
    // A field name is a token, and a value contains no bare CR, LF, or control bytes.
    const field = /^([!#$%&'*+.^_\x60|~0-9A-Za-z-]+):([ -~\x80-\xff]*)$/.exec(line);
    if (!field) return -1;
    const name = field[1].toLowerCase();
    const value = field[2].replace(/^ +| +$/g, '').toLowerCase();
    if (name === 'connection') {
      connectionTokens.push(...value.split(',').map((token) => token.replace(/^ +| +$/g, '')));
    } else if (name === 'upgrade') {
      if (upgrade !== undefined) return -1;
      upgrade = value;
    } else if (name === 'content-length') {
      if (contentLength !== undefined) return -1;
      contentLength = value;
    } else if (name === 'transfer-encoding') {
      hasTransferEncoding = true;
    }
  }
  if (upgrade !== 'websocket' || !connectionTokens.includes('upgrade')) return 0;
  // The forwarded header must describe one complete and bodyless upgrade.
  if (hasTransferEncoding || (contentLength !== undefined && contentLength !== '0')) return -1;
  return connectionTokens.includes('close') ? -1 : headerEnd + 4;
}

export async function startStaticServer(opts: StaticServerOptions): Promise<StaticServerHandle> {
  const port = opts.port ?? DEFAULT_PORT;
  const allowRemote = opts.allowRemote === true;
  const host = allowRemote ? '0.0.0.0' : '127.0.0.1';
  let pendingAutoSession: Promise<LocalAutoSession | null> | undefined;
  const getLocalAutoSession: GetLocalAutoSession = () =>
    (pendingAutoSession ??= mintLocalAutoSession(opts.backendPort).finally(() => {
      pendingAutoSession = undefined;
    }));

  // The HTTP server listens only on loopback — user traffic hits the outer
  // net.Server first. We route to this server for everything except WS
  // upgrades and STT stream upgrades, which go straight to the backend via a raw TCP splice.
  //
  // Why two listeners instead of using `http.Server`'s native `upgrade` event:
  // bun 1.3's http-compat layer does not faithfully forward writes on the
  // socket delivered to the `upgrade` handler, so the backend's 101 response
  // never reaches the browser (see #2824). Making the outer listener pure
  // TCP avoids touching that code path on both bun and node.
  const http_server: Server = http.createServer(async (req, res) => {
    try {
      if (!req.url || !req.method) {
        res.writeHead(400).end();
        return;
      }

      const pathname = req.url.split('?', 1)[0];
      let privateTarget: boolean;
      try {
        privateTarget = isPrivateWebUiTarget(pathname);
      } catch {
        res.writeHead(400).end();
        return;
      }
      if (privateTarget) {
        res.writeHead(403, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: 'FORBIDDEN' }));
        return;
      }

      const hasSession = hasCookie((req.headers.cookie ?? '').split(';'), SESSION_COOKIE);
      const isApi = pathname.startsWith('/api/') || req.url.startsWith('/api?');
      const isAuthEndpoint = pathname === '/login' || pathname === '/logout';
      const isWebSocketRoute = pathname === '/ws';
      const isAsset = /\.(?:js|css|png|svg|ico|woff[^/]*)$/i.test(pathname);
      const isNavigation =
        !isAuthEndpoint &&
        !isWebSocketRoute &&
        req.method === 'GET' &&
        (!posix.extname(pathname) || /\.html?$/i.test(pathname) || req.headers.accept?.includes('text/html'));
      const session = !hasSession && !isAsset && (isApi || isNavigation) ? await getLocalAutoSession() : null;
      if (res.destroyed) return;

      // /api/* — reverse proxy to backend (includes /api/auth/*).
      // /login and /logout are aionui-auth's top-level auth endpoints: proxy them too
      // so WebUI browser clients reach the backend without a path-rewrite.
      if (isApi || isAuthEndpoint || isWebSocketRoute) {
        const renew =
          hasSession && req.method === 'GET' && isLocalRenewTarget(pathname) ? getLocalAutoSession : undefined;
        forwardToBackend(req, res, opts.backendPort, session, renew);
        return;
      }

      if (session) {
        res.setHeader('Set-Cookie', session.setCookies);
        res.setHeader('Cache-Control', 'no-store');
      }
      // static files + SPA fallback
      await serveHandler(req, res, {
        public: opts.staticDir,
        rewrites: [{ source: '**', destination: '/index.html' }],
      });
    } catch {
      if (!res.headersSent) {
        res.writeHead(500, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: 'INTERNAL_ERROR' }));
      } else {
        res.destroy();
      }
    }
  });

  // Internal HTTP server — 127.0.0.1 ephemeral port, never visible to the user.
  await new Promise<void>((resolve, reject) => {
    http_server.once('error', reject);
    http_server.listen(0, '127.0.0.1', () => {
      http_server.off('error', reject);
      resolve();
    });
  });
  const internalPort = (http_server.address() as { port: number } | null)?.port;
  if (!internalPort) {
    throw new Error('internal HTTP server failed to bind to a port');
  }

  // User-facing listener: inspect the start of every TCP connection and
  // route to either the backend (for /ws and /api/stt/stream upgrades) or the internal HTTP
  // server (everything else). Both routes use raw TCP splice — no reliance
  // on http.Server's upgrade event.
  const tcp_server = net.createServer((client: Socket) => {
    let peeked = Buffer.alloc(0);
    let settled = false;
    const cleanup = (): void => {
      if (settled) return;
      settled = true;
      client.removeListener('data', onData);
      client.removeListener('error', onEarlyError);
      client.removeListener('end', onEarlyEnd);
    };
    const onData = (chunk: Buffer): void => {
      peeked = Buffer.concat([peeked, chunk]);
      const decision = peekWsRoute(peeked);
      if (decision === null) return;
      cleanup();
      if (decision < 0) {
        client.destroy();
        return;
      }
      const target = decision > 0 ? opts.backendPort : internalPort;
      spliceToTcpEndpoint(client, target, peeked, decision);
    };
    const onEarlyError = (): void => {
      cleanup();
      client.destroy();
    };
    const onEarlyEnd = (): void => {
      // Client closed before we saw a request line — nothing to route.
      cleanup();
      client.destroy();
    };
    client.on('data', onData);
    client.on('error', onEarlyError);
    client.on('end', onEarlyEnd);
  });

  await new Promise<void>((resolve, reject) => {
    tcp_server.once('error', reject);
    tcp_server.listen(port, host, () => {
      tcp_server.off('error', reject);
      resolve();
    });
  });

  const actualPort = (tcp_server.address() as { port: number } | null)?.port ?? port;
  const lanIP = allowRemote ? (getLanIP() ?? undefined) : undefined;
  const localUrl = `http://127.0.0.1:${actualPort}`;
  const networkUrl = lanIP ? `http://${lanIP}:${actualPort}` : undefined;

  return {
    port: actualPort,
    url: networkUrl ?? localUrl,
    localUrl,
    networkUrl,
    lanIP,
    stop: () =>
      new Promise<void>((resolve) => {
        tcp_server.close(() => {
          http_server.close(() => resolve());
        });
      }),
  };
}

export async function stopStaticServer(handle: StaticServerHandle): Promise<void> {
  await handle.stop();
}
