//! Stateless relay: authenticates `cli` and `ext` peers and routes requests between them.
use crate::embed::EMBEDDED_EXT_VERSION;
use crate::{log, mac, nonce, verify, VERSION};
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Notify};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{handshake::server::*, http, Message};
use tokio_tungstenite::WebSocketStream;

/// The only extension origin allowed to connect as role `ext` (derived from the key in manifest.json).
const EXT_ORIGIN: &str = "chrome-extension://fekhggniifjffgnkljlblgfcoolaonbm";

type Ws = WebSocketStream<TcpStream>;

/// A live extension sends a `ping` at least every 20 s (only after an extension API call returned). Silent
/// for longer than `BVL_EXT_SILENT_MS` (default this): dead.
const EXT_SILENT_MS: u64 = 50_000;
/// How long a liveness `ping` may stay unanswered before `status` / `req` treat the extension as dead
/// (`BVL_EXT_PROBE_MS`; 0 turns probing off). A browser keeps a dead service worker's socket open.
const PROBE_MS: u64 = 2_500;
/// A dead worker is gone for up to ~30 s before Chrome stops it, then waits for the next 30 s alarm.
const WAKE_WAIT_MS: u64 = 65_000;
/// The proxy exits after this long with no browser, no CLI connection, no request and no loss to wait for.
const EXIT_AFTER_MS: u64 = 60_000;

/// Shown to the agent when no extension is connected. The usual cause is the switch being off.
pub const NOT_CONNECTED: &str = "browser extension is not connected. It is switched off by default, and switches itself off after a while without bvl use and when the browser restarts. Ask the user to click the Browser Valet icon in their browser and switch it on, then retry. If it was never installed, the user runs `bvl setup` first.";

/// Shown when the extension stopped answering and did not come back in time.
pub const WORKER_DEAD: &str = "browser extension stopped responding and did not restart in time. Its background worker was \
terminated by the browser (this happens when a controlled tab is closed). Opening the Browser Valet popup or any browser \
activity wakes it; then retry. If the browser was restarted, the extension was disabled or reloaded, or it switched itself \
off after a while without bvl use, ask the user to click the Browser Valet icon and switch it on.";

/// Why the proxy lost a browser while it was (probably) still switched on.
struct Lost {
    at: Instant,
    /// `unresponsive` (no answer to a ping / silent too long) or `vanished` (connection ended without a close frame).
    reason: &'static str,
    /// What the browser announced, to list it and to match `--browser` while we wait for it.
    info: Value,
}

/// An in-flight request: which ext connection owns it, how to reach that ext, how to reach the CLI.
struct Pending {
    owner: u64,
    ext: mpsc::UnboundedSender<String>,
    out: mpsc::UnboundedSender<Value>,
}
struct Ext {
    /// The browser id (`browserId` of the auth info; a per-connection id for extensions that send none).
    id: String,
    conn: u64,
    tx: mpsc::UnboundedSender<String>,
    info: Value,
    /// When the last `ping`/`pong` arrived. Other frames do not count: a wedged worker can still answer
    /// (or finish) a request while every extension API call hangs, and only a `ping`/`pong` proves otherwise.
    alive: Instant,
}
struct State {
    /// Connected browsers, in the order they connected.
    exts: Vec<Ext>,
    /// The browser requests go to unless they name one. Stays set while that browser is lost (wake window).
    current: Option<String>,
    /// Browsers lost without being switched off, by id (cleared when one connects, dropped after `wake`).
    lost: HashMap<String, Lost>,
    wake: Duration,
    /// The set of connected browsers changed since the last request (which then may carry a hint).
    changed: bool,
    pending: HashMap<u64, Pending>,
    /// `request` calls still running (they must flush their final message before the proxy exits).
    active: usize,
    /// Extension connection loops still running (they must flush their close before the proxy exits).
    loops: usize,
    /// Open authenticated CLI connections.
    clis: usize,
    next: u64,
    /// The last moment the proxy was not quiet (see `BVL_EXIT_AFTER_MS`).
    busy_at: Instant,
}
impl State {
    fn lost_live(&self, id: &str) -> bool {
        self.lost.get(id).is_some_and(|l| l.at.elapsed() < self.wake)
    }
    /// Forget expired losses and keep `current` valid: the first connected browser when there is none,
    /// the earliest-connected remaining one when the current one is gone for good (closed, or lost for
    /// longer than the wake window). A lost current browser keeps its slot until then.
    fn settle(&mut self) {
        let wake = self.wake;
        self.lost.retain(|_, l| l.at.elapsed() < wake);
        let keep = self
            .current
            .as_ref()
            .is_some_and(|c| self.exts.iter().any(|e| &e.id == c) || self.lost.contains_key(c));
        if !keep {
            self.current = self.exts.first().map(|e| e.id.clone());
        }
    }
    fn entry(&self, info: &Value, id: &str) -> Value {
        json!({
            "id": id,
            "browser": info["browser"].as_str().unwrap_or("unknown browser"),
            "extVersion": info["extVersion"],
            "managed": info["managed"] == true,
            "current": self.current.as_deref() == Some(id),
        })
    }
    fn describe(&self) -> String {
        self.exts
            .iter()
            .map(|e| format!("{} {}", e.id, e.info["browser"].as_str().unwrap_or("unknown browser")))
            .collect::<Vec<_>>()
            .join(", ")
    }
    /// Connected browsers matching `q`: the one with that id, else those whose name starts with it.
    fn find(&self, q: &str) -> Vec<usize> {
        let name = |i: &Value| i["browser"].as_str().unwrap_or("").to_lowercase();
        let exact: Vec<usize> = (0..self.exts.len())
            .filter(|&i| self.exts[i].id.eq_ignore_ascii_case(q))
            .collect();
        if !exact.is_empty() {
            return exact;
        }
        let q = q.to_lowercase();
        (0..self.exts.len())
            .filter(|&i| name(&self.exts[i].info).starts_with(&q))
            .collect()
    }
    /// The connected browser for `q`, or why there is none (for `select` and ambiguous `--browser`).
    fn pick(&self, q: &str) -> Result<usize, String> {
        match self.find(q).as_slice() {
            [i] => Ok(*i),
            [] if self.exts.is_empty() => Err("no browser is connected".into()),
            [] => Err(format!(
                "no connected browser matches '{q}' (connected: {})",
                self.describe()
            )),
            _ => Err(format!(
                "'{q}' matches several browsers ({}); use the id",
                self.describe()
            )),
        }
    }
    /// A lost browser that `q` names (waiting for it makes sense).
    fn lost_matches(&self, q: &str) -> bool {
        let q = q.to_lowercase();
        self.lost.iter().any(|(id, l)| {
            l.at.elapsed() < self.wake
                && (id.eq_ignore_ascii_case(&q)
                    || l.info["browser"].as_str().unwrap_or("").to_lowercase().starts_with(&q))
        })
    }
}
struct Shared {
    secret: String,
    port: u16,
    /// `BVL_EXIT_AFTER_MS`: how long the proxy stays up with nothing to do.
    exit_after: Duration,
    ext_wait: Duration,
    /// How long a request waits for an extension whose worker died to restart.
    wake_wait: Duration,
    /// `BVL_EXT_PROBE_MS`: zero = never probe.
    probe_wait: Duration,
    silent: Duration,
    st: Mutex<State>,
    stop: Notify,
    /// Notified when a `ping`/`pong` arrives.
    alive: Notify,
}

pub fn run(secret: String, port: u16) -> Result<()> {
    let ms = |var: &str, default: u64| {
        Duration::from_millis(std::env::var(var).ok().and_then(|v| v.parse().ok()).unwrap_or(default))
    };
    let wake = ms("BVL_EXT_WAKE_MS", WAKE_WAIT_MS);
    let sh = Arc::new(Shared {
        secret,
        port,
        exit_after: ms("BVL_EXIT_AFTER_MS", EXIT_AFTER_MS),
        ext_wait: ms("BVL_EXT_WAIT_MS", 10_000),
        wake_wait: wake,
        probe_wait: ms("BVL_EXT_PROBE_MS", PROBE_MS),
        silent: ms("BVL_EXT_SILENT_MS", EXT_SILENT_MS),
        st: Mutex::new(State {
            exts: vec![],
            current: None,
            lost: HashMap::new(),
            wake,
            changed: false,
            pending: HashMap::new(),
            active: 0,
            loops: 0,
            clis: 0,
            next: 1,
            busy_at: Instant::now(),
        }),
        stop: Notify::new(),
        alive: Notify::new(),
    });
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(serve_all(sh))
}

async fn serve_all(sh: Arc<Shared>) -> Result<()> {
    let l = TcpListener::bind(("127.0.0.1", sh.port))
        .await
        .with_context(|| format!("bind 127.0.0.1:{}", sh.port))?;
    log(&format!(
        "proxy {VERSION} listening on 127.0.0.1:{} (exits after {} s without browsers or clients)",
        sh.port,
        sh.exit_after.as_secs()
    ));
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            r = l.accept() => if let Ok((s, addr)) = r {
                let sh = sh.clone();
                tokio::spawn(async move {
                    if let Err(e) = conn(sh, s).await { log(&format!("connection {addr}: {e}")); }
                });
            },
            _ = sh.stop.notified() => {
                log("shutdown requested");
                flush(&sh).await;
                return Ok(());
            }
            _ = tick.tick() => {
                if tick_proxy(&sh) {
                    log("quiet for too long, exiting");
                    flush(&sh).await;
                    return Ok(());
                }
            }
        }
    }
}

/// Once a tick: drop browsers that have not sent a `ping`/`pong` for `silent`, forget expired losses (which
/// may hand `current` over). True when the proxy has been quiet long enough to exit: no browser, no CLI
/// connection, no request, no loss inside its wake window, for `exit_after`.
fn tick_proxy(sh: &Shared) -> bool {
    let mut st = sh.st.lock().unwrap();
    let silent: Vec<u64> = st
        .exts
        .iter()
        .filter(|e| e.alive.elapsed() >= sh.silent)
        .map(|e| e.conn)
        .collect();
    for conn in silent {
        drop_conn(&mut st, conn, "unresponsive");
    }
    st.settle();
    let quiet = st.exts.is_empty() && st.clis == 0 && st.pending.is_empty() && st.active == 0 && st.lost.is_empty();
    if !quiet {
        st.busy_at = Instant::now();
    }
    quiet && st.busy_at.elapsed() >= sh.exit_after
}

/// Drop extension connection `conn`: it leaves the list (its connection loop ends and its pending requests
/// fail) and the loss is recorded, so its browser keeps its slot (and is waited for) for the wake window.
fn drop_conn(st: &mut State, conn: u64, reason: &'static str) {
    if let Some(i) = st.exts.iter().position(|e| e.conn == conn) {
        let e = st.exts.remove(i);
        log(&format!(
            "browser {} stopped answering ({reason}), dropped its connection",
            e.id
        ));
        st.lost.insert(
            e.id,
            Lost {
                at: Instant::now(),
                reason,
                info: e.info,
            },
        );
        st.changed = true;
    }
}

/// Extensions of another version than the bundled one (dev builds, an update in progress) may predate
/// `ping`/`pong`: they cannot be probed. Their own 20 s pings still feed the silence limit.
fn probeable(info: &Value) -> bool {
    // Without an embedded extension (dev builds) the bvl version stands in for the bundled one.
    info["extVersion"].as_str() == Some(EMBEDDED_EXT_VERSION.unwrap_or(VERSION))
}

/// Check one extension connection is live: it must answer a `ping` (which it does only after an extension
/// API call returned). True when it did, or when there is nothing to check. False when it did not: the
/// connection is then dropped, unless it has a request in flight and `drop_busy` is false (`status` stays
/// truthful without failing that request). Waits `BVL_EXT_PROBE_MS` (a `req` probe, which drops, waits four times as long while the extension has a request in flight, as a busy worker may be slow; `status` never waits longer, so it stays within the CLI's own 10 s read timeout).
async fn probe_one(sh: &Shared, conn: u64, drop_busy: bool) -> bool {
    let sent = Instant::now();
    let busy = {
        let st = sh.st.lock().unwrap();
        let Some(e) = st.exts.iter().find(|e| e.conn == conn) else {
            return true;
        };
        if sh.probe_wait.is_zero() || !probeable(&e.info) {
            return true;
        }
        e.tx.send(json!({"t":"ping"}).to_string()).ok();
        st.pending.values().any(|p| p.owner == conn)
    };
    let deadline = tokio::time::Instant::now()
        + if busy && drop_busy {
            sh.probe_wait * 4
        } else {
            sh.probe_wait
        };
    loop {
        // Register for the notification before looking, so one arriving in between is not missed.
        let n = sh.alive.notified();
        tokio::pin!(n);
        n.as_mut().enable();
        let waiting = {
            let st = sh.st.lock().unwrap();
            // answered, or gone / replaced by a newer connection (not ours to drop)
            st.exts.iter().any(|e| e.conn == conn && e.alive <= sent)
        };
        if !waiting {
            return true;
        }
        if tokio::time::timeout_at(deadline, n).await.is_err() {
            break;
        }
    }
    let mut st = sh.st.lock().unwrap();
    if !st.exts.iter().any(|e| e.conn == conn) {
        return true; // replaced or gone while we waited
    }
    if drop_busy || !busy {
        drop_conn(&mut st, conn, "unresponsive");
    }
    false
}

/// Probe every connected browser at once; the connections that did not answer.
async fn probe_all(sh: &Shared) -> HashSet<u64> {
    let conns: Vec<u64> = sh.st.lock().unwrap().exts.iter().map(|e| e.conn).collect();
    let answers = futures_util::future::join_all(conns.iter().map(|&c| probe_one(sh, c, false))).await;
    conns
        .into_iter()
        .zip(answers)
        .filter_map(|(c, ok)| (!ok).then_some(c))
        .collect()
}

/// Before exiting: let in-flight requests write their failure `res` to their CLIs, and the
/// extension connections write their close (at most 1 s).
async fn flush(sh: &Shared) {
    for _ in 0..20 {
        {
            let st = sh.st.lock().unwrap();
            if st.active == 0 && st.loops == 0 {
                break;
            }
        }
        sleep(Duration::from_millis(50)).await;
    }
}

async fn send(ws: &mut Ws, v: Value) -> Result<()> {
    Ok(ws.send(Message::text(v.to_string())).await?)
}

/// Next JSON text frame; None on close/error. Cancel-safe (keeps no state between polls).
async fn next_json(ws: &mut Ws) -> Option<Value> {
    next_json_noting(ws, &mut false).await
}

/// Like `next_json`; sets `clean` when the peer ended the connection deliberately (a close frame other than
/// 1001 "going away"), as opposed to vanishing or being torn down, which is what a terminated worker does.
async fn next_json_noting(ws: &mut Ws, clean: &mut bool) -> Option<Value> {
    loop {
        match ws.next().await? {
            Ok(Message::Text(t)) => {
                if let Ok(v) = serde_json::from_str(t.as_str()) {
                    return Some(v);
                }
            }
            Ok(Message::Close(f)) => {
                // A terminated worker closes with 1001 (going away); the extension's own `close()` sends none.
                *clean = f.is_none_or(|f| f.code != CloseCode::Away);
                return None;
            }
            Err(_) => return None,
            _ => {}
        }
    }
}

fn err_code(msg: &str, code: &str) -> Value {
    json!({"t":"res","res":{"exitCode":1,"stdout":"","stderr":format!("{msg}\n"),"code":code}})
}
fn err_res(msg: &str) -> Value {
    err_code(msg, "not_connected")
}

async fn conn(sh: Arc<Shared>, tcp: TcpStream) -> Result<()> {
    // The CLI checks whether the proxy is up with a bare TCP connect; ignore those quietly.
    if matches!(tcp.peek(&mut [0u8; 1]).await, Ok(0) | Err(_)) {
        return Ok(());
    }
    let origin = Arc::new(Mutex::new(None::<String>));
    let o2 = origin.clone();
    #[allow(clippy::result_large_err)]
    let cb = move |req: &Request, resp: Response| {
        let o = req
            .headers()
            .get("origin")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        if o.as_ref().is_some_and(|o| o != EXT_ORIGIN) {
            let r = http::Response::builder()
                .status(403)
                .body(Some("forbidden origin".to_string()))
                .unwrap();
            return Err(r);
        }
        *o2.lock().unwrap() = o;
        Ok(resp)
    };
    let mut ws = tokio_tungstenite::accept_hdr_async(tcp, cb)
        .await
        .context("upgrade rejected")?;
    let is_ext_origin = origin.lock().unwrap().is_some();

    let np = nonce();
    send(&mut ws, json!({"t":"challenge","nonce":np})).await?;
    let auth = timeout(Duration::from_secs(10), next_json(&mut ws))
        .await?
        .context("closed before auth")?;
    let s = |k: &str| auth[k].as_str().unwrap_or("").to_string();
    let (role, nc) = (s("role"), s("nonce"));
    let fail = |m: &'static str| json!({"t":"error","error":m});
    if auth["t"] != "auth" || !["cli", "ext"].contains(&role.as_str()) || (role == "ext") != is_ext_origin {
        send(&mut ws, fail("authentication failed: role not allowed for this origin"))
            .await
            .ok();
        anyhow::bail!("rejected: bad auth message or role/origin mismatch (role '{role}')");
    }
    if !verify(&sh.secret, &format!("bctl1|client|{role}|{np}|{nc}"), &s("mac")) {
        send(&mut ws, fail("authentication failed (re-pair with `bvl pair`)"))
            .await
            .ok();
        anyhow::bail!("authentication failed (role {role})");
    }
    let m = mac(&sh.secret, &format!("bctl1|server|{role}|{nc}|{np}"));
    send(&mut ws, json!({"t":"welcome","mac":m,"version":VERSION})).await?;
    log(&format!("{role} connected (version {})", s("version")));
    if role == "ext" {
        let info = auth["info"].clone();
        let update = pending_update(&sh, &info);
        ext_conn(&sh, ws, info, update).await;
        Ok(())
    } else {
        cli_conn(&sh, ws).await
    }
}

/// A managed extension running a different version than the embedded one gets the managed folder rewritten
/// and an `update` message. Returns the version to announce, if any. Never fails the connection.
fn pending_update(sh: &Shared, info: &Value) -> Option<&'static str> {
    let emb = EMBEDDED_EXT_VERSION?;
    if info["managed"] != true || info["extVersion"].as_str() == Some(emb) {
        return None;
    }
    match crate::embed::write_managed(&sh.secret, sh.port) {
        Ok(p) => {
            log(&format!(
                "extension {} -> {emb}: rewrote {}",
                info["extVersion"].as_str().unwrap_or("?"),
                p.display()
            ));
            Some(emb)
        }
        Err(e) => {
            log(&format!("cannot update managed extension folder: {e:#}"));
            None
        }
    }
}

async fn ext_conn(sh: &Shared, mut ws: Ws, info: Value, update: Option<&str>) {
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let (id, conn) = {
        let mut st = sh.st.lock().unwrap();
        st.next += 1;
        let conn = st.next;
        let id = match info["browserId"].as_str().filter(|s| !s.is_empty()) {
            Some(s) => s.to_string(),
            None => format!("conn-{conn}"), // an extension that predates browser ids
        };
        if let Some(v) = update {
            tx.send(json!({"t":"update","version":v}).to_string()).ok();
        }
        // The same browser reconnecting replaces its old entry; dropping the old sender ends the old loop.
        let old = st.exts.iter().position(|e| e.id == id);
        if let Some(i) = old {
            st.exts.remove(i);
        } else {
            st.changed = true;
        }
        st.exts.push(Ext {
            id: id.clone(),
            conn,
            tx,
            info,
            alive: Instant::now(),
        });
        st.lost.remove(&id);
        st.loops += 1;
        st.busy_at = Instant::now();
        st.settle();
        (id, conn)
    };
    sh.alive.notify_waiters(); // wakes a probe of the connection this one replaced
    log(&format!("browser {id} connected"));
    let mut clean = false;
    loop {
        tokio::select! {
            m = rx.recv() => match m {
                Some(s) => if ws.send(Message::text(s)).await.is_err() { break },
                None => break,
            },
            m = next_json_noting(&mut ws, &mut clean) => match m {
                None => break,
                Some(v) => {
                    if matches!(v["t"].as_str(), Some("ping" | "pong")) {
                        if let Some(e) = sh.st.lock().unwrap().exts.iter_mut().find(|e| e.conn == conn) {
                            e.alive = Instant::now();
                        }
                        sh.alive.notify_waiters();
                    }
                    route(sh, &v)
                }
            },
        }
    }
    // A dead peer may never complete the close handshake.
    timeout(Duration::from_secs(1), ws.close(None)).await.ok();
    let mut st = sh.st.lock().unwrap();
    st.loops -= 1;
    st.busy_at = Instant::now();
    if let Some(i) = st.exts.iter().position(|e| e.conn == conn) {
        let e = st.exts.remove(i);
        st.changed = true;
        // A close the extension chose (switched off) leaves no loss behind, and hands `current` over;
        // a torn-down connection keeps its slot for the wake window.
        if !clean {
            st.lost.insert(
                e.id,
                Lost {
                    at: Instant::now(),
                    reason: "vanished",
                    info: e.info,
                },
            );
        }
        st.settle();
    }
    let dead: Vec<u64> = st
        .pending
        .iter()
        .filter(|(_, p)| p.owner == conn)
        .map(|(k, _)| *k)
        .collect();
    for k in dead {
        let p = st.pending.remove(&k).unwrap();
        p.out.send(err_res("browser extension disconnected")).ok();
    }
    drop(st);
    sh.alive.notify_waiters(); // a probe of this connection need not wait out its timeout
    log(&format!("browser {id} disconnected"));
}

/// Forward ext `event`/`res` messages to the waiting CLI, minus the id.
fn route(sh: &Shared, v: &Value) {
    let (Some(t), Some(id)) = (v["t"].as_str(), v["id"].as_u64()) else {
        return;
    };
    let mut st = sh.st.lock().unwrap();
    match t {
        "event" => {
            if let Some(p) = st.pending.get(&id) {
                p.out.send(json!({"t":"event","stderr":v["stderr"]})).ok();
            }
        }
        "res" => {
            if let Some(p) = st.pending.remove(&id) {
                p.out.send(json!({"t":"res","res":v["res"]})).ok();
            }
        }
        _ => {}
    }
}

fn lost_json(l: &Lost, wake: Duration) -> Value {
    let age = l.at.elapsed();
    json!({"reason":l.reason,"ageSecs":age.as_secs(),"waitSecs":wake.saturating_sub(age).as_secs()})
}

/// The browsers for `status` / `browsers`: every connected one, plus the current one while it is lost.
/// `dead` are connected browsers that did not answer a probe (busy ones are not dropped).
fn listing(st: &State, dead: &HashSet<u64>) -> Vec<Value> {
    let mut v: Vec<Value> = st
        .exts
        .iter()
        .map(|e| {
            let mut x = st.entry(&e.info, &e.id);
            if dead.contains(&e.conn) {
                x["lost"] = json!({"reason":"unresponsive","ageSecs":0,"waitSecs":0});
            }
            x
        })
        .collect();
    if let Some(c) = st.current.as_deref() {
        if let (Some(l), false) = (
            st.lost.get(c).filter(|_| st.lost_live(c)),
            st.exts.iter().any(|e| e.id == c),
        ) {
            let mut x = st.entry(&l.info, c);
            x["lost"] = lost_json(l, st.wake);
            v.push(x);
        }
    }
    v
}

/// Counts an open authenticated CLI connection (the proxy does not exit while one is open).
struct CliGuard<'a>(&'a Shared);
impl<'a> CliGuard<'a> {
    fn new(sh: &'a Shared) -> Self {
        let mut st = sh.st.lock().unwrap();
        st.clis += 1;
        st.busy_at = Instant::now();
        CliGuard(sh)
    }
}
impl Drop for CliGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.0.st.lock().unwrap();
        st.clis -= 1;
        st.busy_at = Instant::now();
    }
}

async fn cli_conn(sh: &Shared, mut ws: Ws) -> Result<()> {
    let _open = CliGuard::new(sh);
    let msg = timeout(Duration::from_secs(10), next_json(&mut ws))
        .await?
        .context("closed before request")?;
    match msg["t"].as_str() {
        Some("status") => {
            // `"probe": false`: the CLI's own version check, which must not wait for a ping.
            let dead = if msg["probe"] == false {
                HashSet::new()
            } else {
                probe_all(sh).await
            };
            let v = {
                let mut st = sh.st.lock().unwrap();
                st.settle();
                let cur = st.current.clone();
                let cur_ext = cur.as_ref().and_then(|c| st.exts.iter().find(|e| &e.id == c));
                let ext = cur_ext
                    .filter(|e| !dead.contains(&e.conn))
                    .map_or(Value::Null, |e| e.info.clone());
                // A recorded loss: requests wait `waitSecs` more for it. Unanswered but not dropped (busy):
                // nothing is recorded and no request would wait (`waitSecs` 0).
                let ext_lost = match (cur.as_deref(), cur_ext) {
                    (Some(c), _) if st.lost_live(c) => lost_json(&st.lost[c], st.wake),
                    (_, Some(e)) if dead.contains(&e.conn) => json!({"reason":"unresponsive","ageSecs":0,"waitSecs":0}),
                    _ => Value::Null,
                };
                let proxy =
                    json!({"version":VERSION,"pid":std::process::id(),"port":sh.port,"pending":st.pending.len()});
                json!({"t":"status","proxy":proxy,"ext":ext,"extLost":ext_lost,"exts":listing(&st, &dead)})
            };
            send(&mut ws, v).await
        }
        Some("browsers") => {
            let dead = probe_all(sh).await;
            let v = {
                let mut st = sh.st.lock().unwrap();
                st.settle();
                listing(&st, &dead)
            };
            send(&mut ws, json!({"t":"browsers","browsers":v})).await
        }
        Some("select") => {
            let q = msg["browser"].as_str().unwrap_or("");
            let r = {
                let mut st = sh.st.lock().unwrap();
                st.settle();
                st.pick(q).map(|i| {
                    let id = st.exts[i].id.clone();
                    st.current = Some(id.clone());
                    st.entry(&st.exts[i].info, &id)
                })
            };
            match r {
                Ok(b) => send(&mut ws, json!({"t":"ok","browser":b})).await,
                Err(e) => send(&mut ws, json!({"t":"error","error":e,"code":"bad_args"})).await,
            }
        }
        Some("shutdown") => {
            // Fail every in-flight request (their CLIs get a `res`) and tell the extension to stop them, then
            // close every extension connection (no message: extensions stay on and reconnect).
            {
                let mut st = sh.st.lock().unwrap();
                for (id, p) in st.pending.drain() {
                    p.out.send(err_res("proxy is shutting down")).ok();
                    p.ext.send(json!({"t":"cancel","id":id}).to_string()).ok();
                }
                // Dropping the senders (after the queued cancels) ends the connection loops.
                st.exts.clear();
                st.current = None;
            }
            sh.stop.notify_one();
            send(&mut ws, json!({"t":"ok"})).await
        }
        Some("req") => request(sh, &mut ws, msg["req"].clone()).await,
        _ => Ok(()),
    }
}

async fn request(sh: &Shared, ws: &mut Ws, mut req: Value) -> Result<()> {
    // The extension never sees `browser`: the proxy resolves it.
    let want = req
        .as_object_mut()
        .and_then(|o| o.remove("browser"))
        .and_then(|b| b.as_str().map(String::from))
        .filter(|b| !b.is_empty());
    let start = Instant::now();
    let mut told = false;
    let mut probed = None;
    let mut waited = false;
    let (owner, ext, hint) = loop {
        enum Step {
            Ready(u64, mpsc::UnboundedSender<String>, bool),
            Ambiguous(String),
            Wait { lost: bool, list: String },
        }
        let step = {
            let mut st = sh.st.lock().unwrap();
            st.settle();
            let mut ambiguous = None;
            let target = match &want {
                None => st.current.clone().and_then(|c| st.exts.iter().position(|e| e.id == c)),
                Some(q) => match st.find(q).as_slice() {
                    [i] => Some(*i),
                    [] => None,
                    _ => {
                        ambiguous = st.pick(q).err();
                        None
                    }
                },
            };
            match target {
                _ if ambiguous.is_some() => Step::Ambiguous(ambiguous.unwrap_or_default()),
                Some(i) => Step::Ready(
                    st.exts[i].conn,
                    st.exts[i].tx.clone(),
                    waited || probed == Some(st.exts[i].conn),
                ),
                None => Step::Wait {
                    lost: match &want {
                        None => !st.lost.is_empty(),
                        Some(q) => st.lost_matches(q),
                    },
                    list: st.describe(),
                },
            }
        };
        match step {
            Step::Ready(conn, tx, true) => {
                let mut st = sh.st.lock().unwrap();
                let i = st.exts.iter().position(|e| e.conn == conn);
                let hint = match i {
                    Some(i) if st.exts.len() > 1 && st.changed => Some(format!(
                        "note: {} browsers connected, using {} ({}); see bvl browser list\n",
                        st.exts.len(),
                        st.exts[i].info["browser"].as_str().unwrap_or("unknown browser"),
                        st.exts[i].id
                    )),
                    _ => None,
                };
                if st.exts.len() <= 1 || hint.is_some() {
                    st.changed = false;
                }
                break (conn, tx, hint);
            }
            Step::Ambiguous(m) => return send(ws, err_code(&m, "bad_args")).await,
            Step::Ready(conn, _, false) => {
                // Probe it (a dead worker is dropped, which makes the next round wait for it), then look again.
                probed = Some(conn);
                probe_one(sh, conn, true).await;
                continue;
            }
            Step::Wait { lost, list } => {
                waited = true; // whatever connects meanwhile is fresh: no probe
                               // A worker that died restarts by itself: wait for it (until `wake_wait` after it was lost, and
                               // at least `ext_wait`), and say so. A loss older than `wake_wait` is no longer a reason to wait.
                if lost && !told {
                    told = true;
                    let note = format!(
                        "browser extension stopped responding; waiting for it to restart (up to {} s) …\n",
                        sh.wake_wait.as_secs()
                    );
                    send(ws, json!({"t":"event","stderr":note})).await?;
                }
                if !lost && start.elapsed() >= sh.ext_wait {
                    let msg = match (&want, list.is_empty()) {
                        (Some(q), false) => format!(
                            "no connected browser matches '{q}' (connected: {list}). Run `bvl browser list`, or ask the user to switch the extension on in that browser."
                        ),
                        _ => (if told { WORKER_DEAD } else { NOT_CONNECTED }).to_string(),
                    };
                    return send(ws, err_res(&msg)).await;
                }
                sleep(Duration::from_millis(50)).await;
            }
        }
    };
    let (out, mut inbox) = mpsc::unbounded_channel();
    let id = {
        let mut st = sh.st.lock().unwrap();
        st.next += 1;
        let id = st.next;
        st.active += 1;
        st.pending.insert(
            id,
            Pending {
                owner,
                ext: ext.clone(),
                out,
            },
        );
        id
    };
    // Every exit path (return, `?`, dropped future) removes the entry and cancels it in the extension.
    let _guard = Guard { sh, id };
    if let Some(h) = hint {
        send(ws, json!({"t":"event","stderr":h})).await?;
    }
    if ext.send(json!({"t":"req","id":id,"req":req}).to_string()).is_err() {
        return send(ws, err_res("browser extension disconnected")).await;
    }
    loop {
        tokio::select! {
            m = inbox.recv() => match m {
                Some(v) => {
                    let done = v["t"] == "res";
                    send(ws, v).await?;
                    if done { return Ok(()); }
                }
                None => return Ok(()),
            },
            m = next_json(ws) => if m.is_none() { return Ok(()); },
        }
    }
}

/// Ends a request on every path: if it is still pending (not answered, not failed by disconnect/shutdown),
/// forget it and tell the extension to cancel.
struct Guard<'a> {
    sh: &'a Shared,
    id: u64,
}
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        let mut st = self.sh.st.lock().unwrap();
        st.active -= 1;
        st.busy_at = Instant::now();
        if let Some(p) = st.pending.remove(&self.id) {
            p.ext.send(json!({"t":"cancel","id":self.id}).to_string()).ok();
        }
    }
}
