# Glossary

Project terms as used in code and docs.

| Term | Meaning here | Not to be confused with |
|---|---|---|
| activity log | The last 50 commands the extension ran (`state.log`), shown in the popup, with secret arguments redacted. See [security.md](security.md). | `proxy.log` (proxy stderr on disk) |
| agent tab | A tab with `control: 'agent'`. The agent opened it, or a controlled tab opened it. See [security.md](security.md). | shared tab |
| approval | A pending consent request for one tab (`state.approvals`), answered with Allow/Deny in the popup. See [security.md](security.md). | grant (the result of an approval) |
| browser id | `browserId`: 4 hex characters an extension generates once (`chrome.storage.local`), one per browser profile. Used by `bvl browser list/switch` and `--browser`. See [protocol.md](protocol.md#extension-connection). | Chrome's extension ID (pinned, the same everywhere) |
| `bvl` | The single Rust binary. It is the CLI, and with `bvl proxy` it is also the proxy. | the extension |
| current browser | The connected browser a `req` goes to when it names none. Held in proxy memory; the first to connect keeps it. See [protocol.md](protocol.md#extension-connection). | the session's current tab |
| CLI-local command | A command the CLI handles itself (`setup`, `skills`, `pair`, `status`, `doctor`…). Every other command is forwarded as a `req`. See [protocol.md](protocol.md). | command (runs in the extension) |
| control / grant | Per-tab permission (`TabMeta.control`: `'agent'` or `'user'`) plus the `owner` session. Removed by revoke. | Chrome extension permissions |
| ext | The extension's role on the wire (`role: "ext"`). See [protocol.md](protocol.md). | — |
| handoff | Extension state copied to `chrome.storage.local` before a self-update reload, then restored if it is under 60 s old. See [runtime.md](runtime.md). | session storage |
| managed | The extension runs from the folder that `bvl setup` wrote, with `pairing.json` present. Only managed extensions are auto-updated. See [runtime.md](runtime.md). | a dev build loaded from `extension/dist` |
| idle switch-off | The extension switching itself off after `idleOffMinutes` without bvl use. See [runtime.md](runtime.md#the-onoff-switch). | the proxy's quiet exit |
| `pairing.json` | `{secret, port}` in the managed folder. It overrides the secret and port stored in the extension. | `config.json` (the CLI's copy of the secret) |
| prime | Forcing one frame in a hidden tab (a 1×1 capture) so trusted input is delivered. See [automation.md](automation.md). | — |
| proxy | `bvl proxy`: a relay on `127.0.0.1` with no durable state (only connections, the current browser, in-flight requests and the exit clock) that exits after 60 s with no browser, CLI or request. | an HTTP proxy |
| ref (`@eN`) | Element handle from a `snapshot` of a tab. Stable for the same element and monotonic per session; a navigation clears the tab's refs but never reuses numbers. See [automation.md](automation.md). | tab id (`tN`) |
| revoke | Removing control from a tab (popup Stop, closing the debug bar, `close`), which also detaches the debugger. | closing the tab |
| session | A named agent context (`--session`, `BVL_SESSION`, default `default`) with a current tab. It lives in the extension. | browser session, `chrome.storage.session` |
| shared tab | A tab the user approved (`control: 'user'`). `open <url>` never navigates it. | agent tab |
| tab id (`tN`) | Stable per-extension-lifetime tab name, assigned on first sight. It differs from Chrome's numeric tab id. | label (optional user-chosen name) |
| `updateTried` | Loop guard: the extension ignores a repeated update to the same version for 10 minutes. | — |
