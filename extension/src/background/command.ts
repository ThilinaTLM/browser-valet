// Command definitions, argument parsing, and the per-request context.

import type { CliRequest, ConfirmCategory } from '../shared';
import * as cdp from './cdp';
import { UserError } from './errors';
import { meta, peekSession, session as sessionState } from './state';
import { isControlled } from './tabs';

export interface Flag {
  name: string;
  short?: string;
  /** `bool` flags take no value. */
  type: 'bool' | 'string';
  desc: string;
}

export interface Command {
  name: string;
  aliases?: string[];
  group: string;
  usage: string;
  summary: string;
  flags?: Flag[];
  /** Behaviour notes for `<cmd> --help` (what it waits for, when it fails, what it prints). */
  details?: string;
  /** Example command lines for `<cmd> --help`. */
  examples?: string[];
  /**
   * Activity-log redaction (see security.md). By default only the first `show` positional
   * arguments (default 1: the target or subcommand) and the flags named in `showFlags` are
   * logged; every other argument is replaced by `•••`. A new command therefore logs no free
   * text until it opts in. Use `Infinity` for commands whose arguments are never user text.
   */
  show?: number;
  showFlags?: string[];
  /** Full override of the logged arguments (after the command name), for nested or special syntax. */
  log?(a: Args, req: CliRequest): string[];
  run(ctx: Ctx, args: Args): Promise<Result | undefined>;
}

/** `text` is the human output (default "✓ Done"); `data` is the --json payload. */
export interface Result {
  text?: string;
  data?: unknown;
  /**
   * Non-fatal side information (a dialog blocking the page, a truncated capture, …). Printed on
   * stderr as `⚠ …`, so stdout stays the result only.
   */
  warning?: string | string[];
}

export const GLOBAL_FLAGS: Flag[] = [
  { name: 'json', type: 'bool', desc: 'Machine-readable output: {success, data, error}' },
  { name: 'session', type: 'string', desc: 'Session name (default: $BVL_SESSION or "default")' },
  {
    name: 'browser',
    type: 'string',
    desc: 'Browser to use when several are connected (see bvl browser list); also $BVL_BROWSER',
  },
  {
    name: 'timeout',
    type: 'string',
    desc: 'Timeout in ms for waits and navigation (default 25000)',
  },
  {
    name: 'confirm-actions',
    type: 'string',
    desc: 'Comma-separated categories needing the user to click Allow: eval, upload, navigate-new-site',
  },
  {
    name: 'allowed-domains',
    type: 'string',
    desc: 'Comma-separated domain patterns agent navigation may reach (narrows the popup policy)',
  },
  {
    name: 'content-boundaries',
    type: 'bool',
    desc: 'Wrap page-derived output in nonce markers (not a security boundary)',
  },
  {
    name: 'max-output',
    type: 'string',
    desc: 'Truncate each output text to this many characters (default: the popup setting)',
  },
  {
    name: 'screenshot-format',
    type: 'string',
    desc: 'Screenshot image format: png (default) or jpeg (screenshot)',
  },
  {
    name: 'screenshot-quality',
    type: 'string',
    desc: 'Screenshot JPEG quality 0-100, default 80 (screenshot)',
  },
  {
    name: 'screenshot-dir',
    type: 'string',
    desc: 'Directory for generated screenshot file names (screenshot)',
  },
  { name: 'help', short: 'h', type: 'bool', desc: 'Show help' },
];

export class Args {
  constructor(
    readonly pos: string[],
    private readonly flags: Map<string, string | true>,
  ) {}

  /** Flags that were given, in the order of the command line, excluding the global ones. */
  given(): [name: string, value: string | true][] {
    return [...this.flags].filter(([n]) => !GLOBAL_FLAGS.some((f) => f.name === n));
  }

  has(name: string): boolean {
    return this.flags.has(name);
  }

  str(name: string): string | undefined {
    const v = this.flags.get(name);
    return typeof v === 'string' ? v : undefined;
  }

  num(name: string): number | undefined {
    const v = this.str(name);
    if (v === undefined) return undefined;
    const n = Number(v);
    if (!Number.isFinite(n)) throw new UserError(`--${name} must be a number`, 'bad_args');
    return n;
  }

  /** Positional argument `i`, or a usage error naming it. */
  need(i: number, what: string): string {
    const v = this.pos[i];
    if (v === undefined) throw new UserError(`Missing ${what}`, 'bad_args');
    return v;
  }
}

export const REDACTED = '•••';

/** The arguments of `cmd` as the activity log shows them (secrets and free text redacted). */
export function logArgs(cmd: Command, a: Args, req: CliRequest): string[] {
  if (cmd.log) return cmd.log(a, req);
  const show = cmd.show ?? 1;
  const out = a.pos.map((p, i) => (i < show ? p : REDACTED));
  for (const [n, v] of a.given()) {
    out.push(`--${n}`);
    if (v !== true) out.push(cmd.showFlags?.includes(n) ? v : REDACTED);
  }
  return out;
}

/** Optimal-string-alignment distance (Damerau-Levenshtein, adjacent transposition counts 1). */
export function editDistance(a: string, b: string): number {
  const at = (row: number[], i: number): number => row[i] ?? 0;
  let prev2: number[] = [];
  let prev: number[] = Array.from({ length: b.length + 1 }, (_, j) => j);
  for (let i = 1; i <= a.length; i++) {
    const cur: number[] = [i];
    for (let j = 1; j <= b.length; j++) {
      const cost = a[i - 1] === b[j - 1] ? 0 : 1;
      let v = Math.min(at(prev, j) + 1, at(cur, j - 1) + 1, at(prev, j - 1) + cost);
      if (i > 1 && j > 1 && a[i - 1] === b[j - 2] && a[i - 2] === b[j - 1]) {
        v = Math.min(v, at(prev2, j - 2) + 1);
      }
      cur[j] = v;
    }
    prev2 = prev;
    prev = cur;
  }
  return at(prev, b.length);
}

/**
 * The closest candidate to a mistyped `input`: a prefix match (input of 2+ chars), else the
 * smallest edit distance ≤ 2 (≤ 1 for inputs shorter than 4 chars). Ties go to the first.
 */
export function suggest(input: string, candidates: readonly string[]): string | undefined {
  const x = input.toLowerCase();
  if (!x) return undefined;
  if (x.length >= 2) {
    const p = candidates.find((c) => c.startsWith(x) && c !== x);
    if (p) return p;
  }
  const max = x.length < 4 ? 1 : 2;
  let best: string | undefined;
  let bestD = max + 1;
  for (const c of candidates) {
    const dist = editDistance(x, c);
    if (dist < bestD) {
      best = c;
      bestD = dist;
    }
  }
  return best;
}

export function parseArgs(argv: string[], flags: Flag[]): Args {
  const all = [...flags, ...GLOBAL_FLAGS];
  const pos: string[] = [];
  const out = new Map<string, string | true>();
  for (let i = 0; i < argv.length; i++) {
    const tok = argv[i] ?? '';
    if (tok === '--') {
      pos.push(...argv.slice(i + 1));
      break;
    }
    // Negative numbers and lone "-" are values, not flags.
    if (!tok.startsWith('-') || tok === '-' || /^-\d/.test(tok)) {
      pos.push(tok);
      continue;
    }
    let name: string;
    let inline: string | undefined;
    if (tok.startsWith('--')) {
      const eq = tok.indexOf('=');
      name = eq === -1 ? tok.slice(2) : tok.slice(2, eq);
      if (eq !== -1) inline = tok.slice(eq + 1);
    } else {
      const shorts = tok.slice(1);
      // Combined boolean shorts: -ic
      if (
        shorts.length > 1 &&
        [...shorts].every((c) => all.find((f) => f.short === c)?.type === 'bool')
      ) {
        for (const c of shorts) out.set(all.find((f) => f.short === c)?.name ?? c, true);
        continue;
      }
      name = all.find((f) => f.short === shorts)?.name ?? '';
      if (!name) throw new UserError(`Unknown flag: ${tok}`, 'bad_args');
    }
    const spec = all.find((f) => f.name === name);
    if (!spec) {
      const near = suggest(
        name,
        all.map((f) => f.name),
      );
      throw new UserError(
        `Unknown flag: --${name}${near ? `. Did you mean --${near}?` : ''}`,
        'bad_args',
      );
    }
    if (spec.type === 'bool') {
      out.set(name, true);
    } else {
      const value = inline ?? argv[++i];
      if (value === undefined) throw new UserError(`--${name} needs a value`, 'bad_args');
      out.set(name, value);
    }
  }
  return new Args(pos, out);
}

// ---------------------------------------------------------------------------
// Context
// ---------------------------------------------------------------------------

export class Ctx {
  readonly files: { path: string; base64: string }[] = [];
  /** Tab touched by this command, for the activity log. */
  tabId: number | undefined;
  /** Narrowing flags from the command line (see guardrails.ts); the user's policy still applies. */
  agentAllowedDomains: string[] | undefined;
  /** Categories the agent asked to confirm with `--confirm-actions` (they add to the user's). */
  agentConfirm: ConfirmCategory[] | undefined;
  /** This command as the activity log shows it (redacted); what confirmation cards display. */
  described = '';

  constructor(
    readonly req: CliRequest,
    readonly session: string,
    readonly json: boolean,
    readonly timeout: number,
    readonly signal: AbortSignal,
    readonly progress: (text: string) => void,
  ) {}

  /** The session's current tab. Fails if there is none, it was revoked, or a dialog blocks it. */
  async tab(): Promise<number> {
    const id = peekSession(this.session)?.tab;
    if (id === undefined) {
      throw new UserError(
        'No tab yet. Run `bvl open <url>` to open one, or `bvl tab` to list tabs.',
        'no_tab',
      );
    }
    const tid = meta(id).tid;
    const exists = await chrome.tabs.get(id).then(
      () => true,
      () => false,
    );
    if (!exists)
      throw new UserError(
        `Tab ${tid} was closed. Run \`bvl open <url>\` or \`bvl tab\`.`,
        'tab_gone',
      );
    if (!isControlled(id)) {
      throw new UserError(
        `Tab ${tid} is not shared with the agent (the user revoked control). Run \`bvl tab ${tid}\` to ask again, or \`bvl open <url>\`.`,
        'revoked',
      );
    }
    const dialog = cdp.tabEvents(id).dialog;
    if (dialog) {
      throw new UserError(
        `A ${dialog.type} dialog is open: "${dialog.message}". Run \`bvl dialog accept\` or \`bvl dialog dismiss\`.`,
        'dialog_open',
      );
    }
    this.tabId = id;
    return id;
  }

  setTab(tabId: number): void {
    sessionState(this.session).tab = tabId;
    this.tabId = tabId;
  }

  private isAbsolute(p: string): boolean {
    return p.startsWith('/') || p.startsWith('\\') || /^[a-zA-Z]:[\\/]/.test(p);
  }

  /** Resolve a user path against the CLI's working directory. */
  path(p: string): string {
    if (p.startsWith('~')) return p; // left for the shell; we don't know $HOME reliably
    if (this.isAbsolute(p)) return p;
    const { cwd, sep } = this.req;
    return cwd.endsWith(sep) ? cwd + p : cwd + sep + p;
  }

  tmpPath(...parts: string[]): string {
    const { tmp, sep } = this.req;
    return [tmp.endsWith(sep) ? tmp.slice(0, -1) : tmp, ...parts].join(sep);
  }
}
