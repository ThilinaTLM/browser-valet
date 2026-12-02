# Runtime, state and updates

Process lifetimes, where state lives, persisted files, and the self-update flow. Code:
`cli/src/{main,proxy,embed}.rs` and `extension/src/background/{state,connection,index}.ts`.
Message formats: [protocol.md](protocol.md).

## Rules

- **MUST** keep the proxy free of durable state. Its memory holds only the extension connections, the current browser, recorded losses, pending requests and the exit clock. *Why:* the CLI starts it on demand and it exits when quiet. Anything stored there would be lost silently.
- **MUST** keep the managed folder path (`<data>/browser-valet/extension`) and the `config.json` / `pairing.json` keys (`secret`, `port`) stable once released. *Why:* the user picked that folder once in Load unpacked. Moving it or renaming keys strands every install. (It moved from `<config>` to `<data>` before the first release.)
- **MUST** auto-update only managed extensions, and only when the binary embeds an extension of a different version. *Why:* a dev build loaded from `extension/dist` must never be overwritten. `bvl status` only reports its mismatch.
- **Default:** new fields in the extension's `State` must have a default in `initial()`, or be optional and treated as absent by every reader (`refDocStart`). *Why:* stored and handed-off state is spread over `initial()`, so state from an older version lacks the field.
- **Default:** `State.sessions[s].sites` (hosts the session has visited, for `navigate-new-site`) and `Approval.action` are optional; code treats a missing value as empty/none, so state from an older version still loads.
- **Default:** the user's guardrail policy (`guardrails` in `chrome.storage.local`: `maxOutput`, `contentBoundaries`, `allowedDomains`, `confirm`) is read by `loadGuardrails` through `sanitize`, so a missing or malformed key falls back to `DEFAULT_GUARDRAILS` (everything off). It is not part of `State`, so it is untouched by handoff and by revoke. *Why:* it is the user's setting, not session state; turning the switch off must not erase it.
- **Default:** one connection per `browserId`; several browsers can be connected and one is current (rules in [protocol.md](protocol.md#extension-connection)). The current choice lives only in proxy memory: the proxy exits only when no browser is connected, so nothing worth keeping is lost. *Why:* most users run one browser and never see the choice; `bvl browser switch`, `--browser` and `BVL_BROWSER` cover the rest.

## The on/off switch

`settings.enabled` (`chrome.storage.local` `enabled`) is the popup's switch. Only the user switches it on, and only the extension switches it off: the proxy and the CLI never do. Code: `switch.ts` (`setEnabled`, `revokeAll`, `refreshIcon`), `idle.ts` (idle switch-off), `connection.ts` (`onclose`), `state.ts` (`loadState`).

| Event | Switch |
|---|---|
| First install, browser start, extension reloaded or re-enabled in Chrome (no `chrome.storage.session` `state` and no handoff) | forced **off** in `loadState` |
| Service-worker restart (session `state` exists), self-update reload (handoff restored) | unchanged |
| No bvl activity for `idleOffMinutes` (5 / 10 / 30 / 60, default 10; popup setting in `chrome.storage.local`) | **off**, `conn.offReason` = `idle` |
| Any connection end: `bvl stop`, `unpair`, version restart, proxy crash or quiet exit, liveness drop, the extension's own `disconnect()` or self-update | unchanged; reconnects (retries every 1 s while on) |
| An extension from before this change, until it has updated, still switches off when its connection ends | **off** once; the user switches it on again |
| Never authenticated (no proxy listening, auth failed) | unchanged; keeps retrying (every 1 s, 5 s after an auth failure) |
| User flips the switch | as set; switching on clears `offReason` |

- **MUST** go through `setEnabled` for every change: it persists `enabled`, revokes all control when switching off, records `offReason` and updates the toolbar icon and title. *Why:* manual and automatic off must behave the same (see [security.md](security.md#consent-model)).
- **MUST NOT** switch on from anything but the popup's `settings` message. *Why:* switching on is the user's decision.
- **MUST** keep the idle switch-off without a "never" choice. *Why:* the switch is the emergency stop, so control must always end eventually (see [security.md](security.md#consent-model)).
- **Idle clock** (`idle.ts`). Activity is a `req` arriving and a `res` being sent; pings, probes and reconnects are not. The clock does not run while a request is in flight (an approval prompt is always inside one) and restarts when the last one ends. `conn.lastUse` (ms, `chrome.storage.session`) is set on switch-on, kept through a handoff (a missing one counts as now), and checked by a precise `setTimeout` and the 30 s `bvl-keepalive` alarm, so a worker restart does not lose it. Changing `idleOffMinutes` does not reset it; a shorter limit that has already passed switches off at once. Expiry logs `switched off: no bvl activity for N min`.
- **Browser id.** `browserId` (4 hex characters, `chrome.storage.local`) is generated once by `loadState` and sent in the auth `info`. Each profile has its own. The popup shows it.
- The toolbar icon is the grey `icons/icon-off-*.png` while off. The manifest's `default_icon` is the off icon, so the icon is right before the worker runs; `refreshIcon` sets the normal one when on.
- A killed service worker runs no `onclose`, so it stays on and reconnects. The 20 s keep-alive makes this rare.

## Lifetimes

| Process / store | Lifetime | Survives |
|---|---|---|
| CLI | one command | — |
| Proxy | started detached by the CLI on demand. Exits after `BVL_EXIT_AFTER_MS` (default 60 s) with no browser connected, no CLI connection, no request in flight and no loss in its wake window. Switched-on extensions keep it alive. | nothing; it holds no durable state |
| Extension service worker | killed by Chrome when idle. The 20 s keep-alive ping and a 30 s alarm limit this. | `chrome.storage.session` |
| `chrome.storage.session` `state` (tabs, grants, sessions, refs, iframe sessions, frame scope, approvals, log) | until the extension is reloaded or disabled, or the browser restarts | SW and proxy restarts; self-update (via handoff). Approvals are dropped on every load; iframe sessions are dropped on handoff |
| `chrome.storage.local` (`secret`, `port`, `enabled`, `paired`, `handoff`, `updateTried`, `guardrails`, `idleOffMinutes`, `browserId`) | persistent | everything except uninstall (`enabled` is reset to off on a fresh start, see [The on/off switch](#the-onoff-switch)) |
| In memory (debugger attachments, console/error and network buffers, approval waiters, in-flight requests, held modifier keys) | SW lifetime | nothing |

## Persisted files (CLI side)

Only settings live in the config directory. Files `bvl` generates go to the data directory, logs to the state directory (`cli/src/main.rs`: `config_dir`, `data_dir`, `state_dir`):

| Directory | Source | Linux | macOS | Windows |
|---|---|---|---|---|
| `<config>` | `dirs::config_dir()` | `~/.config/browser-valet` | `~/Library/Application Support/browser-valet` | `%APPDATA%\browser-valet` |
| `<data>` | `dirs::data_local_dir()` | `~/.local/share/browser-valet` | `~/Library/Application Support/browser-valet` | `%LOCALAPPDATA%\browser-valet` |
| `<state>` | `dirs::state_dir()`, else `data_local_dir()` | `~/.local/state/browser-valet` | `~/Library/Application Support/browser-valet` | `%LOCALAPPDATA%\browser-valet` |

Linux honours `$XDG_CONFIG_HOME`, `$XDG_DATA_HOME` and `$XDG_STATE_HOME`. The data dir is Local, not Roaming, on Windows, because the browser loads the managed folder from this machine. Overrides: `BVL_CONFIG_DIR` replaces `<config>`; `BVL_DATA_DIR` replaces `<data>` and `<state>`. If only `BVL_CONFIG_DIR` is set, `<data>` and `<state>` use it too, so a test that sets only that never touches the user's real folders.

| File | Dir | Content | Notes |
|---|---|---|---|
| `config.json` | config | `{secret, port}` | mode 0600; a missing secret means "not paired" |
| `extension/` | data | the embedded extension, written by `setup` and the proxy | managed folder; stale files are removed, except `pairing.json` |
| `extension/pairing.json` | data | `{secret, port}` | mode 0600; written last, after the files are consistent |
| `skills/<name>/`, `skills/.version` | data | expanded skills | rewritten when `.version` differs |
| `proxy.log` | state | stderr of the detached proxy | for humans only |

## Version alignment and self-update

```mermaid
sequenceDiagram
  participant C as new bvl CLI
  participant P as proxy
  participant E as extension (old)
  C->>P: auth → welcome(version old)
  C->>P: shutdown; start own proxy; reconnect once
  E->>P: auth(info.managed, extVersion old)
  P->>P: rewrite managed folder + pairing.json
  P->>E: update(version)
  E->>E: wait for in-flight (≤120 s), save handoff, runtime.reload()
  E->>P: reconnect as new version, restore handoff (<60 s old)
```

- After a handoff restore, the extension ignores `canceled_by_user` detaches for 5 s, because a reload drops all debugger attachments. It re-attaches lazily.
- Pending approvals are dropped on handoff, because their CLI waiters are gone. Grants carry over.
- If an update fails to take effect, `updateTried` stops retries to the same version for 10 minutes.

Request lifecycle rules (in the proxy):

- Every `req` is owned by a drop guard in `request`. On any exit (final `res`, failed write to the CLI, CLI disconnect, cancelled task) it removes the pending entry, and if the entry was still pending it sends `cancel` to the extension. A request that was already answered or failed is never cancelled twice.
- `shutdown` fails every pending request with a `res` (exit 1, "proxy is shutting down") and sends `cancel` to the extension, then waits up to 1 s for those replies to be written before exiting.
- A CLI that sees a different proxy version asks `status` first. If `proxy.pending` is above 0 it does **not** restart the proxy: it exits with an error naming the conflict. Use one bvl version at a time; otherwise two versions would restart each other's proxy in a loop. A proxy without `pending` (older) counts as idle.

## Gotchas

- `bvl status` starts a proxy if none is running, so that it can report the extension. This is intended: any `bvl` command would start it anyway. It then polls the proxy's `status` for up to 2.5 s until an extension is connected, because the extension retries about once a second and would otherwise be reported as not connected on the first run.
- On Windows the proxy is spawned with `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP`. On Unix it gets its own process group. This path has no automated tests.
- `BVL_EXT_WAIT_MS` (how long a request waits for an extension, default 10 s) is a test hook that production code also reads.
- Writing the managed folder is synchronous inside the async proxy. That is fine at its size, but don't add heavy work there.
- `chrome.storage.session` has a 10 MB quota, and the whole `state`, including refs, is rewritten on every change (coalesced per microtask). Keep refs and the log bounded.

## Change risk

| Area | Risk | Required care |
|---|---|---|
| Managed folder path, persisted file keys | High | stay compatible or migrate; test with `cli/tests/relay.rs` update tests |
| Update/handoff flow | Medium | manual test of an old managed extension updating with an agent tab open |
| `State` shape | Medium | defaults in `initial()`; test handoff from the previous version |
| Proxy exit clock, ext wait, retry intervals | Low | relay tests |
| Idle switch-off, current-browser rules | Medium | unit tests (`connection.test.ts`), relay tests; it decides how long grants live |

## Dead service worker

Closing a tab the extension knows about (shared or agent tab; debugger attached or not; also a denied one)
often wedges the extension's service worker: its JavaScript, timers and WebSocket still run, but every
`chrome.*` call hangs; Chrome ends it about 15–30 s later and nothing restarts it until the next browser event,
the popup or the 30 s alarm (`bvl-keepalive`; Chrome's minimum). Recovery takes about 30 s in E2E. It is not
caused by our `debugger.detach` (skipping it changes nothing), and a minimal extension that attaches the
debugger does not do it, so it is treated as a Chrome behaviour to live with. Measures:

- The proxy checks liveness with `ping`/`pong`, answered only after an extension API call has returned, and
  reports `ext: null` plus `extLost` for such a worker ([protocol.md](protocol.md#extension-connection)).
  Requests wait up to 65 s for it to come back instead of being lost.
- `connect()` in the extension calls an extension API first (5 s limit), so a wedged worker never reconnects
  looking healthy, and `connecting` cannot stay set.
- The worker restores its state from `chrome.storage.session`, so a restart loses only requests in flight.
