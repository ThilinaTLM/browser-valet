# Browser Valet

[![CI](https://github.com/ThilinaTLM/browser-valet/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/ThilinaTLM/browser-valet/actions/workflows/ci.yml)
[![Release](https://github.com/ThilinaTLM/browser-valet/actions/workflows/release.yml/badge.svg)](https://github.com/ThilinaTLM/browser-valet/actions/workflows/release.yml)
[![Latest release](https://img.shields.io/github/v/release/ThilinaTLM/browser-valet?sort=semver)](https://github.com/ThilinaTLM/browser-valet/releases/latest)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

Let coding agents use your **real** Chrome (your logins, cookies and open tabs) through a small
CLI, `bvl`, whose commands mirror [agent-browser](https://github.com/vercel-labs/agent-browser).
Agents only touch tabs they opened or tabs you approve, and the extension stays off until you
switch it on.

Works on Linux, macOS and Windows with Chrome, Edge, Brave and other Chromium browsers (≥127).
One binary contains the CLI, the browser extension and the agent skills.

## Quick start

**1. Install `bvl`**

```sh
# Linux / macOS
curl -fsSL https://github.com/ThilinaTLM/browser-valet/releases/latest/download/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://github.com/ThilinaTLM/browser-valet/releases/latest/download/install.ps1 | iex
```

This installs `bvl` to `~/.local/bin` (it tells you if that isn't on your `PATH`) or
`%LOCALAPPDATA%\Programs\bvl` (added to your `PATH`; open a new terminal). Check with `bvl version`.

**2. Set up the browser extension**

```sh
bvl setup
```

`setup` writes the extension to a folder and copies its path to your clipboard. In your browser,
once:

1. Open `chrome://extensions` and turn on **Developer mode**.
2. Click **Load unpacked** and pick that folder.
3. Click the Browser Valet toolbar icon and **switch it on**.

`setup` waits until the extension connects. There's no pairing step.

```
✓ Connected: Google Chrome 142 (extension v0.2.1)
```

**3. Teach your agents**

```sh
bvl skills install
```

This adds a `bvl` skill to `~/.agents/skills` and, if you use Claude Code, `~/.claude/skills`
(or `--dir D`). Your agent can now drive the browser.

**4. Try it**

```sh
bvl open https://example.com        # opens an agent tab in the background
bvl snapshot -i                     # interactive elements with refs
# - link "Learn more" [ref=e1]
bvl click @e1
bvl close                           # close the agent's tabs
```

Run `bvl --help` for every command, or `bvl skills get core` for the full agent guide.

## Upgrading

Run the install command again. On its next connection the extension notices the new version and
reloads itself. Your tab approvals carry over.

<details><summary>Install options and manual install</summary>

| Variable | Effect |
|---|---|
| `BVL_VERSION` | install a specific release, e.g. `v0.2.0` or `v0.2.0-rc.1` (default: latest stable) |
| `BVL_INSTALL_DIR` | install somewhere else |
| `BVL_NO_MODIFY_PATH=1` | Windows: don't touch the user `PATH` |

For example, `curl -fsSL …/install.sh | BVL_VERSION=v0.2.0 sh`, or `$env:BVL_VERSION='v0.2.0'`
before `irm … | iex`. The scripts verify downloads against the release's `SHA256SUMS`.

To install by hand, download the archive for your platform from the
[releases page](https://github.com/ThilinaTLM/browser-valet/releases) and put `bvl` on your `PATH`:

| Platform | Asset |
|---|---|
| Linux x86_64 / ARM64 (static) | `bvl-x86_64-unknown-linux-musl.tar.gz` / `bvl-aarch64-unknown-linux-musl.tar.gz` |
| macOS Intel / Apple Silicon | `bvl-x86_64-apple-darwin.tar.gz` / `bvl-aarch64-apple-darwin.tar.gz` |
| Windows x86_64 (also ARM64, emulated) | `bvl-x86_64-pc-windows-msvc.zip` |

```sh
target=aarch64-apple-darwin
mkdir -p ~/.local/bin
curl -fsSL https://github.com/ThilinaTLM/browser-valet/releases/latest/download/bvl-$target.tar.gz \
  | tar -xz -C ~/.local/bin bvl
```

The binaries aren't code-signed. If macOS blocks a copy you downloaded with a browser, run
`xattr -d com.apple.quarantine bvl`. To build from source, see
[development](docs/architecture/development.md#everyday-commands).
</details>

## Troubleshooting

- **Something's wrong:** run `bvl doctor`. It checks each part and tells you how to fix failures;
  `bvl doctor --fix` applies the safe repairs.
- **"not connected":** the extension is probably off. Click its toolbar icon and switch it on.
  It switches itself off after 10 minutes without `bvl` use (change this in the popup's Settings)
  and when the browser restarts.
- **Load unpacked is the only way:** Chrome installs extensions from outside the Web Store only
  in developer mode. Chrome may sometimes warn about developer-mode extensions; the extension keeps working.
- **Chrome pages** (`chrome://…`, the Web Store) can't be controlled. Firefox isn't supported.

## Staying in control

- **Consent.** Agent-opened tabs belong to the agent. Any other tab needs your approval in the
  popup, which opens by itself when an agent asks. Controlled tabs show an **AI** badge.
- **Revoke any time** from the popup (Stop / Stop all), or close Chrome's "debugging" bar.
  Switching the extension off ends all control and clears every approval.
- **Several browsers.** Switch the extension on in more than one browser or profile. Commands go to
  the first one that connected; `bvl browser list` and `bvl browser switch <id|name>` change that,
  and `--browser` or `BVL_BROWSER` picks one per command or agent.

<details><summary>Configuration</summary>

| Variable | Effect |
|---|---|
| `BVL_PORT` | Proxy port (default `47823`; set it before `bvl setup`) |
| `BVL_SESSION` | Default session name |
| `BVL_BROWSER` | Default browser (id or name prefix) when several are connected |
| `BVL_CONFIG_DIR` | Override the config directory (also data and logs unless `BVL_DATA_DIR` is set) |
| `BVL_DATA_DIR` | Override the data directory (extension, skills, `proxy.log`) |

| | Linux | macOS | Windows |
|---|---|---|---|
| `config.json` | `~/.config/browser-valet` | `~/Library/Application Support/browser-valet` | `%APPDATA%\browser-valet` |
| `extension/`, `skills/` | `~/.local/share/browser-valet` | `~/Library/Application Support/browser-valet` | `%LOCALAPPDATA%\browser-valet` |
| `proxy.log` | `~/.local/state/browser-valet` | `~/Library/Application Support/browser-valet` | `%LOCALAPPDATA%\browser-valet` |

Linux honours `$XDG_CONFIG_HOME`, `$XDG_DATA_HOME` and `$XDG_STATE_HOME`.
</details>

## Learn more

- [Architecture](docs/architecture/README.md): how the CLI, proxy and extension fit together, and the
  [security model](docs/architecture/security.md).
- [Development](docs/architecture/development.md): building from source, tests and releases.

## License

Copyright 2026 Thilina Lakshan <thilinalakshanmail@gmail.com>

Licensed under the [Apache License, Version 2.0](LICENSE). See [NOTICE](NOTICE).
