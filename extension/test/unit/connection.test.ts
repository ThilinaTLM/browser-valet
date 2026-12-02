// The switch is never flipped by a connection ending (the proxy has no say); only the user and the
// idle timeout switch the extension off (see runtime.md, "The on/off switch").
import { createHmac } from 'node:crypto';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { type ChromeMock, installChromeMock } from '../helpers/chrome-mock';

const SECRET = 'test-secret';

class FakeSocket {
  static OPEN = 1;
  static last: FakeSocket | undefined;
  readyState = FakeSocket.OPEN;
  sent: Record<string, unknown>[] = [];
  onmessage?: (ev: { data: string }) => Promise<void> | void;
  onclose?: () => void;
  constructor(readonly url: string) {
    FakeSocket.last = this;
  }
  send(data: string) {
    this.sent.push(JSON.parse(data) as Record<string, unknown>);
  }
  close() {
    this.readyState = 3;
    this.onclose?.();
  }
  async receive(msg: unknown) {
    await this.onmessage?.({ data: JSON.stringify(msg) });
  }
}

let mock: ChromeMock;
let conn: typeof import('../../src/background/connection');
let st: typeof import('../../src/background/state');
let idle: typeof import('../../src/background/idle');
let sw: typeof import('../../src/background/switch');
let execGate: Promise<unknown> | undefined;

const mac = (m: string) => createHmac('sha256', SECRET).update(m).digest('hex');

/** Connect and complete the handshake as the proxy would. */
async function connected(): Promise<FakeSocket> {
  FakeSocket.last = undefined;
  conn.connect();
  await vi.waitFor(() => {
    expect(FakeSocket.last).toBeDefined();
  });
  const sock = FakeSocket.last as unknown as FakeSocket;
  await sock.receive({ t: 'challenge', nonce: 'np' });
  const nc = String(sock.sent[0]?.nonce);
  await sock.receive({ t: 'welcome', mac: mac(`bctl1|server|ext|${nc}|np`) });
  expect(st.state.conn.status).toBe('connected');
  return sock;
}

beforeEach(async () => {
  vi.resetModules();
  FakeSocket.last = undefined;
  execGate = undefined;
  mock = installChromeMock();
  vi.stubGlobal('WebSocket', FakeSocket);
  vi.stubGlobal(
    'fetch',
    vi.fn(() => Promise.reject(new Error('no pairing.json'))),
  );
  mock.local.data = { secret: SECRET, enabled: true, browserId: 'a3f9' };
  mock.session.data.state = { nextTid: 1 }; // not a fresh browser start: the switch stays on
  st = await import('../../src/background/state');
  vi.doMock('../../src/background/dispatch', () => ({
    execute: vi.fn(() => execGate ?? Promise.resolve({ exitCode: 0, stdout: 'ok', stderr: '' })),
  }));
  idle = await import('../../src/background/idle');
  sw = await import('../../src/background/switch');
  idle.onIdleExpire(async () => {
    await sw.setEnabled(false, 'idle');
    conn.connect();
  });
  conn = await import('../../src/background/connection');
  await st.loadState();
  expect(st.settings.enabled).toBe(true);
});

afterEach(() => {
  st.settings.enabled = false;
  idle.scheduleIdle(); // clears the idle timer
  conn.disconnect();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  installChromeMock(); // a retry timer may still fire after the test; it must find a `chrome`
});

describe('connection end', () => {
  it('sends the browser id in the auth info', async () => {
    const sock = await connected();
    expect(sock.sent[0]).toMatchObject({ t: 'auth', info: { browserId: 'a3f9' } });
  });

  it.each(['peer close', 'restart', 'stop'])('stays on and retries after %s', async (_why) => {
    const sock = await connected();
    sock.close();
    await mock.flush();
    expect(st.settings.enabled).toBe(true);
    expect(mock.local.data.enabled).toBe(true);
    expect(st.state.conn.status).toBe('waiting');
    expect(st.state.conn.offReason).toBeUndefined();
    FakeSocket.last = undefined;
    await vi.waitFor(
      () => {
        expect(FakeSocket.last).toBeDefined();
      },
      { timeout: 3000 },
    );
  });

  it('keeps every grant when the connection ends', async () => {
    st.meta(5).control = 'user';
    const sock = await connected();
    sock.close();
    await mock.flush();
    expect(st.state.tabs[5]?.control).toBe('user');
  });

  it('ignores a legacy bye (no switch-off, connection still usable)', async () => {
    const sock = await connected();
    await sock.receive({ t: 'bye', reason: 'stop' });
    sock.close();
    await mock.flush();
    expect(st.settings.enabled).toBe(true);
  });

  it('stays on when the extension closes the connection itself', async () => {
    await connected();
    conn.disconnect();
    await mock.flush();
    expect(st.settings.enabled).toBe(true);
  });

  it('stays on when the handshake never completed (proxy not reached or auth failed)', async () => {
    conn.connect();
    await vi.waitFor(() => {
      expect(FakeSocket.last).toBeDefined();
    });
    const sock = FakeSocket.last as unknown as FakeSocket;
    await sock.receive({ t: 'error', error: 'authentication failed' });
    sock.close();
    await mock.flush();
    expect(st.settings.enabled).toBe(true);
    expect(st.state.conn.status).toBe('auth-failed');
  });
});

describe('idle switch-off', () => {
  const MIN = 60_000;
  const req = (sock: FakeSocket, id = 1) =>
    sock.receive({ t: 'req', id, req: { argv: ['status'] } });

  async function switchOn(minutes = 10) {
    await sw.setEnabled(true);
    await st.updateSettings({ idleOffMinutes: minutes });
    idle.scheduleIdle();
  }

  it('sets lastUse when switched on', async () => {
    vi.useFakeTimers({ toFake: ['Date', 'setTimeout', 'clearTimeout'] });
    vi.setSystemTime(1_000_000);
    await sw.setEnabled(true);
    expect(st.state.conn.lastUse).toBe(1_000_000);
  });

  it('switches off after the configured time without use, and says why', async () => {
    await connected();
    vi.useFakeTimers({ toFake: ['Date', 'setTimeout', 'clearTimeout'] });
    await switchOn(5);
    await vi.advanceTimersByTimeAsync(5 * MIN - 1000);
    expect(st.settings.enabled).toBe(true);
    await vi.advanceTimersByTimeAsync(2000);
    expect(st.settings.enabled).toBe(false);
    expect(st.state.conn.offReason).toBe('idle');
    expect(st.state.conn.status).toBe('off');
    expect(mock.local.data.enabled).toBe(false);
  });

  it('revokes grants when it switches off', async () => {
    await connected();
    st.meta(5).control = 'user';
    vi.useFakeTimers({ toFake: ['Date', 'setTimeout', 'clearTimeout'] });
    await switchOn(5);
    st.meta(5).control = 'user';
    await vi.advanceTimersByTimeAsync(5 * MIN + 1000);
    expect(st.settings.enabled).toBe(false);
    expect(st.state.tabs[5]?.control).toBeUndefined();
  });

  it('a request and its response restart the clock', async () => {
    const sock = await connected();
    vi.useFakeTimers({ toFake: ['Date', 'setTimeout', 'clearTimeout'] });
    await switchOn(5);
    await vi.advanceTimersByTimeAsync(4 * MIN);
    await req(sock);
    expect(sock.sent.some((m) => m.t === 'res')).toBe(true);
    await vi.advanceTimersByTimeAsync(4 * MIN);
    expect(st.settings.enabled).toBe(true);
    await vi.advanceTimersByTimeAsync(2 * MIN);
    expect(st.settings.enabled).toBe(false);
  });

  it('does not run while a request is in flight, and restarts when it ends', async () => {
    const sock = await connected();
    vi.useFakeTimers({ toFake: ['Date', 'setTimeout', 'clearTimeout'] });
    await switchOn(5);
    let release: (v: unknown) => void = () => undefined;
    execGate = new Promise((r) => (release = r));
    const pending = req(sock);
    await vi.advanceTimersByTimeAsync(20 * MIN);
    await idle.checkIdle(); // the keep-alive alarm
    expect(st.settings.enabled).toBe(true);
    release({ exitCode: 0, stdout: '', stderr: '' });
    await pending;
    await vi.advanceTimersByTimeAsync(4 * MIN);
    expect(st.settings.enabled).toBe(true);
    await vi.advanceTimersByTimeAsync(2 * MIN);
    expect(st.settings.enabled).toBe(false);
  });

  it('does not run while an approval is pending', async () => {
    await connected();
    vi.useFakeTimers({ toFake: ['Date', 'setTimeout', 'clearTimeout'] });
    await switchOn(5);
    st.state.approvals = [{ id: 'a1', tabId: 1, session: 's', ts: 1 }];
    await vi.advanceTimersByTimeAsync(20 * MIN);
    await idle.checkIdle();
    expect(st.settings.enabled).toBe(true);
    st.state.approvals = [];
    await idle.checkIdle(); // restarts from here
    await vi.advanceTimersByTimeAsync(4 * MIN);
    expect(st.settings.enabled).toBe(true);
    await vi.advanceTimersByTimeAsync(2 * MIN);
    expect(st.settings.enabled).toBe(false);
  });

  it('pings, probes and reconnects are not activity', async () => {
    const sock = await connected();
    vi.useFakeTimers({ toFake: ['Date', 'setTimeout', 'clearTimeout'] });
    await switchOn(5);
    await vi.advanceTimersByTimeAsync(3 * MIN);
    await sock.receive({ t: 'ping' });
    sock.close();
    await vi.advanceTimersByTimeAsync(3 * MIN);
    expect(st.settings.enabled).toBe(false);
  });

  it('survives a worker restart: lastUse comes back from session state', async () => {
    await connected();
    vi.useFakeTimers({ toFake: ['Date', 'setTimeout', 'clearTimeout'] });
    vi.setSystemTime(5_000_000);
    await switchOn(5);
    await vi.advanceTimersByTimeAsync(4 * MIN);
    await vi.advanceTimersByTimeAsync(0); // let the coalesced state save land
    conn.disconnect();
    // New worker: fresh modules, same storage.
    vi.resetModules();
    const st2 = await import('../../src/background/state');
    const idle2 = await import('../../src/background/idle');
    const sw2 = await import('../../src/background/switch');
    idle2.onIdleExpire(async () => {
      await sw2.setEnabled(false, 'idle');
    });
    await st2.loadState();
    expect(st2.settings.enabled).toBe(true);
    expect(st2.state.conn.lastUse).toBe(5_000_000);
    idle2.scheduleIdle();
    await vi.advanceTimersByTimeAsync(MIN - 1000);
    expect(st2.settings.enabled).toBe(true);
    await vi.advanceTimersByTimeAsync(2000);
    expect(st2.settings.enabled).toBe(false);
    expect(st2.state.conn.offReason).toBe('idle');
    st2.settings.enabled = false;
    idle2.scheduleIdle();
  });
});

describe('browserId', () => {
  it('is generated once and stored, then reused', async () => {
    vi.resetModules();
    mock = installChromeMock();
    mock.local.data = { secret: SECRET };
    mock.session.data.state = { nextTid: 1 };
    const a = await import('../../src/background/state');
    await a.loadState();
    expect(a.settings.browserId).toMatch(/^[0-9a-f]{4}$/);
    expect(mock.local.data.browserId).toBe(a.settings.browserId);
    const id = a.settings.browserId;
    vi.resetModules();
    const b = await import('../../src/background/state');
    await b.loadState();
    expect(b.settings.browserId).toBe(id);
  });

  it('defaults idleOffMinutes to 10 and rejects other values', async () => {
    expect(st.settings.idleOffMinutes).toBe(10);
    mock.local.data.idleOffMinutes = 7;
    await st.loadState();
    expect(st.settings.idleOffMinutes).toBe(10);
    mock.local.data.idleOffMinutes = 30;
    await st.loadState();
    expect(st.settings.idleOffMinutes).toBe(30);
  });
});
