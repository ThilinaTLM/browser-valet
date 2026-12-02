# Extension-owned switch, proxy tied to connected browsers, multiple browsers

**Status:** Accepted · **Labels:** runtime, protocol, security, cli

## Problem

- The proxy decides when the extension switches off: on idle exit (`bye idle`), on `bvl stop`
  (`bye stop`), and on any connection that ends without `bye restart` (crash, kill, replacement).
  A proxy crash or a CLI upgrade glitch therefore costs the user a click in the popup, and the
  idle policy lives in a process the user cannot see or configure.
- The proxy accepts one extension; the newest connection replaces the old one. Two browsers (or two
  profiles) that are both switched on cannot be used, and there is no way to pick one.

## Design

### Ownership

- **Only the user switches the extension on** (popup), unchanged.
- **The extension alone switches itself off**: when the user flips the switch, on a fresh start
  (`loadState`, unchanged), and after its own idle timeout. Nothing the proxy or the CLI does
  switches it off. `bye` is removed from the protocol.
- **The proxy lives as long as it is used**: it exits after 60 s of being fully quiet.

### Extension

- **Connecting.** While switched on, the extension connects to the proxy or keeps retrying every
  1 s until one is available (unchanged). Any end of a connection (crash, `bvl stop`, version
  restart, liveness drop, replacement) just leads to a retry. The 20 s keep-alive already calls an
  extension API whether or not a socket is open, so the worker stays awake while retrying.
- **Idle switch-off.** Setting `idleOffMinutes` in `chrome.storage.local`, choices 5 / 10 / 30 /
  60, default 10; there is no "never" (the switch is the emergency stop, so control always ends).
  - Activity: a `req` arriving and a `res` being sent. Pings, status probes and reconnects are not
    activity.
  - The timer does not run while a request is in flight or an approval is pending; it restarts from
    the moment the last one ends.
  - `lastUse` (ms) is kept in `state.conn` (`chrome.storage.session`) and set when switching on. It
    is checked on the 30 s `bvl-keepalive` alarm and by a `setTimeout` for the exact moment, so a
    worker restart does not lose it.
  - On expiry: `setEnabled(false, 'idle')`, which revokes all grants, denies pending approvals and
    disconnects.
- **Off reasons.** `OffReason` becomes `'idle'` only (`stopped` and `lost` go). The popup shows
  "No bvl activity for N minutes, so the extension switched itself off." and, while on, when it will
  switch off ("Switches off after 10 min without bvl use").
- **Browser id.** On first run the extension generates `browserId`: 4 lowercase hex characters,
  stored in `chrome.storage.local`, never regenerated. Each browser profile has its own storage and
  so its own id. It is sent in the auth `info` and shown in the popup.

### Proxy

- **Many extensions.** `State.ext: Option<Ext>` becomes a list keyed by `browserId`. A connection
  with an id that is already connected replaces that entry (the same browser reconnecting, e.g. after
  a worker restart); a new id is added. Liveness probe, silence limit, `lost` and `update` all work
  per browser.
- **Current browser.** `current: Option<browserId>`, in memory only:
  - Set to the first browser that connects when there is no current one.
  - Later browsers never take over by connecting.
  - When the current browser closes its connection cleanly (switched off), the earliest-connected
    remaining browser becomes current.
  - When it is lost (`unresponsive` / `vanished`), it stays current for `BVL_EXT_WAKE_MS` (65 s);
    requests wait for it as today. Only then does the next browser take over.
  - `bvl browser switch` sets it to any connected browser.
- **Routing.** A `req` goes to the browser named in its envelope `browser` field (see CLI), else to
  the current one. A named browser that is not connected is waited for like today
  (`BVL_EXT_WAIT_MS`), then fails with `not_connected` and the list of connected browsers.
- **Hint.** While more than one browser is connected, the first `req` after the set of connected
  browsers changes gets one `event`: `note: 2 browsers connected, using Google Chrome 131 (a3f9); see
  bvl browser list`.
- **Exit.** The proxy exits after `BVL_EXIT_AFTER_MS` (default 60 000) of continuous quiet: no
  extension connected, no CLI connection open, no request pending, no loss inside its wake window.
  Any of these resets the countdown. `--idle-timeout`, `BVL_IDLE_TIMEOUT` and `idleTimeoutSecs` are
  removed. `bvl status` still starts a proxy; with the extension off it exits again 60 s later.
- **Shutdown** (`bvl stop`, `unpair`, version restart): fails in-flight requests and cancels them
  as today, closes every extension connection without a `bye`, and exits. Extensions stay on and
  retry; after `unpair` they fail auth and keep retrying until re-paired.

### CLI

- `bvl browser [list] [--json]` (CLI-local): one line per connected browser,
  `a3f9  Google Chrome 131  v0.9.0  (current)`, plus `lost, waiting up to N s` for a lost current
  browser. `--json`: `{success, data: {browsers: [{id, browser, extVersion, managed, current, lost?}]}}`.
- `bvl browser switch <id|name-prefix>` (CLI-local): matches an id exactly, else a case-insensitive
  prefix of the browser name (`brave`, `google`); ambiguous or no match is `bad_args` with the list.
  Prints `✓ Using Brave 131 (7c02)`.
- `--browser <id|name-prefix>` anywhere in argv, or `BVL_BROWSER`, picks the browser for one command
  or one agent. The CLI removes `--browser <v>` from argv (like it already inspects `--json` and
  `--stdin`) and sends it as `req.browser`; the flag wins over the env var. The proxy resolves the
  prefix. The extension never sees it; its help lists it among the global flags.
- `bvl status` lists all browsers like `browser list`; `doctor` checks that at least one is connected.

### Protocol changes

| Message | Change |
|---|---|
| ext `auth.info` | adds `browserId` |
| `bye` | removed |
| CLI `req` envelope | adds optional `browser` |
| `status` reply | `ext` is the current browser (or `null`), adds `exts: [{id, browser, extVersion, managed, current}]`; `extLost` refers to the current browser; `proxy.idleTimeoutSecs` removed |
| new CLI → proxy `{"t":"browsers"}` | reply `{"t":"browsers","browsers":[…]}` (same entries as `exts`, probed) |
| new CLI → proxy `{"t":"select","browser":"<id or prefix>"}` | reply `{"t":"ok","browser":{…}}` or `{"t":"error","error":"…","code":"bad_args"}` |

Single-version rule (principle 4): CLI, proxy and extension change together. A previous managed
extension still gets updated through `update`; until it reloads it may switch itself off when its
connection ends, which the user fixes once in the popup.

## Security

- The switch keeps its role as the user's emergency stop. Switching off still revokes every grant.
- **Relaxation (needs sign-off):** grants no longer end when the proxy stops, crashes or idles out;
  they end when the user switches off, the browser restarts or the extension reloads, or after the
  idle timeout (≤ 60 min, default 10 min) without bvl use. Today they end at the latest
  `BVL_IDLE_TIMEOUT` (600 s) after the last request, or never with `BVL_IDLE_TIMEOUT=0`. Only a
  peer holding the pairing secret can use them in either case.
- `bvl browser switch` and `--browser` only reach browsers the user has switched on; consent and
  grants stay per browser.

## Docs to update when implemented

`protocol.md` (auth info, `bye`, routing, status, new messages), `runtime.md` (switch table,
lifetimes, proxy exit), `security.md` (switch rule, grant lifetime), `glossary.md` (browser id,
current browser), `automation.md` (global `--browser` flag), `cli/skills/core/` (off/idle wording,
`browser` commands), the not-connected texts in `proxy.rs`, `dispatch.ts`, `main.rs`, `doctor.rs`,
`setup.rs`, `help.rs`.

## Tests

- `cli/tests/relay.rs`: two extensions connect, routing to current and to `--browser`; first stays
  current; clean close hands over; loss keeps the slot for the wake window; same id replaces; exit
  after quiet and not while a CLI or a loss window is open; no `bye` on shutdown; `browsers` /
  `select` replies and ambiguous prefix.
- Extension unit tests: no switch-off on any connection end; idle switch-off after the configured
  time, paused while in flight or an approval is pending, surviving a worker restart; `browserId`
  generated once.
