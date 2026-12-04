//! ygghelper — the two non-Yggdrasil halves of YggProxy.
//!
//! `ygghelper server --socks 127.0.0.1:10800 --udpgw 127.0.0.1:7300 [--speedtest 127.0.0.1:7301] [--allow-lan]`
//!     Exit node: SOCKS5 (CONNECT, no auth) to the internet plus a udpgw server for UDP.
//!     tcp_node exposes the SOCKS port over Yggdrasil (`--forward 1080:10800`).
//!     Loopback/LAN destinations are refused, except the udpgw and speed-test addresses.
//!
//!     `--proxy-protocol`: every connection starts with tcp_node's PROXY v1 line (the client's
//!     Yggdrasil address); `--limits FILE` (`total_down= total_up= client_down= client_up=`,
//!     kbit/s, 0 = none) caps the server and each client, re-read live. With PROXY lines the
//!     server also prints `STAT client ADDR active=N tx=N rx=N` for active clients.
//!
//!     Speed test (iperf-like, client <-> exit over the overlay), reached through SOCKS CONNECT:
//!     the client sends `[mode, seconds]`; `D` = the server sends data for that long and closes,
//!     `U` = the server reads for that long from the first byte and answers with
//!     `bytes:u64be, ms:u64be`. At most 2 tests at once, 30 s each.
//!
//! `ygghelper tun --ctl PATH --socks 127.0.0.1:10808 [--udpgw 127.0.0.1:7300] [--mtu 1500] [--ipv6]`
//!     Client: listens on the unix socket PATH, receives the VpnService tun fd via SCM_RIGHTS,
//!     then runs tun2proxy over the local SOCKS port (tcp_node `--connect 10808:[server]:1080`).
//!     `--udpgw` is the udpgw address as seen by the exit node. Exits when the control
//!     connection closes.
//!
//! `ygghelper tun --name NAME --socks 127.0.0.1:10808 [--udpgw ...] [--mtu 1500] [--ipv6]` (Windows)
//!     Client: creates the Wintun adapter NAME (wintun.dll next to the exe) and runs tun2proxy on
//!     it. The caller sets routes and DNS. Exits when stdin closes.
//!
//!     `--access FILE`: the exit is closed — only addresses with a key in FILE (or every address,
//!     when it is public) may use it; see `access.rs`. Prints `ACCESS bind ID ADDR` and
//!     `ACCESS request ADDR` when a key is used or access is asked for.
//!
//! `ygghelper access FILE list | new NAME DAYS | approve ADDR DAYS [NAME] | renew ID [DAYS] |
//!     unbind ID | revoke ID | deny ADDR | forget ADDR | password on [DAYS] | password off |
//!     public on --accept-risk | public off`
//!     Manage FILE (the Android app); prints the whole file as JSON (or `ERROR ...`).
//!
//! Status lines on stdout, for the app: `STAT tun tx=N rx=N`,
//! `STAT server active=N total=N denied=N tx=N rx=N`, `READY ...`, `ERROR ...`.

mod access;
mod chat;
mod limit;
mod router;
mod udpgw_server;

use std::io::Write;
use std::net::{IpAddr, SocketAddr};
#[cfg(unix)]
use std::os::fd::RawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

pub(crate) fn out(line: &str) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{line}");
    let _ = o.flush();
}

fn die(msg: &str) -> ! {
    out(&format!("ERROR {msg}"));
    eprintln!("ygghelper: {msg}");
    std::process::exit(1);
}

const USAGE: &str = "usage:
  ygghelper server --socks ADDR [--udpgw ADDR] [--speedtest ADDR] [--allow-lan]
                   [--proxy-protocol] [--limits FILE] [--access FILE] [--fwmark N] [-v LEVEL]
                   [--ckr] [--peer URI]... [--server-name NAME]
  ygghelper chat ACCESS_FILE list [SEEN_MS]|history ADDR [SINCE_MS]|send ADDR TEXT
  ygghelper access FILE list|new NAME DAYS|approve ADDR DAYS [NAME]|renew ID [DAYS]|unbind ID|
                        revoke ID|deny ADDR|password on [DAYS]|password off|public on --accept-risk|public off
  ygghelper tun --ctl PATH --socks ADDR [--udpgw ADDR] [--mtu N] [--ipv6] [-v LEVEL]
                [--ygg-socks ADDR [--alfis IP,IP] [--no-exit]]";

struct Opts {
    socks: Option<SocketAddr>,
    udpgw: Option<SocketAddr>,
    speedtest: Option<SocketAddr>,
    proxy_protocol: bool,
    limits: Option<String>,
    access: Option<String>,
    /// tun: the node's SOCKS into Yggdrasil — Yggdrasil addresses and ALFIS names go there.
    ygg_socks: Option<SocketAddr>,
    /// tun: ALFIS resolvers (Yggdrasil addresses); default: router::RESOLVERS.
    alfis: Vec<std::net::Ipv6Addr>,
    /// tun: Yggdrasil only — no exit, the rest of the tunnel's traffic goes direct.
    no_exit: bool,
    fwmark: u32,
    ctl: Option<String>,
    name: Option<String>,
    /// tun2proxy DNS mode: `virtual` (the exit resolves names) or `over-tcp` (real answers from
    /// --dns-addr over TCP through the tunnel; needed where the node resolves peer hostnames
    /// through the same system DNS).
    dns: String,
    dns_addr: String,
    mtu: u16,
    ipv6: bool,
    allow_lan: bool,
    /// `--ckr`: this node is also a crypto-key routing exit (told to Ratatoskr clients).
    ckr: bool,
    /// `--peer URI` (repeatable): this node accepts Yggdrasil peers there (told to clients).
    peers: Vec<String>,
    /// `--server-name`: what clients see instead of the bare address (told to them).
    server_name: Option<String>,
    verbosity: String,
}

fn parse(args: &[String]) -> Opts {
    let mut o = Opts { socks: None, udpgw: None, speedtest: None, proxy_protocol: false, limits: None, access: None, ygg_socks: None, alfis: Vec::new(), no_exit: false, fwmark: 0, ctl: None, name: None, dns: "virtual".into(), dns_addr: "8.8.8.8".into(), mtu: 1500, ipv6: false, allow_lan: false, ckr: false, peers: Vec::new(), server_name: None, verbosity: "info".into() };
    let mut it = args.iter();
    let addr = |v: Option<&String>, f: &str| -> SocketAddr {
        v.and_then(|s| s.parse().ok()).unwrap_or_else(|| die(&format!("{f}: want IP:PORT")))
    };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--socks" => o.socks = Some(addr(it.next(), "--socks")),
            "--udpgw" => o.udpgw = Some(addr(it.next(), "--udpgw")),
            "--speedtest" => o.speedtest = Some(addr(it.next(), "--speedtest")),
            "--proxy-protocol" => o.proxy_protocol = true,
            "--fwmark" => {
                o.fwmark = it
                    .next()
                    .and_then(|v| v.strip_prefix("0x").map(|h| u32::from_str_radix(h, 16).ok()).unwrap_or_else(|| v.parse().ok()))
                    .unwrap_or_else(|| die("--fwmark: want N or 0xN"))
            }
            "--limits" => o.limits = Some(it.next().cloned().unwrap_or_else(|| die("--limits: want FILE"))),
            "--ygg-socks" => o.ygg_socks = Some(addr(it.next(), "--ygg-socks")),
            "--alfis" => {
                o.alfis = it.next().map(|v| v.split(',').filter_map(|a| a.trim().parse().ok()).collect()).unwrap_or_default()
            }
            "--no-exit" => o.no_exit = true,
            "--access" => o.access = Some(it.next().cloned().unwrap_or_else(|| die("--access: want FILE"))),
            "--ctl" => o.ctl = Some(it.next().cloned().unwrap_or_else(|| die("--ctl: want PATH"))),
            "--dns" => o.dns = it.next().cloned().filter(|d| d == "virtual" || d == "over-tcp").unwrap_or_else(|| die("--dns: virtual or over-tcp")),
            "--dns-addr" => o.dns_addr = it.next().cloned().filter(|a| a.parse::<IpAddr>().is_ok()).unwrap_or_else(|| die("--dns-addr: want IP")),
            "--name" => o.name = Some(it.next().cloned().unwrap_or_else(|| die("--name: want NAME"))),
            "--mtu" => o.mtu = it.next().and_then(|s| s.parse().ok()).filter(|m| *m >= 576).unwrap_or_else(|| die("--mtu: want >= 576")),
            "--ipv6" => o.ipv6 = true,
            "--allow-lan" => o.allow_lan = true,
            "--ckr" => o.ckr = true,
            "--server-name" => {
                o.server_name = it.next().map(|n| n.chars().filter(|c| !c.is_control()).take(40).collect::<String>().trim().to_string()).filter(|n| !n.is_empty())
            }
            "--peer" => o.peers.push(it.next().cloned().filter(|u| u.len() <= 255).unwrap_or_else(|| die("--peer: want URI"))),
            "-v" | "--verbosity" => o.verbosity = it.next().cloned().unwrap_or_else(|| die("-v: want level")),
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => die(&format!("unknown option {other}\n{USAGE}")),
        }
    }
    o
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else { die(USAGE) };
    if cmd == "chat" {
        match chat_cli(&args[1..]) {
            Ok(v) => out(&v),
            Err(e) => die(&e),
        }
        return;
    }
    if cmd == "access" {
        match access_cli(&args[1..]) {
            Ok(v) => out(&v),
            Err(e) => die(&e),
        }
        return;
    }
    let o = parse(&args[1..]);
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(o.verbosity.clone()))
        .format_timestamp_secs()
        .init();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .unwrap_or_else(|e| die(&format!("runtime: {e}")));
    let res = match cmd.as_str() {
        "server" => rt.block_on(server_main(o)),
        "tun" => tun_main(&rt, o),
        // Testing aid: only the router (prints `ROUTER addr`), until killed.
        "router" => proxy_addr(&rt, &o).map(|_| rt.block_on(std::future::pending::<()>())),
        _ => die(USAGE),
    };
    if let Err(e) = res {
        die(&e);
    }
}

// ------------------------------------------------------------------------------------------
// server: SOCKS5 exit + udpgw
// ------------------------------------------------------------------------------------------

#[derive(Default)]
struct ServerStats {
    active: AtomicU64,
    total: AtomicU64,
    denied: AtomicU64,
    tx: AtomicU64,
    rx: AtomicU64,
}

async fn server_main(o: Opts) -> Result<(), String> {
    let socks = o.socks.ok_or("server: --socks required")?;
    let token = CancellationToken::new();
    if let Some(gw) = o.udpgw {
        let args = udpgw_server::UdpGwArgs {
            listen_addr: gw,
            udp_mtu: 10240,
            udp_timeout: 3,
            #[cfg(unix)]
            daemonize: false,
            verbosity: log::LevelFilter::Info,
        };
        let t = token.clone();
        tokio::spawn(async move {
            if let Err(e) = udpgw_server::run(args, t).await {
                out(&format!("ERROR udpgw: {e}"));
                std::process::exit(1);
            }
        });
    }
    if let Some(st) = o.speedtest {
        let l = TcpListener::bind(st).await.map_err(|e| format!("bind {st}: {e}"))?;
        tokio::spawn(speedtest_serve(l));
    }
    let listener = TcpListener::bind(socks).await.map_err(|e| format!("bind {socks}: {e}"))?;
    let show = |a: Option<SocketAddr>| a.map(|a| a.to_string()).unwrap_or("-".into());
    out(&format!("READY server socks={socks} udpgw={} speedtest={}", show(o.udpgw), show(o.speedtest)));

    let stats = Arc::new(ServerStats::default());
    let limiter = Arc::new(limit::Limiter::new(limit::Limits::default()));
    if let Some(path) = o.limits.clone() {
        tokio::spawn(limit::watch_file(path, limiter.clone()));
    }
    {
        let s = stats.clone();
        let lim = limiter.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let mut clients = lim.clients();
                clients.sort_by_key(|c| std::cmp::Reverse(c.2 + c.3));
                for (a, active, tx, rx) in clients.into_iter().take(32) {
                    out(&format!("STAT client {a} active={active} tx={tx} rx={rx}"));
                }
                out(&format!(
                    "STAT server active={} total={} denied={} tx={} rx={}",
                    s.active.load(Ordering::Relaxed),
                    s.total.load(Ordering::Relaxed),
                    s.denied.load(Ordering::Relaxed),
                    s.tx.load(Ordering::Relaxed),
                    s.rx.load(Ordering::Relaxed)
                ));
            }
        });
    }
    let gate = o.access.clone().map(|p| {
        let g = Arc::new(Gate::new(std::path::PathBuf::from(p)));
        tokio::spawn(g.clone().watch());
        g
    });
    let policy = Arc::new(Policy { allow_lan: o.allow_lan, local_ok: [o.udpgw, o.speedtest].into_iter().flatten().collect(), fwmark: o.fwmark, gate, ckr: o.ckr, peers: o.peers.clone(), name: o.server_name.clone() });
    let limit = Arc::new(tokio::sync::Semaphore::new(1024));
    loop {
        let (conn, _) = listener.accept().await.map_err(|e| format!("accept: {e}"))?;
        let Ok(permit) = limit.clone().try_acquire_owned() else {
            continue; // over the limit: drop the connection
        };
        let (stats, policy, lim) = (stats.clone(), policy.clone(), limiter.clone());
        let pp = o.proxy_protocol;
        tokio::spawn(async move {
            stats.total.fetch_add(1, Ordering::Relaxed);
            stats.active.fetch_add(1, Ordering::Relaxed);
            if let Err(e) = socks_session(conn, &policy, &stats, &lim, pp).await {
                log::debug!("socks: {e}");
            }
            stats.active.fetch_sub(1, Ordering::Relaxed);
            drop(permit);
        });
    }
}

struct Policy {
    allow_lan: bool,
    /// Our own services reachable through SOCKS (udpgw, speed test).
    local_ok: Vec<SocketAddr>,
    /// SO_MARK for outbound connections (Linux): keeps them out of a VPN on the same host.
    fwmark: u32,
    /// `--access`: closed exit.
    gate: Option<Arc<Gate>>,
    /// `--ckr`: a crypto-key routing exit runs on the same node.
    ckr: bool,
    /// `--peer`: where the node accepts Yggdrasil peers.
    peers: Vec<String>,
    /// `--server-name`.
    name: Option<String>,
}

/// The access file, re-read when it changes; the exit writes it on a bind or a request.
struct Gate {
    path: std::path::PathBuf,
    cur: std::sync::Mutex<(access::Access, Option<std::time::SystemTime>)>,
    /// Limits guessing of the access password.
    lim: std::sync::Mutex<access::Limiter>,
}

impl Gate {
    fn new(path: std::path::PathBuf) -> Gate {
        let g = Gate { path, cur: Default::default(), lim: Default::default() };
        g.reload();
        g
    }

    fn reload(&self) {
        let m = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        let mut c = self.cur.lock().unwrap();
        if m != c.1 || m.is_none() {
            *c = (access::Access::load(&self.path), m);
        }
    }

    async fn watch(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            self.reload();
        }
    }

    fn granted(&self, addr: &str) -> bool {
        self.cur.lock().unwrap().0.granted(addr, access::now())
    }

    /// Bind a key or record a request (written to the file); also when the access ends.
    async fn check(self: &Arc<Self>, addr: String, user: String, secret: String, record: bool) -> (access::Auth, u64) {
        // With a password on, a secret from a device without access may be a guess: few tries.
        let guess = !secret.trim().is_empty() && {
            let c = self.cur.lock().unwrap();
            c.0.password.is_some() && !c.0.granted(&addr, access::now())
        };
        if guess && !self.lim.lock().unwrap().allow(&addr, secret.trim(), access::now()) {
            log::warn!("access: too many wrong keys from {addr}");
            return (access::Auth::BadKey, 0);
        }
        let g = self.clone();
        let (a2, s2) = (addr.clone(), secret.trim().to_string());
        let r = tokio::task::spawn_blocking(move || {
            let mut changed = false;
            let res = access::Access::update(&g.path, |a| {
                let t = access::now();
                let (r, c) = a.check(&addr, &user, &secret, record, t);
                changed = c;
                (r, a.keys.iter().find(|k| k.addr.as_deref() == Some(addr.as_str())).map(|k| k.id.clone()), a.expires_of(&addr, t).unwrap_or(0))
            });
            match res {
                Ok((r, id, exp)) => {
                    if changed {
                        match r {
                            access::Auth::Ok => out(&format!("ACCESS bind {} {addr}", id.unwrap_or_default())),
                            _ => out(&format!("ACCESS request {addr}")),
                        }
                        g.reload_now();
                    }
                    if guess && r == access::Auth::BadKey {
                        g.lim.lock().unwrap().fail(&a2, &s2, access::now());
                    }
                    (r, exp)
                }
                Err(e) => {
                    log::warn!("access file: {e}");
                    (access::Auth::Pending, 0)
                }
            }
        })
        .await;
        r.unwrap_or((access::Auth::Pending, 0))
    }

    /// A request from `addr` waits for the owner.
    fn pending(&self, addr: &str) -> bool {
        self.cur.lock().unwrap().0.requests.iter().any(|r| r.addr == addr)
    }

    fn expires_of(&self, addr: &str) -> u64 {
        self.cur.lock().unwrap().0.expires_of(addr, access::now()).unwrap_or(0)
    }

    fn reload_now(&self) {
        let m = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        *self.cur.lock().unwrap() = (access::Access::load(&self.path), m);
    }
}

/// A chat request on the 0x80 method (the leading 2 already read; see chat.rs). Who may write:
/// a client with access, or one whose request waits for the owner.
async fn chat_request<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(c: &mut S, policy: &Policy, addr: &str) -> std::io::Result<()> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Instant;
    // One writer of chat-in.json in this process; the minute's messages per client.
    static WRITE: Mutex<()> = Mutex::new(());
    static RATE: std::sync::OnceLock<Mutex<HashMap<String, Vec<Instant>>>> = std::sync::OnceLock::new();
    let mut op = [0u8; 1];
    c.read_exact(&mut op).await?;
    let gate = policy.gate.as_ref();
    let allowed = gate.is_some_and(|g| g.granted(addr) || g.pending(addr));
    let path = gate.map(|g| g.path.clone()).unwrap_or_default();
    match op[0] {
        1 => {
            let mut b = [0u8; 8];
            c.read_exact(&mut b).await?;
            if !allowed {
                return c.write_all(&[2, chat::ST_DENIED]).await;
            }
            let since = u64::from_be_bytes(b);
            let a = addr.to_string();
            let lines = tokio::task::spawn_blocking(move || chat::conversation(&path, &a, since, chat::SYNC_MAX)).await.unwrap_or_default();
            let mut r = vec![2, chat::ST_OK];
            r.extend_from_slice(&chat::encode_lines(&lines));
            c.write_all(&r).await
        }
        2 => {
            let mut l = [0u8; 2];
            c.read_exact(&mut l).await?;
            let len = u16::from_be_bytes(l) as usize;
            if len > chat::MAX_TEXT * 4 {
                return c.write_all(&[2, chat::ST_LIMIT]).await;
            }
            let mut text = vec![0u8; len];
            c.read_exact(&mut text).await?;
            if !allowed {
                return c.write_all(&[2, chat::ST_DENIED]).await;
            }
            let Some(text) = chat::clean(&String::from_utf8_lossy(&text)) else { return c.write_all(&[2, chat::ST_LIMIT]).await };
            let limited = {
                let mut rate = RATE.get_or_init(Default::default).lock().unwrap();
                let v = rate.entry(addr.to_string()).or_default();
                v.retain(|t| t.elapsed() < Duration::from_secs(60));
                let full = v.len() >= chat::PER_MINUTE;
                if !full {
                    v.push(Instant::now());
                }
                full
            };
            if limited {
                return c.write_all(&[2, chat::ST_LIMIT]).await;
            }
            let a = addr.to_string();
            let t = tokio::task::spawn_blocking(move || {
                let _w = WRITE.lock().unwrap();
                chat::append(&chat::in_path(&path), &a, &text)
            })
            .await
            .map_err(std::io::Error::other)??;
            out(&format!("CHAT {addr}"));
            let mut r = vec![2, chat::ST_OK];
            r.extend_from_slice(&t.to_be_bytes());
            c.write_all(&r).await
        }
        _ => c.write_all(&[2, chat::ST_LIMIT]).await,
    }
}

/// `ygghelper chat ACCESS_FILE …`: the owner's side for the Android app (JSON out).
fn chat_cli(args: &[String]) -> Result<String, String> {
    let path = std::path::PathBuf::from(args.first().ok_or(USAGE)?);
    let a = |i: usize| args.get(i).map(String::as_str);
    let num = |s: Option<&str>| s.and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    match a(1).unwrap_or("list") {
        "list" => {
            let v: Vec<serde_json::Value> = chat::conversations(&path, num(a(2)))
                .into_iter()
                .map(|(addr, last, new)| serde_json::json!({"addr": addr, "last": last, "new": new}))
                .collect();
            Ok(serde_json::to_string(&v).unwrap_or_default())
        }
        "history" => {
            let addr = a(2).and_then(access::norm_addr).ok_or("ADDR: a Yggdrasil address")?;
            Ok(serde_json::to_string(&chat::conversation(&path, &addr, num(a(3)), 500)).unwrap_or_default())
        }
        "send" => {
            let addr = a(2).and_then(access::norm_addr).ok_or("ADDR: a Yggdrasil address")?;
            let text = chat::clean(&args.get(3..).map(|t| t.join(" ")).unwrap_or_default()).ok_or("TEXT: 1..1000 bytes")?;
            let t = chat::append(&chat::out_path(&path), &addr, &text).map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"t": t}).to_string())
        }
        _ => Err(USAGE.into()),
    }
}

/// `ygghelper access FILE ...` (see the module docs).
fn access_cli(args: &[String]) -> Result<String, String> {
    use access::Access;
    let path = std::path::PathBuf::from(args.first().ok_or(USAGE)?);
    let a = |i: usize| args.get(i).map(String::as_str);
    let t = access::now();
    let days = |s: Option<&str>| -> Result<u32, String> {
        s.and_then(|d| d.parse::<u32>().ok()).filter(|d| (1..=access::MAX_DAYS).contains(d)).ok_or_else(|| "DAYS: 1..365".to_string())
    };
    let addr = |s: Option<&str>| s.and_then(access::norm_addr).ok_or_else(|| "ADDR: a Yggdrasil address".to_string());
    let r: Result<(), String> = match a(1).unwrap_or("list") {
        "list" => Ok(()),
        "new" => {
            let (name, d) = (a(2).unwrap_or("").to_string(), days(a(3))?);
            Access::update(&path, |x| { x.create(&name, d, None, t); }).map_err(|e| e.to_string())
        }
        "approve" => {
            let (ad, d, name) = (addr(a(2))?, days(a(3))?, a(4).unwrap_or("").to_string());
            Access::update(&path, |x| { x.create(&name, d, Some(&ad), t); }).map_err(|e| e.to_string())
        }
        "renew" => {
            let id = a(2).ok_or("ID")?.to_string();
            let d = match a(3) { Some(_) => Some(days(a(3))?), None => None };
            Access::update(&path, |x| x.renew(&id, d, t).map(|_| ())).map_err(|e| e.to_string())?.ok_or("no such key".into())
        }
        "unbind" => {
            let id = a(2).ok_or("ID")?.to_string();
            Access::update(&path, |x| x.unbind(&id).map(|_| ())).map_err(|e| e.to_string())?.ok_or("no such key".into())
        }
        "revoke" => {
            let id = a(2).ok_or("ID")?.to_string();
            Access::update(&path, |x| x.revoke(&id)).map_err(|e| e.to_string()).map(|_| ())
        }
        "deny" => {
            let ad = addr(a(2))?;
            Access::update(&path, |x| x.deny(&ad, t)).map_err(|e| e.to_string()).map(|_| ())
        }
        "forget" => {
            let ad = addr(a(2))?;
            Access::update(&path, |x| x.forget_denied(&ad)).map_err(|e| e.to_string()).map(|_| ())
        }
        "password" => match a(2) {
            // `password on [DAYS]`: a new password (also changes the old one); the file holds it.
            Some("on") => {
                let d = match a(3) { Some(_) => days(a(3))?, None => 30 };
                Access::update(&path, |x| { x.set_password(d, t); }).map_err(|e| e.to_string())
            }
            Some("off") => Access::update(&path, |x| { x.clear_password(); }).map_err(|e| e.to_string()),
            _ => Err("password on [DAYS]|off".into()),
        },
        "public" => {
            let on = match a(2) { Some("on") => true, Some("off") => false, _ => return Err("public on|off".into()) };
            let accept = args.iter().any(|x| x == "--accept-risk");
            Access::update(&path, |x| x.set_public(on, accept, t)).map_err(|e| e.to_string())?.map_err(String::from)
        }
        other => Err(format!("unknown access command {other}")),
    };
    r?;
    Ok(serde_json::to_string(&Access::load(&path)).unwrap())
}

/// Outbound TCP connect, with `--fwmark` set before connecting.
async fn connect_out(a: SocketAddr, mark: u32) -> std::io::Result<TcpStream> {
    if mark == 0 {
        return TcpStream::connect(a).await;
    }
    let sock = if a.is_ipv6() { tokio::net::TcpSocket::new_v6()? } else { tokio::net::TcpSocket::new_v4()? };
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let m = mark as libc::c_int;
        // SAFETY: setsockopt with a c_int on a socket we own.
        if unsafe { libc::setsockopt(sock.as_raw_fd(), libc::SOL_SOCKET, libc::SO_MARK, &m as *const _ as *const libc::c_void, 4) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    sock.connect(a).await
}

impl Policy {
    fn allowed(&self, sa: &SocketAddr) -> bool {
        if self.local_ok.contains(sa) {
            return true;
        }
        let ip = match sa.ip() {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
            v4 => v4,
        };
        if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
            return false;
        }
        let local = match ip {
            IpAddr::V4(v4) => {
                let o = v4.octets();
                v4.is_private() || v4.is_link_local() || v4.is_broadcast() || (o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT
            }
            IpAddr::V6(v6) => {
                let s = v6.segments()[0];
                (s & 0xfe00) == 0xfc00   // ULA
                    || (s & 0xffc0) == 0xfe80 // link-local
                    || (s & 0xfe00) == 0x0200 // Yggdrasil 200::/7: never via the exit
            }
        };
        !local || self.allow_lan
    }
}

const REP_OK: u8 = 0;
const REP_FAIL: u8 = 1;
const REP_DENIED: u8 = 2;
const REP_HOST: u8 = 4;
const REP_REFUSED: u8 = 5;
const REP_CMD: u8 = 7;
const REP_ATYP: u8 = 8;

async fn reply(c: &mut TcpStream, rep: u8) -> std::io::Result<()> {
    c.write_all(&[5, rep, 0, 1, 0, 0, 0, 0, 0, 0]).await
}

/// Read tcp_node's `PROXY TCP6 SRC DST SPORT DPORT\r\n` line: the client's Yggdrasil address.
async fn read_proxy_v1(c: &mut TcpStream) -> std::io::Result<IpAddr> {
    let mut line = Vec::with_capacity(108);
    let mut b = [0u8; 1];
    while line.len() < 108 {
        c.read_exact(&mut b).await?;
        line.push(b[0]);
        if line.ends_with(b"\r\n") {
            let s = String::from_utf8_lossy(&line);
            let mut f = s.split_whitespace();
            if f.next() == Some("PROXY") {
                f.next();
                if let Some(Ok(ip)) = f.next().map(|a| a.parse::<IpAddr>()) {
                    return Ok(ip);
                }
            }
            break;
        }
    }
    Err(std::io::Error::other("bad PROXY line"))
}

/// Copy `r` to `w` through the buckets; counts into `n` and `extra`.
async fn pump(
    mut r: tokio::net::tcp::ReadHalf<'_>,
    mut w: tokio::net::tcp::WriteHalf<'_>,
    buckets: &[&limit::Bucket],
    count: &[&AtomicU64],
) -> std::io::Result<()> {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = r.read(&mut buf).await?;
        if n == 0 {
            return w.shutdown().await;
        }
        limit::throttle(buckets, n).await;
        w.write_all(&buf[..n]).await?;
        for c in count {
            c.fetch_add(n as u64, Ordering::Relaxed);
        }
    }
}

async fn socks_session(mut c: TcpStream, policy: &Policy, stats: &ServerStats, lim: &limit::Limiter, pp: bool) -> Result<(), String> {
    let _ = c.set_nodelay(true);
    let mut peer: Option<IpAddr> = None;
    let client = if pp {
        let ip = tokio::time::timeout(Duration::from_secs(10), read_proxy_v1(&mut c))
            .await
            .map_err(|_| "no PROXY line".to_string())?
            .map_err(|e| e.to_string())?;
        peer = Some(ip);
        Some(lim.client(ip))
    } else {
        None
    };
    // Closed exit: the client's address (from the PROXY line) must have access.
    let addr = peer.map(|ip| ip.to_string()).unwrap_or_default();
    let open = match &policy.gate {
        None => true,
        Some(g) => g.granted(&addr),
    };
    let hs = async {
        // greeting
        let mut h = [0u8; 2];
        c.read_exact(&mut h).await?;
        if h[0] != 5 {
            return Err(std::io::Error::other("not socks5"));
        }
        let mut m = vec![0u8; h[1] as usize];
        c.read_exact(&mut m).await?;
        if m.contains(&0x80) && peer.is_some() {
            // Ratatoskr client: check / key / request, with the key's end date (see access.rs).
            c.write_all(&[5, 0x80]).await?;
            let mut v = [0u8; 3];
            c.read_exact(&mut v[..1]).await?;
            if v[0] == 2 {
                // Chat with the owner (chat.rs).
                chat_request(&mut c, &policy, &addr).await?;
                return Err(std::io::Error::other("chat"));
            }
            c.read_exact(&mut v[1..]).await?;
            let mut user = vec![0u8; v[2] as usize];
            c.read_exact(&mut user).await?;
            let mut l = [0u8; 1];
            c.read_exact(&mut l).await?;
            let mut pass = vec![0u8; l[0] as usize];
            c.read_exact(&mut pass).await?;
            let (res, exp) = match &policy.gate {
                Some(g) if open => (access::Auth::Ok, g.expires_of(&addr)),
                Some(g) => g.check(addr.clone(), String::from_utf8_lossy(&user).to_string(), String::from_utf8_lossy(&pass).to_string(), v[1] & 1 == 1).await,
                None => (access::Auth::Ok, 0),
            };
            let mut r = vec![1, res as u8];
            r.extend_from_slice(&exp.to_be_bytes());
            // Then what this exit offers (older clients read only the first 10 bytes):
            // bit 0 = a crypto-key routing exit (IP tunnel) on the same node; bit 1 = the node
            // takes peers, followed by `[n, (len, URI) * n]` (clients then peer with it directly).
            // bit 2: the server's name follows as `[len, UTF-8]`; bit 3: the owner takes chat
            // messages (chat.rs).
            let peers: Vec<&String> = policy.peers.iter().take(8).collect();
            let name = policy.name.as_deref().unwrap_or("").as_bytes();
            let name = &name[..name.len().min(120)];
            r.push(policy.ckr as u8 | ((!peers.is_empty() as u8) << 1) | ((!name.is_empty() as u8) << 2) | ((policy.gate.is_some() as u8) << 3));
            if !peers.is_empty() {
                r.push(peers.len() as u8);
                for u in peers {
                    r.push(u.len() as u8);
                    r.extend_from_slice(u.as_bytes());
                }
            }
            if !name.is_empty() {
                r.push(name.len() as u8);
                r.extend_from_slice(name);
            }
            c.write_all(&r).await?;
            return Err(std::io::Error::other(format!("access check: {}", res.name())));
        } else if open && m.contains(&0) {
            c.write_all(&[5, 0]).await?;
        } else if m.contains(&2) && (open || peer.is_some()) {
            // RFC 1929: user = device name, password = key (empty: ask the owner).
            c.write_all(&[5, 2]).await?;
            let mut v = [0u8; 2];
            c.read_exact(&mut v).await?;
            let mut user = vec![0u8; v[1] as usize];
            c.read_exact(&mut user).await?;
            let mut l = [0u8; 1];
            c.read_exact(&mut l).await?;
            let mut pass = vec![0u8; l[0] as usize];
            c.read_exact(&mut pass).await?;
            let res = match (&policy.gate, open) {
                (Some(g), false) => {
                    let (u, p) = (String::from_utf8_lossy(&user).to_string(), String::from_utf8_lossy(&pass).to_string());
                    g.check(addr.clone(), u, p, true).await.0
                }
                _ => access::Auth::Ok,
            };
            c.write_all(&[1, res as u8]).await?;
            if res != access::Auth::Ok {
                return Err(std::io::Error::other(format!("access {}", res.name())));
            }
        } else {
            c.write_all(&[5, 0xff]).await?;
            return Err(std::io::Error::other("no acceptable auth"));
        }
        // request
        let mut r = [0u8; 4];
        c.read_exact(&mut r).await?;
        let (cmd, atyp) = (r[1], r[3]);
        let host: Result<Vec<SocketAddr>, u8> = match atyp {
            1 => {
                let mut b = [0u8; 6];
                c.read_exact(&mut b).await?;
                let ip = std::net::Ipv4Addr::new(b[0], b[1], b[2], b[3]);
                Ok(vec![SocketAddr::new(ip.into(), u16::from_be_bytes([b[4], b[5]]))])
            }
            4 => {
                let mut b = [0u8; 18];
                c.read_exact(&mut b).await?;
                let mut a = [0u8; 16];
                a.copy_from_slice(&b[..16]);
                Ok(vec![SocketAddr::new(std::net::Ipv6Addr::from(a).into(), u16::from_be_bytes([b[16], b[17]]))])
            }
            3 => {
                let mut l = [0u8; 1];
                c.read_exact(&mut l).await?;
                let mut name = vec![0u8; l[0] as usize + 2];
                c.read_exact(&mut name).await?;
                let port = u16::from_be_bytes([name[name.len() - 2], name[name.len() - 1]]);
                let name = String::from_utf8_lossy(&name[..name.len() - 2]).to_string();
                match tokio::time::timeout(Duration::from_secs(10), tokio::net::lookup_host((name.as_str(), port))).await {
                    Ok(Ok(it)) => Ok(it.collect()),
                    _ => Err(REP_HOST),
                }
            }
            _ => Err(REP_ATYP),
        };
        Ok::<_, std::io::Error>((cmd, host))
    };
    let (cmd, host) = tokio::time::timeout(Duration::from_secs(20), hs)
        .await
        .map_err(|_| "handshake timeout".to_string())?
        .map_err(|e| e.to_string())?;
    if cmd != 1 {
        let _ = reply(&mut c, REP_CMD).await;
        return Err(format!("command {cmd} not supported"));
    }
    let addrs = match host {
        Ok(a) => a,
        Err(rep) => {
            let _ = reply(&mut c, rep).await;
            return Err("bad address".into());
        }
    };
    let allowed: Vec<SocketAddr> = addrs.iter().copied().filter(|a| policy.allowed(a)).collect();
    if allowed.is_empty() {
        stats.denied.fetch_add(1, Ordering::Relaxed);
        let _ = reply(&mut c, if addrs.is_empty() { REP_HOST } else { REP_DENIED }).await;
        return Err(format!("denied {addrs:?}"));
    }
    let mut last = REP_FAIL;
    let mut upstream = None;
    for a in allowed.iter().take(4) {
        match tokio::time::timeout(Duration::from_secs(10), connect_out(*a, policy.fwmark)).await {
            Ok(Ok(s)) => {
                upstream = Some(s);
                break;
            }
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => last = REP_REFUSED,
            _ => last = REP_HOST,
        }
    }
    let Some(mut up) = upstream else {
        let _ = reply(&mut c, last).await;
        return Err(format!("connect {allowed:?} failed"));
    };
    let _ = up.set_nodelay(true);
    reply(&mut c, REP_OK).await.map_err(|e| e.to_string())?;
    if let Some(cl) = &client {
        cl.active.fetch_add(1, Ordering::Relaxed);
    }
    let (cr, cw) = c.split();
    let (ur, uw) = up.split();
    // internet -> client is "down", client -> internet is "up".
    let (down_b, up_b): (Vec<&limit::Bucket>, Vec<&limit::Bucket>) = match &client {
        Some(cl) => (vec![&lim.down, &cl.down], vec![&lim.up, &cl.up]),
        None => (vec![&lim.down], vec![&lim.up]),
    };
    let (down_c, up_c): (Vec<&AtomicU64>, Vec<&AtomicU64>) = match &client {
        Some(cl) => (vec![&stats.tx, &cl.tx], vec![&stats.rx, &cl.rx]),
        None => (vec![&stats.tx], vec![&stats.rx]),
    };
    let r = tokio::try_join!(pump(ur, cw, &down_b, &down_c), pump(cr, uw, &up_b, &up_c));
    if let Some(cl) = &client {
        cl.active.fetch_sub(1, Ordering::Relaxed);
    }
    r.map(|_| ()).map_err(|e| e.to_string())
}

// ------------------------------------------------------------------------------------------
// speed test (iperf-like): see the module docs for the protocol
// ------------------------------------------------------------------------------------------

const SPEEDTEST_MAX_SECS: u64 = 30;

async fn speedtest_serve(l: TcpListener) {
    let limit = Arc::new(tokio::sync::Semaphore::new(2));
    loop {
        let Ok((c, _)) = l.accept().await else { continue };
        let Ok(permit) = limit.clone().try_acquire_owned() else {
            continue; // busy: drop the connection
        };
        tokio::spawn(async move {
            if let Err(e) = speedtest_session(c).await {
                log::debug!("speedtest: {e}");
            }
            drop(permit);
        });
    }
}

async fn speedtest_session(mut c: TcpStream) -> std::io::Result<()> {
    use tokio::time::{timeout, timeout_at, Instant};
    let _ = c.set_nodelay(true);
    let mut h = [0u8; 2];
    timeout(Duration::from_secs(10), c.read_exact(&mut h)).await.map_err(|_| std::io::Error::other("no header"))??;
    let secs = (h[1] as u64).clamp(1, SPEEDTEST_MAX_SECS);
    let dur = Duration::from_secs(secs);
    let mut buf = vec![0u8; 64 * 1024];
    match h[0] {
        b'D' => {
            let start = Instant::now();
            let send = async {
                while start.elapsed() < dur {
                    c.write_all(&buf).await?;
                }
                c.shutdown().await
            };
            timeout(dur + Duration::from_secs(10), send).await.map_err(|_| std::io::Error::other("send stalled"))?
        }
        b'U' => {
            // The clock starts with the first byte, so the overlay round trip does not count.
            let n = timeout(Duration::from_secs(10), c.read(&mut buf)).await.map_err(|_| std::io::Error::other("no data"))??;
            if n == 0 {
                return Ok(());
            }
            let first = Instant::now();
            let mut total = n as u64;
            loop {
                match timeout_at(first + dur, c.read(&mut buf)).await {
                    Ok(Ok(0)) | Err(_) => break,
                    Ok(Ok(n)) => total += n as u64,
                    Ok(Err(e)) => return Err(e),
                }
            }
            let ms = first.elapsed().as_millis() as u64;
            let mut rep = [0u8; 16];
            rep[..8].copy_from_slice(&total.to_be_bytes());
            rep[8..].copy_from_slice(&ms.to_be_bytes());
            timeout(Duration::from_secs(10), c.write_all(&rep)).await.map_err(|_| std::io::Error::other("report stalled"))??;
            // Let the client read the report before we close (unread data would turn into a RST).
            let _ = timeout(Duration::from_secs(5), async {
                while let Ok(n) = c.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                }
            })
            .await;
            Ok(())
        }
        m => Err(std::io::Error::other(format!("bad mode {m}"))),
    }
}

// ------------------------------------------------------------------------------------------
// tun: receive the VpnService fd and run tun2proxy
// ------------------------------------------------------------------------------------------

/// Receive one fd over a connected unix stream (SCM_RIGHTS).
#[cfg(unix)]
fn recv_fd(sock: RawFd) -> std::io::Result<RawFd> {
    unsafe {
        let mut data = [0u8; 16];
        let mut iov = libc::iovec { iov_base: data.as_mut_ptr() as *mut _, iov_len: data.len() };
        let space = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize;
        let mut cbuf = vec![0u8; space * 4];
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr() as *mut _;
        msg.msg_controllen = cbuf.len() as _;
        loop {
            let n = libc::recvmsg(sock, &mut msg, 0);
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "control socket closed"));
            }
            let mut cm = libc::CMSG_FIRSTHDR(&msg);
            while !cm.is_null() {
                if (*cm).cmsg_level == libc::SOL_SOCKET && (*cm).cmsg_type == libc::SCM_RIGHTS {
                    let fd = std::ptr::read_unaligned(libc::CMSG_DATA(cm) as *const RawFd);
                    return Ok(fd);
                }
                cm = libc::CMSG_NXTHDR(&msg, cm);
            }
            // Data without an fd: keep waiting.
        }
    }
}

unsafe extern "C" fn traffic_cb(st: *const tun2proxy::TrafficStatus, _ctx: *mut std::ffi::c_void) {
    if let Some(st) = unsafe { st.as_ref() } {
        out(&format!("STAT tun tx={} rx={}", st.tx, st.rx));
    }
}

/// tun2proxy options shared by both platforms; `dev` selects the device.
fn tun2proxy_args(o: &Opts, socks: SocketAddr, dev: &[String]) -> Result<tun2proxy::Args, String> {
    let mut cli: Vec<String> = vec!["tun2proxy".into()];
    cli.extend(dev.iter().cloned());
    cli.extend([
        "--proxy".into(),
        format!("socks5://{socks}"),
        "--dns".into(),
        o.dns.clone(),
        "--dns-addr".into(),
        o.dns_addr.clone(),
        "--mtu".into(),
        o.mtu.to_string(),
        "--max-sessions".into(),
        "2000".into(),
        "--verbosity".into(),
        o.verbosity.clone(),
    ]);
    if o.ipv6 {
        cli.push("--ipv6-enabled".into());
    }
    if let Some(gw) = o.udpgw {
        cli.push("--udpgw-server".into());
        cli.push(gw.to_string());
    }
    <tun2proxy::Args as clap::Parser>::try_parse_from(&cli).map_err(|e| format!("tun2proxy args: {e}"))
}

/// What tun2proxy talks to: the exit's SOCKS, or, with `--ygg-socks`, the router in front of
/// it (Yggdrasil and ALFIS to the node, see router.rs).
fn proxy_addr(rt: &tokio::runtime::Runtime, o: &Opts) -> Result<SocketAddr, String> {
    let Some(ygg) = o.ygg_socks else { return o.socks.ok_or("tun: --socks required".to_string()) };
    let exit = if o.no_exit { None } else { Some(o.socks.ok_or("tun: --socks required (or --no-exit)")?) };
    let res = if o.alfis.is_empty() { router::RESOLVERS.iter().filter_map(|a| a.parse().ok()).collect() } else { o.alfis.clone() };
    let r = Arc::new(router::Router::new(exit, ygg, res));
    let a = rt.block_on(r.start()).map_err(|e| format!("router: {e}"))?;
    out(&format!("ROUTER {a} yggdrasil={ygg} exit={}", exit.map(|e| e.to_string()).unwrap_or("direct".into())));
    Ok(a)
}

#[cfg(windows)]
fn tun_main(rt: &tokio::runtime::Runtime, o: Opts) -> Result<(), String> {
    let socks = proxy_addr(rt, &o)?;
    let name = o.name.clone().unwrap_or_else(|| "yggproxy0".into());
    let args = tun2proxy_args(&o, socks, &["--tun".into(), name.clone()])?;
    unsafe { tun2proxy::tun2proxy_set_traffic_status_callback(2, Some(traffic_cb), std::ptr::null_mut()) };
    let token = CancellationToken::new();
    // The service closes our stdin to stop us (the adapter is removed on a clean exit).
    {
        let t = token.clone();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut b = [0u8; 64];
            let mut stdin = std::io::stdin();
            loop {
                match stdin.read(&mut b) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            t.cancel();
        });
    }
    {
        let t = token.clone();
        rt.spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            t.cancel();
        });
    }
    out(&format!("STATE tun running name={name}"));
    let r = rt.block_on(tun2proxy::general_run_async(args, o.mtu, false, token));
    out("STATE tun stopped");
    r.map(|_| ()).map_err(|e| format!("tun2proxy: {e}"))
}

#[cfg(unix)]
fn tun_main(rt: &tokio::runtime::Runtime, o: Opts) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixListener;

    let ctl = o.ctl.clone().ok_or("tun: --ctl required")?;
    let socks = proxy_addr(rt, &o)?;
    let _ = std::fs::remove_file(&ctl);
    let listener = UnixListener::bind(&ctl).map_err(|e| format!("bind {ctl}: {e}"))?;
    out(&format!("READY tun ctl={ctl}"));
    let (stream, _) = listener.accept().map_err(|e| format!("accept ctl: {e}"))?;
    let _ = std::fs::remove_file(&ctl);
    let fd = recv_fd(stream.as_raw_fd()).map_err(|e| format!("recv fd: {e}"))?;
    out(&format!("STATE tun fd={fd}"));

    let args = tun2proxy_args(&o, socks, &["--tun-fd".into(), fd.to_string(), "--close-fd-on-drop".into(), "true".into()])?;

    unsafe { tun2proxy::tun2proxy_set_traffic_status_callback(2, Some(traffic_cb), std::ptr::null_mut()) };

    let token = CancellationToken::new();
    // The app closes the control connection to stop us.
    {
        let t = token.clone();
        let mut s = stream;
        std::thread::spawn(move || {
            use std::io::Read;
            let mut b = [0u8; 64];
            loop {
                match s.read(&mut b) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            t.cancel();
        });
    }
    {
        let t = token.clone();
        rt.spawn(async move {
            if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                sig.recv().await;
                t.cancel();
            }
        });
    }
    out("STATE tun running");
    let r = rt.block_on(tun2proxy::general_run_async(args, o.mtu, false, token));
    out("STATE tun stopped");
    r.map(|_| ()).map_err(|e| format!("tun2proxy: {e}"))
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    /// Password enrollment through the exit's own entry point: a right password binds the device,
    /// wrong ones are counted and, past the limit, even the right one is refused for a while.
    #[tokio::test]
    async fn password_through_the_gate() {
        let path = std::env::temp_dir().join(format!("ygghelper-gate-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pw = access::Access::update(&path, |a| a.set_password(7, access::now())).unwrap();
        let g = Arc::new(Gate::new(path.clone()));
        let (a, b) = ("200:1111::1".to_string(), "200:2222::2".to_string());
        // A device with a wrong password: refused, nothing recorded, the same guess is not counted twice.
        for _ in 0..3 {
            assert_eq!(g.check(a.clone(), "phone".into(), "Wrong-pw1".into(), false).await.0, access::Auth::BadKey);
        }
        assert!(!g.granted(&a));
        // Another device gets in with the right one; the key is bound to it, 7 days.
        let (r, exp) = g.check(b.clone(), "tablet".into(), pw.clone(), false).await;
        assert_eq!(r, access::Auth::Ok);
        assert!(exp > access::now() + 6 * 86400 && exp <= access::now() + 7 * 86400);
        assert!(g.granted(&b) && !g.granted(&a));
        let saved = access::Access::load(&path);
        assert_eq!((saved.keys.len(), saved.keys[0].addr.as_deref(), saved.password.as_ref().map(|p| p.used)), (1, Some(b.as_str()), Some(1)));
        // Guessing from one address: after PER_ADDR different wrong secrets the right one is refused too.
        for i in 0..access::Limiter::PER_ADDR {
            g.check(a.clone(), "phone".into(), format!("guess{i}"), false).await;
        }
        assert_eq!(g.check(a.clone(), "phone".into(), pw, false).await.0, access::Auth::BadKey);
        assert!(!g.granted(&a));
        // A device that already has access is not affected.
        assert_eq!(g.check(b, "tablet".into(), "whatever".into(), false).await.0, access::Auth::Ok);
        let _ = std::fs::remove_file(&path);
    }
}
