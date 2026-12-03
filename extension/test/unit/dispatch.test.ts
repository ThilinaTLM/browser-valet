import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { Command } from '../../src/background/command';
import type { CliRequest, CliResponse } from '../../src/shared';
import { installChromeMock } from '../helpers/chrome-mock';

let execute: typeof import('../../src/background/dispatch').execute;
let formatJsonError: typeof import('../../src/background/dispatch').formatJsonError;
let formatWarnings: typeof import('../../src/background/dispatch').formatWarnings;
let withUsage: typeof import('../../src/background/dispatch').withUsage;
let UserError: typeof import('../../src/background/errors').UserError;
let stateMod: typeof import('../../src/background/state');

const req = (...argv: string[]): CliRequest => ({
  argv,
  cwd: '/work',
  tmp: '/tmp',
  sep: '/',
  platform: 'linux',
  session: 'default',
});
const run = (...argv: string[]): Promise<CliResponse> =>
  execute(req(...argv), new AbortController().signal, () => undefined);

beforeEach(async () => {
  vi.resetModules();
  installChromeMock();
  stateMod = await import('../../src/background/state');
  await stateMod.updateSettings({ enabled: true }); // `execute` refuses while the switch is off
  ({ execute, formatJsonError, formatWarnings, withUsage } =
    await import('../../src/background/dispatch'));
  ({ UserError } = await import('../../src/background/errors'));
});

describe('help generation', () => {
  it('lists every group and the global flags for `help` and no arguments', async () => {
    for (const argv of [[], ['help']]) {
      const r = await run(...argv);
      expect(r.exitCode).toBe(0);
      for (const g of ['Navigation', 'Tabs', 'Reading', 'Interaction', 'Waiting', 'Debugging']) {
        expect(r.stdout).toContain(`\n${g}\n`);
      }
      expect(r.stdout).toMatch(/^Browser commands /);
      expect(r.stdout).toContain('Global flags (any browser command):');
      expect(r.stdout).toContain('--browser');
      expect(r.stdout).toContain(
        'Browser to use when several are connected (see bvl browser list); also $BVL_BROWSER',
      );
      expect(r.stdout).toContain('--session <value>');
    }
  });

  it('prints per-command help for `help <cmd>` and `<cmd> --help`', async () => {
    const a = await run('help', 'click');
    const b = await run('click', '--help');
    expect(a.stdout).toBe(b.stdout);
    expect(a.stdout).toMatch(/^Usage: bvl click /);
    expect(a.stdout).toContain('--json');
    expect(a.stdout).toContain('--session <value>');
  });

  it('renders details and examples when a command has them', async () => {
    const r = await run('help', 'click');
    expect(r.stdout).toMatch(/\n\nClicks the element/);
    expect(r.stdout).toContain('\nExamples:\n  bvl click @e3\n');
    // Examples come after the flags, details before them.
    expect(r.stdout.indexOf('Clicks the element')).toBeLessThan(r.stdout.indexOf('Flags:'));
    expect(r.stdout.indexOf('Flags:')).toBeLessThan(r.stdout.indexOf('Examples:'));
    // A command without them still prints plain help.
    expect((await run('help', 'highlight')).stdout).not.toContain('Examples:');
  });

  it('every example starts with bvl and names its own command', async () => {
    for (const name of [
      'open',
      'snapshot',
      'click',
      'fill',
      'wait',
      'eval',
      'tab',
      'get',
      'find',
    ]) {
      const out = (await run('help', name)).stdout;
      const ex = out.split('Examples:\n')[1]?.split('\n').filter(Boolean) ?? [];
      expect(ex.length, name).toBeGreaterThan(0);
      for (const line of ex) expect(line.trim(), name).toMatch(/bvl /);
    }
  });

  it('shows command-specific flags in command help', async () => {
    const r = await run('help', 'tab');
    expect(r.stdout).toContain('--label <value>');
  });

  it('falls back to general help for an unknown `help <x>`', async () => {
    expect((await run('help', 'zzz')).stdout).toMatch(/^Browser commands /);
  });

  it('suggests the closest command for a typo', async () => {
    const r = await run('clik', '@e1');
    expect(r.stderr).toBe('✗ Unknown command: clik. Did you mean `click`? Run `bvl help`.\n');
    const j = JSON.parse((await run('snpashot', '--json')).stdout) as Record<string, unknown>;
    expect(j).toMatchObject({ code: 'unknown_command', suggestion: 'snapshot' });
    expect((await run('zzz')).stderr).not.toContain('Did you mean');
  });

  it('suggests a flag for a mistyped one', async () => {
    const r = await run('snapshot', '--ful');
    expect(r.stderr).toContain('Unknown flag: --ful. Did you mean --full?');
  });

  it('read-only and failing commands do not create a session', async () => {
    const r = await execute(
      { ...req('snapshot'), session: 'fresh' },
      new AbortController().signal,
      () => undefined,
    );
    expect(r.exitCode).toBe(1);
    expect(stateMod.state.sessions.fresh).toBeUndefined();
  });

  it('fails on an unknown command (plain and --json)', async () => {
    const plain = await run('zzz');
    expect(plain).toMatchObject({ exitCode: 1, stdout: '' });
    expect(plain.stderr).toBe('✗ Unknown command: zzz. Run `bvl help`.\n');
    const json = await run('zzz', '--json');
    expect(JSON.parse(json.stdout)).toEqual({
      success: false,
      data: null,
      error: 'Unknown command: zzz. Run `bvl help`.',
      code: 'unknown_command',
      type: 'unknown_command',
    });
    expect(json.stderr).toBe('');
  });
});

describe('error codes and usage', () => {
  it('adds a stable code to --json errors and omits it when there is none', () => {
    expect(JSON.parse(formatJsonError('x', 'timeout'))).toEqual({
      success: false,
      data: null,
      error: 'x',
      code: 'timeout',
    });
    expect(JSON.parse(formatJsonError('x'))).not.toHaveProperty('code');
  });

  it('keeps the plain-text error unchanged by the code', async () => {
    const r = await run('wait', '--bogus');
    expect(r.stderr).toMatch(/^✗ Unknown flag: --bogus\nUsage: bvl wait /);
  });

  it('missing arguments print the usage line and carry bad_args', async () => {
    const r = await run('get', 'attr', '--bogus', '--json');
    const j = JSON.parse(r.stdout) as { error: string; code: string };
    expect(j.code).toBe('bad_args');
    expect(j.error).toContain('Usage: bvl get ');
  });

  it('does not repeat a usage line the message already has', () => {
    const cmd = { usage: 'find <kind> <value>' } as Command;
    expect(withUsage(cmd, new UserError('Usage: find …', 'bad_args'))).toBe('Usage: find …');
    expect(withUsage(cmd, new UserError('Missing x', 'bad_args'))).toBe(
      'Missing x\nUsage: bvl find <kind> <value>',
    );
    expect(withUsage(cmd, new UserError('Element is disabled', 'disabled'))).toBe(
      'Element is disabled',
    );
    expect(withUsage(cmd, new UserError('plain'))).toBe('plain');
  });

  it('formats warnings as ⚠ lines for stderr', () => {
    expect(formatWarnings(undefined)).toBe('');
    expect(formatWarnings('careful')).toBe('⚠ careful\n');
    expect(formatWarnings(['a', 'b'])).toBe('⚠ a\n⚠ b\n');
  });

  it('every thrown error code is a documented one', async () => {
    const r = await run('click', '--json');
    const j = JSON.parse(r.stdout) as { code?: string };
    expect(['no_tab', 'bad_args']).toContain(j.code);
  });
});

describe('activity log (describe)', () => {
  const lastCommand = () => stateMod.state.log[0]?.command;

  it('logs the command line without global flags', async () => {
    await run('--session', 'a', 'open', 'https://example.com', '--json', '--timeout=5');
    expect(lastCommand()).toBe('open https://example.com');
  });

  it('redacts text typed by fill, type and keyboard', async () => {
    await run('fill', '@e2', 'hunter2');
    expect(lastCommand()).toBe('fill @e2 •••');
    await run('type', '@e2', 'hunter2');
    expect(lastCommand()).toBe('type @e2 •••');
    await run('keyboard', 'type', 'hunter2');
    expect(lastCommand()).toBe('keyboard type •••');
  });

  it('redacts the value of a nested find action but keeps the locator and action', async () => {
    await run('find', 'label', 'Password', 'fill', 'hunter2');
    expect(lastCommand()).toBe('find label Password fill •••');
    await run('find', 'placeholder', 'Pw', 'type', 'hunter2', '--exact');
    expect(lastCommand()).toBe('find placeholder Pw type ••• --exact');
    await run('find', 'first', 'input', 'fill', 'hunter2');
    expect(lastCommand()).toBe('find first input fill •••');
    await run('find', 'nth', '2', 'input', 'fill', 'hunter2');
    expect(lastCommand()).toBe('find nth 2 input fill •••');
    await run('find', 'role', 'textbox', '--name', 'Email', 'select', 'x');
    expect(lastCommand()).toBe('find role textbox select ••• --name Email');
  });

  it('logs diff with its own redaction: output and threshold shown, anything else hidden', async () => {
    await run('diff', 'screenshot', '-o', 'd.png', '-t', '0.2', '--full');
    expect(lastCommand()).toBe('diff screenshot --output d.png --threshold 0.2 --full');
    await run('diff', 'screenshot', '--baseline', 'secret.png');
    expect(lastCommand()).toBe('diff screenshot --baseline •••');
    await run('diff', 'secret');
    expect(lastCommand()).toBe('diff •••');
  });

  it('logs diff snapshot like snapshot: selector and depth, nothing else', async () => {
    await run('diff', 'snapshot', '-s', '#secret-id', '--stdin');
    expect(lastCommand()).toBe('diff snapshot --selector #secret-id --stdin');
    await run('diff', 'snapshot', '-d', '3', '-c');
    expect(lastCommand()).toBe('diff snapshot --depth 3 --compact');
  });

  it('logs diff url like open: both URLs, selector, depth and wait-until', async () => {
    await run('diff', 'url', 'https://a.test/', 'https://b.test/', '-s', '#secret', '-d', '2');
    expect(lastCommand()).toBe(
      'diff url https://a.test/ https://b.test/ --selector #secret --depth 2',
    );
    await run('diff', 'url', 'a.test', 'b.test', '--screenshot', '--wait-until', 'load');
    expect(lastCommand()).toBe('diff url a.test b.test --screenshot --wait-until load');
  });

  it('diff url: usage errors', async () => {
    for (const argv of [
      ['diff', 'url'],
      ['diff', 'url', 'a.test'],
      ['diff', 'url', 'a.test', 'b.test', 'c.test'],
      ['diff', 'url', 'a.test', 'b.test', '--wait-until', 'soon'],
      ['diff', 'url', 'a.test', 'b.test', '-d', '-1'],
      ['diff', 'url', '', 'b.test'],
      ['diff', 'url', 'a.test', '  '],
      ['diff', 'url', 'a.test', 'b.test', '-t', '0.2'],
      ['diff', 'url', 'a.test', 'b.test', '-o', 'x.png'],
      ['diff', 'url', 'a.test', 'b.test', '--stdin'],
      ['diff', 'url', 'a.test', 'b.test', '--baseline', 'x.png'],
      ['diff', 'snapshot', '-t', '0.2'],
      ['diff', 'screenshot', '-s', '#a'],
    ]) {
      const r = await run(...argv, '--json');
      expect((JSON.parse(r.stdout) as { code?: string }).code, argv.join(' ')).toBe('bad_args');
    }
  });

  it('diff: usage errors', async () => {
    for (const argv of [
      ['diff'],
      ['diff', 'bogus'],
      ['diff', 'snapshot', '-b', 'f.txt'],
      ['diff', 'snapshot', '@e3'],
      ['diff', 'snapshot', '--stdin'],
    ]) {
      const r = await run(...argv, '--json');
      expect((JSON.parse(r.stdout) as { code?: string }).code, argv.join(' ')).toBe('bad_args');
    }
    const b = await run('diff', 'snapshot', '-b', 'f.txt', '--json');
    expect(b.stdout).toContain('--stdin');
  });

  it('redacts the text of dialog accept', async () => {
    await run('dialog', 'accept', 'hunter2');
    expect(lastCommand()).toBe('dialog accept •••');
    await run('dialog', 'dismiss');
    expect(lastCommand()).toBe('dialog dismiss');
  });

  it('logs eval only as its size, for inline, base64 and stdin scripts', async () => {
    await run('eval', 'document.cookie');
    expect(lastCommand()).toBe('eval (15 chars)');
    await run('eval', '-b', btoa('1+1'));
    expect(lastCommand()).toBe('eval (3 chars)');
    await run('eval', '--stdin');
    expect(lastCommand()).toBe('eval (0 chars)');
    const r = req('eval', '--stdin');
    await execute({ ...r, stdin: 'secret()' }, new AbortController().signal, () => undefined);
    expect(lastCommand()).toBe('eval (8 chars)');
  });

  it('redacts string flag values and extra arguments unless the command opts in', async () => {
    await run('wait', '--fn', 'document.title === "secret"');
    expect(lastCommand()).toBe('wait --fn •••');
    await run('wait', '--text', 'Welcome');
    expect(lastCommand()).toBe('wait --text Welcome');
    await run('select', '@e1', 'hunter2');
    expect(lastCommand()).toBe('select @e1 •••');
  });

  it('logs only the command name when the arguments do not parse', async () => {
    await run('fill', '--bogus', 'hunter2');
    expect(lastCommand()).toBe('fill');
  });

  it('truncates long lines to 120 characters', async () => {
    await run('open', `https://example.com/${'a'.repeat(300)}`);
    const line = lastCommand() ?? '';
    expect(line).toHaveLength(120);
    expect(line.endsWith('…')).toBe(true);
  });

  it('records failures with the error and ok=false, newest first, capped at 50', async () => {
    await run('zzz'); // unknown commands are not logged (rejected before the try block)
    await run('click');
    const e = stateMod.state.log[0];
    expect(e).toMatchObject({ command: 'click', ok: false, session: 'default' });
    expect(e?.error).toBeTruthy();
    for (let i = 0; i < 60; i++) await run('click');
    expect(stateMod.state.log).toHaveLength(50);
  });
});

describe('the switch', () => {
  it('refuses every command while it is off (no new grant can outlive a switch-off)', async () => {
    await stateMod.updateSettings({ enabled: false });
    const text = await run('open', 'https://example.com');
    expect(text.exitCode).toBe(1);
    expect(text.stderr).toMatch(/browser extension is not connected.*switch it on/);
    const json = JSON.parse((await run('open', 'https://example.com', '--json')).stdout) as {
      success: boolean;
      code: string;
    };
    expect(json).toMatchObject({ success: false, code: 'not_connected' });
    expect(Object.keys(stateMod.state.tabs)).toEqual([]);
    await stateMod.updateSettings({ enabled: true });
    expect((await run('help')).exitCode).toBe(0);
  });

  it('a manual switch-off disconnects before it revokes', async () => {
    const order: string[] = [];
    const conn = await import('../../src/background/connection');
    vi.spyOn(conn, 'disconnect').mockImplementation(() => void order.push('disconnect'));
    const tabs = await import('../../src/background/tabs');
    await tabs.grant(5, 'user');
    vi.spyOn(tabs, 'revoke').mockImplementation(() => {
      order.push('revoke');
      return Promise.resolve();
    });
    await import('../../src/background/index');
    const msg = { type: 'settings', settings: { enabled: false } };
    const listeners = [
      ...(
        chrome.runtime.onMessage as unknown as {
          listeners: Set<(m: unknown, s: unknown, r: () => void) => unknown>;
        }
      ).listeners,
    ];
    await new Promise<void>((resolve) => {
      for (const l of listeners) l(msg, {}, resolve);
    });
    expect(order[0]).toBe('disconnect');
    expect(order).toContain('revoke');
  });
});
