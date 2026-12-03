// Idle switch-off: the extension switches itself off after `idleOffMinutes` without bvl use (see
// runtime.md, "The on/off switch"). Activity is a request arriving and its response being sent. The
// clock does not run while a request is in flight or an approval is pending. `lastUse` lives in
// `state.conn` (session storage), so a service-worker restart does not lose it.

import { log, save, settings, state } from './state';

let busy = 0;
let timer: ReturnType<typeof setTimeout> | undefined;
let expire: (() => Promise<void>) | undefined;

/** Register what happens at expiry (index.ts: switch off and disconnect). Avoids an import cycle. */
export function onIdleExpire(fn: () => Promise<void>): void {
  expire = fn;
}

const limitMs = () => settings.idleOffMinutes * 60_000;

/** (Re)arm the precise timer for the moment the idle limit is reached. */
export function scheduleIdle(): void {
  clearTimeout(timer);
  timer = undefined;
  if (!settings.enabled) return;
  const last = state.conn.lastUse ?? Date.now();
  timer = setTimeout(() => void checkIdle(), Math.max(0, last + limitMs() - Date.now()) + 50);
}

/** Record bvl use now. */
export function touch(): void {
  if (!settings.enabled) return;
  state.conn.lastUse = Date.now();
  save();
  scheduleIdle();
}

/** A request arrived: activity, and the clock pauses until `requestEnded`. */
export function requestStarted(): void {
  busy++;
  touch();
}

/** The response was sent (or the request ended): activity, and the clock restarts from now. */
export function requestEnded(): void {
  busy = Math.max(0, busy - 1);
  touch();
}

/** Switch off when the limit has passed. Called by the keep-alive alarm and the precise timer. */
export async function checkIdle(): Promise<void> {
  if (!settings.enabled) return;
  if (busy > 0 || state.approvals.length > 0) {
    // Not idle: the clock restarts from the moment the last request or approval ends.
    touch();
    return;
  }
  if (state.conn.lastUse === undefined) {
    touch();
    return;
  }
  if (Date.now() - state.conn.lastUse < limitMs()) {
    scheduleIdle();
    return;
  }
  log({
    ts: Date.now(),
    session: 'bvl',
    command: `switched off: no bvl activity for ${settings.idleOffMinutes} min`,
    ok: true,
  });
  await expire?.();
}
