// The on/off switch belongs to the extension: stopping or restarting bvl leaves it on and it
// reconnects to the next proxy. Every test leaves the extension on.

import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { afterAll, describe, expect, inject, it } from 'vitest';
import { bvl, popupView, setSwitch, useBrowser, waitForExtension } from './harness';

useBrowser();

afterAll(async () => {
  await setSwitch(true);
  await waitForExtension();
});

describe('on/off switch', () => {
  it('bvl stop does not switch the extension off: it stays on and reconnects to the next proxy', async () => {
    await waitForExtension();
    expect((await bvl('stop')).stdout).toContain('Proxy stopped');

    // The switch is the extension's own: it stays on and retries every second.
    const view = await popupView();
    expect(view.checked).toBe(true);
    expect(view.text).not.toContain('Switched off');

    // Any bvl command starts a new proxy; the extension connects to it by itself.
    await waitForExtension();
    expect((await popupView()).checked).toBe(true);
    // A real round trip through the new proxy (listing tabs needs no tab of its own).
    const r = await bvl('tab');
    expect(r.stderr).not.toContain('not connected');
    expect(r.code).toBe(0);
  });

  it('shows the browser id and the idle limit while on', async () => {
    const view = await popupView();
    expect(view.text).toMatch(/Switches off after 10 min without bvl use/);
    expect(view.text).toMatch(/browser id [0-9a-f]{4}/);
  });

  it('re-pairing restarts the proxy and keeps the extension on', async () => {
    await waitForExtension();
    const env = inject('e2e').env;
    const config = JSON.parse(
      readFileSync(join(env.BVL_CONFIG_DIR ?? '', 'config.json'), 'utf8'),
    ) as { secret: string; port: number };
    expect((await bvl('pair', config.secret, '--port', String(config.port))).code).toBe(0);
    await waitForExtension();
    expect((await popupView()).checked).toBe(true);
  });
});
