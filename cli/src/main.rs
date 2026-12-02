//! bvl: thin CLI + relay proxy for Browser Valet (see ../docs/architecture/protocol.md).
//!
//! Env: BVL_PORT (port), BVL_SESSION, BVL_BROWSER (default for `--browser`), BVL_EXIT_AFTER_MS (proxy), BVL_EXT_WAIT_MS, BVL_EXT_WAKE_MS,
//! BVL_EXT_PROBE_MS, BVL_EXT_SILENT_MS (proxy; test hooks),
//! BVL_CONFIG_DIR (replaces `<config_dir>/browser-valet`), BVL_DATA_DIR (replaces the data and state dirs;
//! defaults to BVL_CONFIG_DIR when only that is set, so tests stay isolated).
mod doctor;
mod embed;
mod help;
mod proxy;
mod setup;

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_PORT: u16 = 47823;
const TIMEOUT: Duration = Duration::from_secs(600);
pub type Ws = WebSocket<TcpStream>;

fn hmac(secret: &str, msg: &str) -> Hmac<Sha256> {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes()).expect("any key length");
    m.update(msg.as_bytes());
    m
}
pub fn mac(secret: &str, msg: &str) -> String {
    hex::encode(hmac(secret, msg).finalize().into_bytes())
}
/// Constant-time MAC check.
pub fn verify(secret: &str, msg: &str, tag: &str) -> bool {
    hex::decode(tag).is_ok_and(|t| hmac(secret, msg).verify_slice(&t).is_ok())
}
pub fn nonce() -> String {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("os randomness");
    hex::encode(b)
}
pub fn log(msg: &str) {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    eprintln!("[{t}] {msg}");
}

// ---- config ----

pub struct Config {
    pub secret: String,
    pub port: u16,
}
fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|d| !d.is_empty()).map(PathBuf::from)
}
fn app_dir(base: Option<PathBuf>) -> PathBuf {
    base.unwrap_or_else(|| ".".into()).join("browser-valet")
}
/// Settings: `config.json` (`dirs::config_dir()`).
pub fn config_dir() -> PathBuf {
    env_dir("BVL_CONFIG_DIR").unwrap_or_else(|| app_dir(dirs::config_dir()))
}
fn data_override() -> Option<PathBuf> {
    env_dir("BVL_DATA_DIR").or_else(|| env_dir("BVL_CONFIG_DIR"))
}
/// Generated files: the managed extension folder and skills (`dirs::data_local_dir()`: Local, not
/// Roaming, on Windows, because the browser loads the folder from this machine).
pub fn data_dir() -> PathBuf {
    data_override().unwrap_or_else(|| app_dir(dirs::data_local_dir()))
}
/// Logs: `proxy.log` (`$XDG_STATE_HOME` on Linux, the data dir elsewhere).
pub fn state_dir() -> PathBuf {
    data_override().unwrap_or_else(|| app_dir(dirs::state_dir().or_else(dirs::data_local_dir)))
}
pub fn log_path() -> PathBuf {
    state_dir().join("proxy.log")
}
pub fn env_port() -> Option<u16> {
    std::env::var("BVL_PORT").ok()?.parse().ok()
}
/// Port precedence: BVL_PORT > config.json > default.
pub fn load() -> Option<Config> {
    let v: Value = serde_json::from_slice(&std::fs::read(config_dir().join("config.json")).ok()?).ok()?;
    let port = env_port()
        .or(v["port"].as_u64().and_then(|p| p.try_into().ok()))
        .unwrap_or(DEFAULT_PORT);
    Some(Config {
        secret: v["secret"].as_str()?.to_string(),
        port,
    })
}
pub fn save(c: &Config) -> Result<()> {
    std::fs::create_dir_all(config_dir())?;
    let path = config_dir().join("config.json");
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(&path)?
        .write_all(json!({"secret":c.secret,"port":c.port}).to_string().as_bytes())?;
    #[cfg(unix)]
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(())
}

// ---- client ----

pub(crate) fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}
pub fn recv(ws: &mut Ws) -> Result<Value> {
    loop {
        match ws.read() {
            Ok(Message::Text(t)) => return Ok(serde_json::from_str(t.as_str())?),
            Ok(Message::Close(_)) => bail!("connection closed by proxy"),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) =>
            {
                bail!("timed out waiting for the proxy")
            }
            Err(e) => bail!("connection error: {e}"),
        }
    }
}
pub fn send(ws: &mut Ws, v: Value) -> Result<()> {
    Ok(ws.send(Message::text(v.to_string()))?)
}

/// Connect as role `cli`; if the proxy runs a different bvl version and is idle, restart it from this binary (once).
pub fn connect(c: &Config) -> Result<Ws> {
    let (ws, v) = connect_raw(c)?;
    if v == VERSION {
        return Ok(ws);
    }
    // Never kill a proxy that is serving requests (possibly for another bvl version): report instead.
    let mut ws = ws;
    if send(&mut ws, json!({"t":"status","probe":false})).is_ok() {
        let busy = recv(&mut ws).map_or(0, |s| s["proxy"]["pending"].as_u64().unwrap_or(0));
        if busy > 0 {
            bail!(
                "the running proxy (v{v}) is busy with {busy} request(s), and this bvl is v{VERSION}; not restarting it. \
                 Wait for them to finish or run `bvl stop`, and use one bvl version at a time"
            );
        }
    }
    drop(ws);
    eprintln!("bvl: restarting the proxy (v{v} -> v{VERSION})");
    if !shutdown(c) {
        return Ok(connect_raw(c)?.0);
    }
    for _ in 0..20 {
        if TcpStream::connect_timeout(&addr(c.port), Duration::from_millis(200)).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    ensure_proxy(c)?;
    Ok(connect_raw(c)?.0)
}

/// Connect and mutually authenticate as role `cli`; also returns the proxy's version.
pub(crate) fn connect_raw(c: &Config) -> Result<(Ws, String)> {
    let s = TcpStream::connect_timeout(&addr(c.port), Duration::from_secs(3))?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let (mut ws, _) = tungstenite::client(format!("ws://127.0.0.1:{}/", c.port), s)
        .map_err(|e| anyhow!("websocket handshake failed: {e}"))?;
    let np = recv(&mut ws)?["nonce"].as_str().context("bad challenge")?.to_string();
    let nc = nonce();
    let m = mac(&c.secret, &format!("bctl1|client|cli|{np}|{nc}"));
    send(
        &mut ws,
        json!({"t":"auth","role":"cli","nonce":nc,"mac":m,"version":VERSION}),
    )?;
    let w = recv(&mut ws)?;
    match w["t"].as_str() {
        Some("welcome")
            if verify(
                &c.secret,
                &format!("bctl1|server|cli|{nc}|{np}"),
                w["mac"].as_str().unwrap_or(""),
            ) =>
        {
            Ok((ws, w["version"].as_str().unwrap_or("").to_string()))
        }
        Some("welcome") => bail!(
            "server authentication failed: bad welcome MAC (is something else listening on port {}?)",
            c.port
        ),
        Some("error") => bail!("{}", w["error"].as_str().unwrap_or("proxy error")),
        _ => bail!("unexpected reply from proxy"),
    }
}

/// Start `bvl proxy` detached (log in proxy.log) unless something already accepts connections.
pub fn ensure_proxy(c: &Config) -> Result<()> {
    let up = || TcpStream::connect_timeout(&addr(c.port), Duration::from_millis(500)).is_ok();
    if up() {
        return Ok(());
    }
    std::fs::create_dir_all(state_dir())?;
    let log = std::fs::OpenOptions::new().create(true).append(true).open(log_path())?;
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.arg("proxy")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(log);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000 | 0x0000_0200); // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
    cmd.spawn().context("starting proxy")?;
    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(100));
        if up() {
            return Ok(());
        }
    }
    bail!("proxy did not start; see {}", log_path().display())
}

/// Ask a running proxy to exit. Returns false if none was reachable / auth failed.
pub(crate) fn shutdown(c: &Config) -> bool {
    let Ok((mut ws, _)) = connect_raw(c) else { return false };
    let ok = send(&mut ws, json!({"t":"shutdown"})).is_ok() && recv(&mut ws).is_ok();
    std::thread::sleep(Duration::from_millis(200)); // let it release the port
    ok
}

fn paired() -> Config {
    load().unwrap_or_else(|| {
        eprintln!("Not paired. Run `bvl setup` to install the browser extension and pair.");
        std::process::exit(1)
    })
}

/// The `--json` error envelope for failures that happen before the extension answers
/// (same shape as the extension's, see automation.md).
fn json_error(msg: &str, code: &str) -> String {
    json!({"success": false, "data": null, "error": msg, "code": code}).to_string()
}

fn forward(argv: Vec<String>) -> Result<i32> {
    let json_out = argv.iter().any(|a| a == "--json");
    if json_out && load().is_none() {
        println!(
            "{}",
            json_error(
                "Not paired. Run `bvl setup` to install the browser extension and pair.",
                "not_paired"
            )
        );
        return Ok(1);
    }
    let wants_help = help::wants_help(&argv) || command_name(&argv) == Some("help");
    if wants_help && !json_out && load().is_none() {
        eprintln!(
            "Not paired, so help for browser commands is not available from the extension. Offline \
             reference: `bvl skills get core --ref commands`. To set up, ask the user to run `bvl setup`."
        );
        return Ok(1);
    }
    match forward_inner(argv) {
        Err(e) if json_out => {
            println!("{}", json_error(&format!("{e:#}"), "not_connected"));
            Ok(1)
        }
        Err(e) if wants_help => {
            eprintln!(
                "bvl: {e:#}\nHelp for browser commands comes from the extension. Offline reference: \
                 `bvl skills get core --ref commands`."
            );
            Ok(1)
        }
        r => r,
    }
}

fn forward_inner(argv: Vec<String>) -> Result<i32> {
    let json_out = argv.iter().any(|a| a == "--json");
    let c = paired();
    let stdin = if argv.iter().any(|a| a == "--stdin") {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        Some(s)
    } else {
        None
    };
    ensure_proxy(&c)?;
    let mut ws = connect(&c)?;
    let mut req = make_req(&argv)?;
    if let Some(s) = stdin {
        req["stdin"] = s.into();
    }
    send(&mut ws, json!({"t":"req","req":req}))?;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let left = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        ws.get_ref().set_read_timeout(Some(left))?;
        let m = recv(&mut ws)?;
        match m["t"].as_str() {
            Some("event") => eprint!("{}", m["stderr"].as_str().unwrap_or("")),
            Some("res") => return finish(&m["res"], json_out),
            Some("error") => bail!("{}", m["error"].as_str().unwrap_or("proxy error")),
            _ => {}
        }
    }
}

/// The browser picked with `--browser <v>` (removed from argv) or `BVL_BROWSER`; the flag wins.
static BROWSER: OnceLock<Option<String>> = OnceLock::new();

/// Take `--browser <v>` / `--browser=<v>` out of `args`. `setup` keeps it: there it names the browser to open.
fn take_browser(args: &mut Vec<String>) -> Option<String> {
    if args.first().map(String::as_str) == Some("setup") {
        return None;
    }
    let mut found = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--browser" {
            args.remove(i);
            if i < args.len() {
                found = Some(args.remove(i));
            }
        } else if let Some(v) = args[i].strip_prefix("--browser=") {
            found = Some(v.to_string());
            args.remove(i);
        } else {
            i += 1;
        }
    }
    found
}

fn browser_choice() -> Option<String> {
    BROWSER.get().cloned().flatten().filter(|b| !b.is_empty())
}

fn make_req(argv: &[String]) -> Result<Value> {
    let mut req = json!({
        "argv": argv,
        "cwd": std::env::current_dir()?.to_string_lossy(),
        "tmp": std::env::temp_dir().to_string_lossy(),
        "sep": std::path::MAIN_SEPARATOR.to_string(),
        "platform": match std::env::consts::OS { "macos" => "macos", "windows" => "windows", _ => "linux" },
        "session": std::env::var("BVL_SESSION").unwrap_or_else(|_| "default".into()),
    });
    if let Some(b) = browser_choice() {
        req["browser"] = b.into();
    }
    Ok(req)
}

/// Send one request and return its `res`, ignoring progress events (for output the CLI composes itself).
pub(crate) fn request(c: &Config, argv: &[String], timeout: Duration) -> Result<Value> {
    let mut ws = connect(c)?;
    send(&mut ws, json!({"t":"req","req":make_req(argv)?}))?;
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("no answer within {} s", timeout.as_secs());
        }
        ws.get_ref().set_read_timeout(Some(left))?;
        let m = recv(&mut ws)?;
        match m["t"].as_str() {
            Some("res") => return Ok(m["res"].clone()),
            Some("error") => bail!("{}", m["error"].as_str().unwrap_or("proxy error")),
            _ => {}
        }
    }
}

fn finish(res: &Value, json_out: bool) -> Result<i32> {
    let mut code = res["exitCode"].as_i64().unwrap_or(0) as i32;
    for f in res["files"].as_array().into_iter().flatten() {
        let path = PathBuf::from(f["path"].as_str().unwrap_or(""));
        let write = || -> Result<()> {
            let data = base64::engine::general_purpose::STANDARD.decode(f["base64"].as_str().unwrap_or(""))?;
            if let Some(p) = path.parent() {
                std::fs::create_dir_all(p)?;
            }
            Ok(std::fs::write(&path, data)?)
        };
        if let Err(e) = write() {
            eprintln!("failed to write {}: {e}", path.display());
            code = if code == 0 { 1 } else { code };
        }
    }
    let mut o = std::io::stdout();
    // The proxy answers for an unreachable extension with a bare message; keep `--json` parseable.
    if res["code"].as_str().is_some() && res["stdout"].as_str().unwrap_or("").is_empty() && json_out {
        let msg = res["stderr"].as_str().unwrap_or("").trim_end();
        writeln!(
            o,
            "{}",
            json_error(msg, res["code"].as_str().unwrap_or("not_connected"))
        )?;
        o.flush()?;
        return Ok(code);
    }
    o.write_all(res["stdout"].as_str().unwrap_or("").as_bytes())?;
    o.flush()?;
    eprint!("{}", res["stderr"].as_str().unwrap_or(""));
    Ok(code)
}

/// How long `status` and top-level help wait for the extension. It retries about once a second, so
/// it needs a moment to connect to a freshly started (or restarted) proxy.
pub(crate) const EXT_GRACE: Duration = Duration::from_millis(2500);

/// The proxy's `status` reply, polled until an extension is connected or `wait` has passed.
pub(crate) fn status_with_ext(c: &Config, wait: Duration) -> Result<Value> {
    let end = Instant::now() + wait;
    loop {
        let mut ws = connect(c)?;
        send(&mut ws, json!({"t":"status"}))?;
        let v = recv(&mut ws)?;
        if v["ext"].is_object() || Instant::now() >= end {
            return Ok(v);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// What to tell about an extension that is not connected, from the proxy's `extLost` (null when it is just off).
pub(crate) fn not_connected_hint(lost: &Value) -> String {
    const OFF: &str = "if the browser was restarted, or the extension was disabled or reloaded, ask the user to click the Browser Valet icon and switch it on";
    if lost.is_object() {
        let wait = match lost["waitSecs"].as_u64() {
            Some(n) if n > 0 => format!(" within about {n} s"),
            _ => String::new(),
        };
        format!(
            "its background worker stopped responding (the browser terminated it, usually after a controlled tab was closed). It restarts by itself{wait}: retry shortly; opening the Browser Valet popup wakes it at once. Otherwise: {OFF}"
        )
    } else {
        "it is probably switched off: ask the user to click the Browser Valet icon and switch it on".into()
    }
}

fn ver_suffix(b: &Value) -> String {
    b["extVersion"].as_str().map_or(String::new(), |v| format!("  v{v}"))
}

/// One line per browser: `a3f9  Google Chrome 131  v0.9.0  (current)`.
fn browser_line(b: &Value) -> String {
    let mut marks = vec![];
    if b["current"] == true {
        marks.push("current".to_string());
    }
    if b["lost"].is_object() {
        marks.push(format!(
            "lost, waiting up to {} s",
            b["lost"]["waitSecs"].as_u64().unwrap_or(0)
        ));
    }
    let marks = if marks.is_empty() {
        String::new()
    } else {
        format!("  ({})", marks.join(", "))
    };
    format!(
        "{}  {}{}{marks}",
        b["id"].as_str().unwrap_or("?"),
        b["browser"].as_str().unwrap_or("unknown browser"),
        ver_suffix(b)
    )
}

fn status(json_out: bool) -> Result<i32> {
    let c = paired();
    ensure_proxy(&c)?;
    let v = status_with_ext(&c, EXT_GRACE)?;
    if json_out {
        println!("{v}");
        return Ok(0);
    }
    let p = &v["proxy"];
    println!(
        "proxy:     v{}, pid {}, port {}",
        p["version"].as_str().unwrap_or("?"),
        p["pid"],
        p["port"]
    );
    let exts: Vec<&Value> = v["exts"].as_array().into_iter().flatten().collect();
    match v["ext"].as_object() {
        Some(e) => {
            let ver = e.get("extVersion").and_then(Value::as_str).unwrap_or("?");
            let managed = e.get("managed").and_then(Value::as_bool).unwrap_or(false);
            println!(
                "extension: {} (extension v{ver})",
                e.get("browser").and_then(Value::as_str).unwrap_or("unknown browser"),
            );
            println!("managed:   {}", if managed { "yes" } else { "no" });
            if let Some(emb) = embed::EMBEDDED_EXT_VERSION.filter(|emb| *emb != ver) {
                println!(
                    "note:      extension v{ver} differs from the version bundled with this bvl (v{emb}); {}",
                    if managed {
                        "it will update automatically"
                    } else {
                        "reload the unpacked extension / rebuild it"
                    }
                );
            }
        }
        None => println!("extension: not connected ({})", not_connected_hint(&v["extLost"])),
    }
    if exts.len() > 1 || (exts.len() == 1 && !v["ext"].is_object()) {
        println!("browsers:");
        for b in exts {
            println!("  {}", browser_line(b));
        }
    }
    Ok(0)
}

/// The proxy's `browsers` reply, polled until one is connected or `wait` has passed.
fn browsers_with_wait(c: &Config, wait: Duration) -> Result<Vec<Value>> {
    let end = Instant::now() + wait;
    loop {
        let mut ws = connect(c)?;
        send(&mut ws, json!({"t":"browsers"}))?;
        let v = recv(&mut ws)?;
        let list = v["browsers"].as_array().cloned().unwrap_or_default();
        if !list.is_empty() || Instant::now() >= end {
            return Ok(list);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// `bvl browser [list] [--json]` and `bvl browser switch <id|name-prefix> [--json]`.
fn browser_cmd(args: &[String]) -> Result<i32> {
    let json_out = args.iter().any(|a| a == "--json");
    let rest: Vec<&String> = args.iter().skip(1).filter(|a| *a != "--json").collect();
    let fail = |msg: &str, code: &str| -> Result<i32> {
        if json_out {
            println!("{}", json_error(msg, code));
        } else {
            eprintln!("bvl: {msg}");
        }
        Ok(1)
    };
    let switch = match rest.as_slice() {
        [] => None,
        [a] if a.as_str() == "list" => None,
        [a, q] if a.as_str() == "switch" && !q.starts_with('-') => Some(q.as_str()),
        _ => {
            return fail(
                "usage: bvl browser [list] | bvl browser switch <id|name-prefix> [--json]",
                "bad_args",
            )
        }
    };
    let Some(c) = load() else {
        return fail(
            "Not paired. Run `bvl setup` to install the browser extension and pair.",
            "not_paired",
        );
    };
    let run = || -> Result<Value> {
        ensure_proxy(&c)?;
        match switch {
            Some(q) => {
                // Give a freshly started proxy a moment to see the extensions reconnect.
                browsers_with_wait(&c, EXT_GRACE)?;
                let mut ws = connect(&c)?;
                send(&mut ws, json!({"t":"select","browser":q}))?;
                recv(&mut ws)
            }
            None => Ok(json!({"t":"browsers","browsers":browsers_with_wait(&c, EXT_GRACE)?})),
        }
    };
    let r = match run() {
        Ok(r) => r,
        Err(e) => return fail(&format!("{e:#}"), "not_connected"),
    };
    if r["t"] == "error" {
        return fail(
            r["error"].as_str().unwrap_or("proxy error"),
            r["code"].as_str().unwrap_or("bad_args"),
        );
    }
    if switch.is_some() {
        let b = &r["browser"];
        if json_out {
            println!("{}", json!({"success": true, "data": {"browser": b}}));
        } else {
            println!(
                "✓ Using {} ({})",
                b["browser"].as_str().unwrap_or("unknown browser"),
                b["id"].as_str().unwrap_or("?")
            );
        }
        return Ok(0);
    }
    let list = r["browsers"].as_array().cloned().unwrap_or_default();
    if json_out {
        println!("{}", json!({"success": true, "data": {"browsers": list}}));
    } else if list.is_empty() {
        println!("No browser connected ({}).", not_connected_hint(&Value::Null));
    } else {
        for b in &list {
            println!("{}", browser_line(b));
        }
    }
    Ok(0)
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

/// The command name: the first argument that is not a flag (global flags may precede it).
fn command_name(args: &[String]) -> Option<&str> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--session"
            | "--timeout"
            | "--max-output"
            | "--allowed-domains"
            | "--confirm-actions"
            | "--screenshot-format"
            | "--screenshot-quality"
            | "--screenshot-dir" => {
                it.next();
            }
            s if s.starts_with('-') => {}
            s => return Some(s),
        }
    }
    None
}

fn local(args: Vec<String>) -> Result<i32> {
    // Help never runs a command. `--json` help stays with the extension (JSON envelope).
    let json_out = args.iter().any(|a| a == "--json");
    if args.first().map(String::as_str) == Some("--version") {
        println!("bvl {VERSION}");
        return Ok(0);
    }
    match command_name(&args) {
        None | Some("help") if !json_out => {
            let topic = args
                .iter()
                .skip_while(|a| *a != "help")
                .nth(1)
                .filter(|a| !a.starts_with('-'));
            return Ok(match topic {
                None => help::top(),
                Some(t) if help::is_local(t) => help::local(t),
                Some(_) => return forward(args),
            });
        }
        Some(name) if help::is_local(name) && help::wants_help(&args) => return Ok(help::local(name)),
        _ => {}
    }
    match args.first().map(String::as_str) {
        Some("pair") => {
            let secret = args
                .get(1)
                .filter(|s| !s.starts_with("--"))
                .context("usage: bvl pair <secret> [--port N]")?
                .clone();
            // Pairing codes are 32 random bytes, base64url (43 chars); reject anything else early.
            if secret.len() < 32
                || !secret
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                bail!("that doesn't look like a pairing code; copy it from the Browser Valet extension popup");
            }
            let port = match flag(&args, "--port") {
                Some(p) => p.parse().context("invalid --port")?,
                None => env_port().unwrap_or(DEFAULT_PORT),
            };
            // A running proxy keeps the old secret in memory, so ask it to exit first (authenticated with
            // the OLD config). If that fails (no proxy / old secret already wrong) there is nothing to stop
            // or it can't be stopped from here; it will exit by itself once it has nothing to do.
            let stopped = load().is_some_and(|old| shutdown(&old));
            if embed::ext_dir().is_dir() {
                embed::write_pairing(&secret, port)?;
            }
            save(&Config { secret, port })?;
            println!("Paired. Run `bvl status` to check the connection.");
            if !stopped && TcpStream::connect_timeout(&addr(port), Duration::from_millis(300)).is_ok() {
                println!("Note: a proxy with the previous secret is still running; run `bvl stop` or wait for it to exit by itself.");
            }
            Ok(0)
        }
        Some("unpair") => {
            if let Some(c) = load() {
                shutdown(&c);
            }
            let _ = std::fs::remove_file(config_dir().join("config.json"));
            let _ = std::fs::remove_file(embed::ext_dir().join(embed::PAIRING));
            println!("Unpaired.");
            Ok(0)
        }
        Some("stop") => {
            println!(
                "{}",
                if load().is_some_and(|c| shutdown(&c)) {
                    "Proxy stopped."
                } else {
                    "Proxy not running."
                }
            );
            Ok(0)
        }
        Some("setup") => setup::run(&args),
        Some("skills") => embed::skills(&args),
        Some("doctor") => doctor::run(&args),
        Some("status") => status(args.iter().any(|a| a == "--json")),
        Some("browser") => browser_cmd(&args),
        Some("proxy") => {
            let c = paired();
            let port = flag(&args, "--port")
                .map_or(Ok(c.port), |p| p.parse())
                .context("invalid --port")?;
            proxy::run(c.secret, port)?;
            Ok(0)
        }
        Some("version") => {
            println!("bvl {VERSION}");
            Ok(0)
        }
        _ => forward(args),
    }
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let flag = take_browser(&mut args);
    let env = std::env::var("BVL_BROWSER").ok();
    BROWSER.set(flag.or(env)).ok();
    match local(args) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("bvl: {e:#}");
            std::process::exit(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_error_has_the_extension_envelope() {
        let v: Value = serde_json::from_str(&json_error("boom", "not_connected")).unwrap();
        assert_eq!(
            v,
            json!({"success": false, "data": null, "error": "boom", "code": "not_connected"})
        );
    }
}
