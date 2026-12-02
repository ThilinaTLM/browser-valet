// WebSocket client to the local `bvl` proxy (see docs/architecture/protocol.md), with mutual HMAC authentication.
// A connection that ends, for any reason, just leads to a retry: only the user and the idle timeout
// (idle.ts) switch the extension off (see runtime.md, "The on/off switch").

import type { CliRequest, ConnStatus } from '../shared';
import { execute } from './dispatch';
import { requestEnded, requestStarted } from './idle';
import { log, refreshPairing, save, setPaired, settings, state } from './state';

const VERSION = chrome.runtime.getManifest().version;
const RETRY_MS = 1000;
const UPDATE_RETRY_MS = 10 * 60_000;

let ws: WebSocket | undefined;
let connecting = false;
let updating = false;
let retryTimer: ReturnType<typeof setTimeout> | undefined;
const inflight = new Map<number, AbortController>();

function setStatus(status: ConnStatus): void {
  if (state.conn.status === status) return;
  state.conn.status = status;
  save();
}

function hex(buf: ArrayBuffer): string {
  return [...new Uint8Array(buf)].map((b) => b.toString(16).padStart(2, '0')).join('');
}

function randomHex(bytes: number): string {
  return hex(crypto.getRandomValues(new Uint8Array(bytes)).buffer);
}

async function hmac(message: string): Promise<string> {
  const enc = new TextEncoder();
  const key = await crypto.subtle.importKey(
    'raw',
    enc.encode(settings.secret),
    { name: 'HMAC', hash: 'SHA-256' },
    false,
    ['sign'],
  );
  return hex(await crypto.subtle.sign('HMAC', key, enc.encode(message)));
}

function browserName(): string {
  const data = (navigator as { userAgentData?: { brands: { brand: string; version: string }[] } })
    .userAgentData;
  const brands = (data?.brands ?? []).filter((b) => !/not.?a.?brand/i.test(b.brand));
  // Prefer the product ("Google Chrome", "Brave") over the engine ("Chromium").
  const product = brands.find((b) => !/chromium/i.test(b.brand)) ?? brands[0];
  return product ? `${product.brand} ${product.version}` : navigator.userAgent;
}

function scheduleRetry(delay = RETRY_MS): void {
  if (retryTimer || !settings.enabled) return;
  retryTimer = setTimeout(() => {
    retryTimer = undefined;
    connect();
  }, delay);
}

export function disconnect(): void {
  const sock = ws;
  ws = undefined;
  sock?.close();
  for (const c of inflight.values()) c.abort();
  inflight.clear();
}

/** Connect if not already connected/connecting. Safe to call often. */
export function connect(): void {
  if (!settings.enabled) {
    disconnect();
    setStatus('off');
    return;
  }
  if (ws || connecting) return;
  connecting = true;
  // Re-read pairing.json first so re-pairing (`bvl setup`) needs no extension reload. Then make sure
  // extension API calls return at all: a wedged worker (see `alive`) must not connect, or the proxy
  // would take it for a healthy one. It gives up after 5 s and retries (the browser will end it).
  const ready = refreshPairing()
    .catch(() => undefined)
    .then(alive)
    .catch(() => undefined)
    .then(() => true);
  const timeout = new Promise<boolean>((resolve) =>
    setTimeout(() => {
      resolve(false);
    }, 5000),
  );
  void Promise.race([ready, timeout]).then((ok) => {
    connecting = false;
    if (!settings.enabled) return;
    if (!ok) scheduleRetry();
    else if (!ws) open();
  });
}

/** Wait for in-flight requests, hand the state over, and reload into the new version. */
async function selfUpdate(version: string): Promise<void> {
  const { updateTried } = await chrome.storage.local.get<{
    updateTried?: { version: string; ts: number };
  }>('updateTried');
  // Loop guard: a reload that didn't pick up the new version is retried at most every 10 minutes.
  if (updateTried?.version === version && Date.now() - updateTried.ts < UPDATE_RETRY_MS) {
    console.warn(`bvl: already tried updating to ${version} and it did not take; ignoring`);
    return;
  }
  if (updating || VERSION === version) return;
  updating = true;
  await chrome.storage.local.set({ updateTried: { version, ts: Date.now() } });
  const deadline = Date.now() + 120_000;
  while (inflight.size > 0 && Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, 500));
  }
  console.info(`bvl: updating extension ${VERSION} -> ${version}`);
  log({
    ts: Date.now(),
    session: 'bvl',
    command: `update ${VERSION} → ${version}`,
    ok: true,
  });
  await chrome.storage.local.set({ handoff: { state, ts: Date.now() } });
  chrome.runtime.reload();
}

function open(): void {
  const sock = new WebSocket(`ws://127.0.0.1:${settings.port}/`);
  ws = sock;
  let nonce = '';
  let challenge = '';
  let authed = false;
  let rejected = false;

  const send = (msg: unknown) => {
    if (sock.readyState === WebSocket.OPEN) sock.send(JSON.stringify(msg));
  };

  sock.onmessage = async (ev: MessageEvent<string>) => {
    let msg: Record<string, unknown>;
    try {
      msg = JSON.parse(ev.data) as Record<string, unknown>;
    } catch {
      return;
    }
    switch (msg.t) {
      case 'challenge': {
        challenge = String(msg.nonce);
        nonce = randomHex(32);
        send({
          t: 'auth',
          role: 'ext',
          nonce,
          mac: await hmac(`bctl1|client|ext|${challenge}|${nonce}`),
          version: VERSION,
          info: {
            browser: browserName(),
            extVersion: VERSION,
            managed: state.conn.managed === true,
            browserId: settings.browserId,
          },
        });
        break;
      }
      case 'welcome': {
        // Make sure we're talking to a proxy that knows our secret, not a port squatter.
        if (msg.mac !== (await hmac(`bctl1|server|ext|${nonce}|${challenge}`))) {
          rejected = true;
          sock.close();
          return;
        }
        authed = true;
        setStatus('connected');
        await setPaired(true);
        break;
      }
      case 'error':
        rejected = true;
        break;
      case 'req': {
        if (!authed) return;
        const id = Number(msg.id);
        const controller = new AbortController();
        inflight.set(id, controller);
        requestStarted();
        try {
          const res = await execute(msg.req as CliRequest, controller.signal, (stderr) => {
            send({ t: 'event', id, stderr });
          });
          inflight.delete(id);
          send({ t: 'res', id, res });
        } finally {
          inflight.delete(id);
          requestEnded();
        }
        break;
      }
      case 'ping':
        // Liveness check from the proxy. Answer only once an extension API call has come back: after
        // a controlled tab closes, Chrome can leave the worker running JavaScript (so its socket and
        // timers still work) while every `chrome.*` call hangs. Such a worker is dead for our purposes.
        if (authed) {
          void alive().then(() => {
            send({ t: 'pong' });
          });
        }
        break;
      case 'update':
        if (authed && typeof msg.version === 'string') void selfUpdate(msg.version);
        break;
      case 'cancel':
        inflight.get(Number(msg.id))?.abort();
        break;
    }
  };

  sock.onclose = () => {
    if (ws === sock) ws = undefined;
    for (const c of inflight.values()) c.abort();
    inflight.clear();
    // Whatever ended it (crash, `bvl stop`, restart, replacement), the switch stays on: retry.
    if (!settings.enabled) {
      setStatus('off');
      return;
    }
    setStatus(rejected ? 'auth-failed' : 'waiting');
    scheduleRetry(rejected ? 5000 : RETRY_MS);
  };
}

/** Resolves when the browser answers an extension API call (never, if the worker is wedged). */
async function alive(): Promise<void> {
  await chrome.runtime.getPlatformInfo();
}

/**
 * Keep the socket and the service worker alive (extension API calls reset the idle timer). The
 * `ping` is sent only after the API call returns, so the proxy hears nothing from a wedged worker.
 */
export function startKeepAlive(): void {
  setInterval(() => {
    void alive().then(() => {
      if (ws?.readyState === WebSocket.OPEN) ws.send(JSON.stringify({ t: 'ping' }));
    });
  }, 20_000);
}
