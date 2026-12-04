//! `yggproxy daemon`: runs as root (systemd) or as the Windows service. Keeps tcp_node, the exit
//! (ygghelper server) and the VPN in line with the config, and answers the control channel used
//! by the console commands and the GUI.
//!
//! VPN on Linux: TUN + `ygghelper tun` (fd passed over a unix socket) + policy routing by fwmark.
//! VPN on Windows: `ygghelper tun --name` creates a Wintun adapter; 0.0.0.0/1 + 128.0.0.0/1 (and
//! ::/1 + 8000::/1) go to it, while tcp_node binds its peer sockets to the default-route
//! interface (IP_UNICAST_IF), so they bypass the tunnel.

use crate::config::{self, Config};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use crate::platform::{self, command};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TCP_NODE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/tcp_node"));
const YGGHELPER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ygghelper"));
#[cfg(windows)]
const WINTUN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/wintun.dll"));
const PUBLIC_PEERS_URL: &str = "https://publicpeers.neilalexander.dev/publicnodes.json";
const PEERS_MAX_AGE: Duration = Duration::from_secs(6 * 3600);
const MAX_LOG: usize = 3000;

// ------------------------------------------------------------------------------------------
// Shared state

#[derive(Default)]
pub struct St {
    logs: VecDeque<(u64, String)>,
    log_seq: u64,
    node_running: bool,
    address: Option<String>,
    public_key: Option<String>,
    lan_status: Option<String>,
    server_rtt: Option<String>,
    last_swap: Option<String>,
    exit_active: bool,
    srv: [u64; 5], // active total denied tx rx
    clients: HashMap<String, (u64, u64, u64, Instant)>,
    vpn_active: bool,
    tun_tx: u64,
    tun_rx: u64,
    last_error: Option<String>,
    node_stats: Option<Value>,
    node_peers: Option<Value>,
    /// tcp_node /api/rtt: ping to saved and tracker servers, and to the root.
    node_rtt: Option<Value>,
    /// Exits from the trackers: (address, rtt the tracker measured).
    tracker_exits: Vec<(String, Option<u64>, bool)>,
    tracker_status: Option<String>,
    /// Client: access to the selected server (server, `ok`/`pending`/… or an error, when).
    access: Option<(String, String, Instant, u64)>,
    /// Client: the chosen server stopped answering — (that server, the one used meanwhile).
    failover: Option<(String, String)>,
    /// Client: our access requests — server → (status code, when it changed).
    requests: HashMap<String, (String, Instant)>,
    /// A newer release on GitHub (`{version, url, page, notes}`).
    update: Option<Value>,
}

type Shared = Arc<Mutex<St>>;

fn now_hms() -> String {
    platform::now_hms()
}

fn log(st: &Shared, tag: &str, msg: &str) {
    let line = format!("{} [{tag}] {msg}", now_hms());
    eprintln!("{line}");
    let mut s = st.lock().unwrap();
    s.log_seq += 1;
    let seq = s.log_seq;
    s.logs.push_back((seq, line));
    while s.logs.len() > MAX_LOG {
        s.logs.pop_front();
    }
}

fn error(st: &Shared, tag: &str, msg: &str) {
    st.lock().unwrap().last_error = Some(format!("[{tag}] {msg}"));
    log(st, tag, &format!("ОШИБКА: {msg}"));
}

// ------------------------------------------------------------------------------------------
// Managed processes (restart with backoff, output lines to a handler)

type LineFn = Arc<dyn Fn(&str) + Send + Sync>;

struct Proc {
    cmd: Vec<String>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Proc {
    fn start(st: &Shared, tag: &'static str, cmd: Vec<String>, on_line: LineFn) -> Proc {
        let stop = Arc::new(AtomicBool::new(false));
        let child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let (st2, cmd2, stop2, child2) = (st.clone(), cmd.clone(), stop.clone(), child.clone());
        std::thread::spawn(move || {
            let mut backoff = 1u64;
            while !stop2.load(Ordering::Relaxed) {
                let short: Vec<&str> = cmd2.iter().map(|a| a.rsplit(['/', '\\']).next().unwrap_or(a)).collect();
                // Windows: stdin stays open while the child runs; closing it is the stop request.
                let stdin = if cfg!(windows) { Stdio::piped() } else { Stdio::null() };
                match command(&cmd2[0]).args(&cmd2[1..]).stdin(stdin).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
                    Ok(mut c) => {
                        log(&st2, tag, &format!("запущен: {}", short.join(" ")));
                        let started = Instant::now();
                        let out = c.stdout.take();
                        let err = c.stderr.take();
                        *child2.lock().unwrap() = Some(c);
                        let f2 = on_line.clone();
                        let errt = err.map(|e| {
                            std::thread::spawn(move || {
                                for l in BufReader::new(e).lines().map_while(Result::ok) {
                                    f2(&l);
                                }
                            })
                        });
                        if let Some(o) = out {
                            for l in BufReader::new(o).lines().map_while(Result::ok) {
                                on_line(&l);
                            }
                        }
                        if let Some(t) = errt {
                            let _ = t.join();
                        }
                        let code = child2.lock().unwrap().take().and_then(|mut c| c.wait().ok()).map(|s| s.to_string()).unwrap_or_default();
                        if stop2.load(Ordering::Relaxed) {
                            break;
                        }
                        error(&st2, tag, &format!("процесс завершился ({code}), перезапуск через {backoff} с"));
                        if started.elapsed() > Duration::from_secs(60) {
                            backoff = 1;
                        }
                    }
                    Err(e) => error(&st2, tag, &format!("не запускается: {e}")),
                }
                for _ in 0..backoff * 10 {
                    if stop2.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                backoff = (backoff * 2).min(30);
            }
        });
        Proc { cmd, stop, child }
    }

    fn stop(&self, st: &Shared, tag: &str, why: &str) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(c) = self.child.lock().unwrap().as_mut() {
            platform::soft_stop(c);
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_secs(3) {
                if matches!(c.try_wait(), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
        log(st, tag, &format!("остановлен: {why}"));
    }
}

// ------------------------------------------------------------------------------------------
// Helpers

fn run(st: &Shared, args: &[&str]) -> bool {
    match command(args[0]).args(&args[1..]).stdout(Stdio::piped()).stderr(Stdio::piped()).output() {
        Ok(o) if o.status.success() => true,
        Ok(o) => {
            // netsh reports errors on stdout.
            let e = format!("{} {}", String::from_utf8_lossy(&o.stderr).trim(), String::from_utf8_lossy(&o.stdout).trim());
            log(st, "net", &format!("{}: {e}", args.join(" ")));
            false
        }
        Err(e) => {
            log(st, "net", &format!("{}: {e}", args[0]));
            false
        }
    }
}

fn quiet(args: &[&str]) {
    let _ = command(args[0]).args(&args[1..]).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

#[cfg(unix)]
fn have(cmd: &str) -> bool {
    Command::new("sh").args(["-c", &format!("command -v {cmd}")]).stdout(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

/// Write the embedded binaries to state/bin (only when they changed).
fn install_bins(dir: &Path) -> std::io::Result<(PathBuf, PathBuf)> {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin)?;
    let mut out = Vec::new();
    #[cfg(unix)]
    let files = [("tcp_node", TCP_NODE), ("ygghelper", YGGHELPER)];
    // wintun.dll next to ygghelper.exe, where the tun crate loads it from.
    #[cfg(windows)]
    let files = [("tcp_node.exe", TCP_NODE), ("ygghelper.exe", YGGHELPER), ("wintun.dll", WINTUN)];
    for (name, data) in files {
        let p = bin.join(name);
        if std::fs::read(&p).map(|d| d != data).unwrap_or(true) {
            let tmp = bin.join(format!("{name}.tmp"));
            std::fs::write(&tmp, data)?;
            platform::make_executable(&tmp)?;
            let _ = std::fs::remove_file(&p);
            std::fs::rename(&tmp, &p)?;
        }
        out.push(p);
    }
    Ok((out[0].clone(), out[1].clone()))
}

fn http_json(path: &str) -> Option<Value> {
    let mut s = TcpStream::connect_timeout(&([127, 0, 0, 1], config::API).into(), Duration::from_secs(1)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    s.write_all(format!("GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").as_bytes()).ok()?;
    let mut body = String::new();
    s.read_to_string(&mut body).ok()?;
    serde_json::from_str(body.split_once("\r\n\r\n")?.1).ok()
}

fn parse_kv(line: &str) -> HashMap<&str, u64> {
    line.split(' ').filter_map(|t| t.split_once('=')).map(|(k, v)| (k, v.parse().unwrap_or(0))).collect()
}

// ------------------------------------------------------------------------------------------
// Peers

fn refresh_public(st: &Shared, dir: &Path, force: bool) {
    let p = dir.join("public-peers.json");
    let stale = std::fs::metadata(&p).and_then(|m| m.modified()).map(|t| t.elapsed().unwrap_or_default() > PEERS_MAX_AGE).unwrap_or(true);
    if !force && !stale {
        return;
    }
    let tmp = dir.join("public-peers.json.tmp");
    let got = platform::download_text(PUBLIC_PEERS_URL).and_then(|t| {
        if t.trim_start().starts_with('{') && (t.contains("tls://") || t.contains("tcp://")) { Ok(t) } else { Err("это не список пиров".into()) }
    });
    match got.and_then(|t| std::fs::write(&tmp, t).and_then(|_| std::fs::rename(&tmp, &p)).map_err(|e| e.to_string())) {
        Ok(()) => log(st, "peers", "публичный список загружен"),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            error(st, "peers", &format!("не удалось скачать публичный список ({e}){}", if p.exists() { " — используется сохранённый" } else { "" }));
        }
    }
}

fn write_peer_file(dir: &Path, cfg: &Config) {
    let mut custom = serde_json::Map::new();
    for u in cfg.network.peers.iter().map(|s| s.trim()).filter(|s| !s.is_empty() && !s.starts_with('#')) {
        custom.insert(u.to_string(), json!({"up": true}));
    }
    let no_custom = custom.is_empty();
    let mut out = format!("{{\"custom\":{}", Value::Object(custom));
    if cfg.network.public_peers
        && let Ok(p) = std::fs::read_to_string(dir.join("public-peers.json")) {
            out.push_str(",\"public\":");
            out.push_str(&p);
        }
    // Peers checked by the trackers (works where the public list's site is blocked). They are
    // public peers too: with the public list off they are used only while no own peer is set.
    if (cfg.network.public_peers || no_custom)
        && let Ok(p) = std::fs::read_to_string(dir.join("tracker-peers.json")) {
        out.push_str(",\"tracker\":");
        out.push_str(&p);
    }
    out.push('}');
    platform::write_if_changed(&dir.join("peers.json"), &out);
}

/// Ping list of the node (re-read live): saved servers, the trackers' exits and the trackers.
fn write_monitors(st: &Shared, dir: &Path, cfg: &Config) {
    let mut all: Vec<String> = cfg.client.servers.clone();
    all.extend(cfg.client.server.split_whitespace().map(String::from).filter(|s| !s.is_empty()));
    all.extend(st.lock().unwrap().tracker_exits.iter().map(|e| e.0.clone()));
    // Trackers too: regular pings keep the route to them warm, so the list is fetched fast.
    if cfg.network.use_trackers {
        all.extend(crate::tracker_client::with_defaults(&cfg.network.trackers));
    }
    let mut seen = std::collections::HashSet::new();
    all.retain(|a| seen.insert(a.clone()));
    platform::write_if_changed(&dir.join("monitors.txt"), &all.join("\n"));
    // The trackers drive the peer search while no exit server is in use.
    let search = if cfg.network.use_trackers { crate::tracker_client::with_defaults(&cfg.network.trackers).join("\n") } else { String::new() };
    platform::write_if_changed(&dir.join("search.txt"), &search);
}

/// Ask the trackers for exits and more trackers (and, hourly, checked public peers).
fn refresh_trackers(st: Shared, dir: PathBuf, cfg: Arc<Mutex<Config>>, with_peers: bool) {
    let trackers: Vec<std::net::Ipv6Addr> = crate::tracker_client::with_defaults(&cfg.lock().unwrap().network.trackers).iter().filter_map(|t| config::parse_server(t)).collect();
    let mut exits: Vec<(String, Option<u64>, bool)> = Vec::new();
    let mut found: Vec<String> = Vec::new();
    let mut ok = 0;
    let mut peers_note = String::new();
    for t in &trackers {
        let Ok(v) = crate::tracker_client::fetch(*t, "/exits") else { continue };
        ok += 1;
        for e in v["exits"].as_array().into_iter().flatten() {
            if let Some(a) = e["address"].as_str().and_then(config::parse_server).map(|a| a.to_string())
                && !exits.iter().any(|x| x.0 == a) {
                    if let Some(c) = e["ckr"].as_bool() {
                        ckr_known(&a, c);
                    }
                    exits.push((a, e["rtt_ms"].as_u64(), e["public"].as_bool() == Some(true)));
                }
        }
        if let Ok(v) = crate::tracker_client::fetch(*t, "/trackers") {
            found.extend(v["trackers"].as_array().into_iter().flatten().filter_map(|e| e["address"].as_str().and_then(config::parse_server)).map(|a| a.to_string()));
        }
        if with_peers && peers_note.is_empty()
            && let Ok(v) = crate::tracker_client::fetch(*t, "/peers") {
                let n = v["peers"].as_array().map(|a| a.len()).unwrap_or(0);
                if n > 0 {
                    let _ = std::fs::write(dir.join("tracker-peers.json"), v.to_string());
                    peers_note = format!(", пиров {n}");
                }
            }
    }
    // New trackers join the list.
    let added = {
        let mut c = cfg.lock().unwrap();
        let new: Vec<String> = found.into_iter().filter(|a| !c.network.trackers.iter().any(|t| config::parse_server(t).map(|x| x.to_string()) == Some(a.clone()))).collect::<std::collections::HashSet<_>>().into_iter().collect();
        if !new.is_empty() {
            c.network.trackers.extend(new.iter().cloned());
            let _ = c.save();
        }
        new.len()
    };
    let msg = if ok == 0 {
        format!("{}: трекеры недоступны", now_hms())
    } else {
        format!("{}: серверов {} от {ok} трекер(ов){peers_note}{}", now_hms(), exits.len(), if added > 0 { format!(", новых трекеров {added}") } else { String::new() })
    };
    {
        let mut s = st.lock().unwrap();
        if ok > 0 {
            s.tracker_exits = exits;
        }
        s.tracker_status = Some(msg.clone());
    }
    log(&st, "trackers", &msg);
    let c = cfg.lock().unwrap().clone();
    write_monitors(&st, &dir, &c);
}

// ------------------------------------------------------------------------------------------
// VPN: TUN + routing + ygghelper tun

#[cfg(unix)]
struct Vpn {
    tun: std::fs::File,
    /// tun2proxy (the proxy VPN); none in the CKR mode, where the node reads the TUN itself.
    helper: Option<Proc>,
    ctl: Arc<Mutex<Option<UnixStream>>>,
    ipv6: bool,
    sig: String,
    /// Yggdrasil-only: no policy routing to undo.
    only: bool,
    /// Crypto-key routing: the TUN is handed to the node over its --ckr-ctl socket.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    ckr: bool,
    /// Our Yggdrasil address, once put on the TUN (CKR: the IPv6 source).
    #[cfg_attr(target_os = "android", allow(dead_code))]
    v6: Option<String>,
}

#[cfg(unix)]
fn open_tun(name: &str, packet_info: bool) -> std::io::Result<std::fs::File> {
    const TUNSETIFF: libc::c_ulong = 0x4004_54ca;
    #[repr(C)]
    struct IfReq {
        name: [u8; 16],
        flags: libc::c_short,
        _pad: [u8; 22],
    }
    let f = std::fs::OpenOptions::new().read(true).write(true).open("/dev/net/tun")?;
    // IFF_TUN with packet information: tun2proxy on Linux reads a 4-byte PI header (on Android
    // the VpnService fd has none, and tun2proxy knows it there).
    // CKR: the node reads plain packets (IFF_NO_PI).
    let flags = if packet_info { 0x0001 } else { 0x0001 | 0x1000 };
    let mut req = IfReq { name: [0; 16], flags, _pad: [0; 22] };
    req.name[..name.len()].copy_from_slice(name.as_bytes());
    use std::os::fd::AsRawFd;
    if unsafe { libc::ioctl(f.as_raw_fd(), TUNSETIFF as _, &mut req) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(f)
}

#[cfg(unix)]
/// Send `fd` over a unix socket connection (SCM_RIGHTS) with one data byte.
fn send_fd(sock: &UnixStream, fd: i32) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    unsafe {
        let mut data = [1u8];
        let mut iov = libc::iovec { iov_base: data.as_mut_ptr() as *mut _, iov_len: 1 };
        let space = libc::CMSG_SPACE(std::mem::size_of::<i32>() as u32) as usize;
        let mut cbuf = vec![0u8; space];
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr() as *mut _;
        msg.msg_controllen = space as _;
        let cm = libc::CMSG_FIRSTHDR(&msg);
        (*cm).cmsg_level = libc::SOL_SOCKET;
        (*cm).cmsg_type = libc::SCM_RIGHTS;
        (*cm).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<i32>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(cm) as *mut i32, fd);
        if libc::sendmsg(sock.as_raw_fd(), &msg, 0) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn routes(st: &Shared, add: bool, ipv6: bool) {
    let t = config::TABLE.to_string();
    let mark = format!("0x{:x}", config::FWMARK);
    let tun = config::TUN_NAME;
    for fam in ["-4", "-6"] {
        if fam == "-6" && !add {
            // fallthrough: delete both families
        }
        if add {
            // Main table without its default route (LAN, links) first; the node's marked peer
            // links use the main table fully; everything else takes the VPN default route.
            // The node's marked peer links: the main table, and never the tunnel — a peer the
            // main table cannot reach (say IPv6 without native IPv6) fails instead of looping
            // through the VPN that runs over it.
            run(st, &["ip", fam, "rule", "add", "fwmark", &mark, "lookup", "main", "priority", "8998"]);
            run(st, &["ip", fam, "rule", "add", "lookup", "main", "suppress_prefixlength", "0", "priority", "8999"]);
            run(st, &["ip", fam, "rule", "add", "fwmark", &mark, "unreachable", "priority", "9000"]);
            run(st, &["ip", fam, "rule", "add", "lookup", &t, "priority", "9001"]);
            if fam == "-4" || ipv6 {
                run(st, &["ip", fam, "route", "replace", "default", "dev", tun, "table", &t]);
            } else {
                // IPv6 off: block it instead of leaking past the tunnel; apps fall back to IPv4.
                run(st, &["ip", fam, "route", "replace", "unreachable", "default", "table", &t]);
            }
        } else {
            for p in ["8998", "8999", "9000", "9001"] {
                quiet(&["ip", fam, "rule", "del", "priority", p]);
            }
            quiet(&["ip", fam, "route", "flush", "table", &t]);
        }
    }
}

#[cfg(unix)]
fn vpn_up(st: &Shared, dir: &Path, helper_bin: &Path, cfg: &Config) -> Result<Vpn, String> {
    if cfg.client.ckr && !cfg.client.ygg_only {
        return vpn_up_ckr(st, cfg);
    }
    let tun = open_tun(config::TUN_NAME, true).map_err(|e| format!("TUN {}: {e}", config::TUN_NAME))?;
    let dev = config::TUN_NAME;
    let (ygg, only) = (cfg.client.ygg_sites || cfg.client.ygg_only, cfg.client.ygg_only);
    run(st, &["ip", "addr", "replace", "10.111.222.2/24", "dev", dev]);
    if cfg.client.ipv6 || ygg {
        run(st, &["ip", "-6", "addr", "replace", "fd59:7967:6772::2/64", "dev", dev]);
    }
    run(st, &["ip", "link", "set", dev, "mtu", "1500", "up"]);
    if only {
        // Only Yggdrasil into the tunnel: 200::/7 (a yggdrasil-go on this host keeps its own
        // route, ours has a higher metric) and tun2proxy's names for ALFIS sites.
        run(st, &["ip", "-6", "route", "replace", "200::/7", "dev", dev, "metric", "2000"]);
        run(st, &["ip", "route", "replace", "198.18.0.0/15", "dev", dev]);
    } else {
        routes(st, true, cfg.client.ipv6);
        if ygg && !cfg.client.ipv6 {
            // IPv6 to the internet is off, Yggdrasil still goes into the tunnel.
            run(st, &["ip", "-6", "route", "replace", "200::/7", "dev", dev, "table", &config::TABLE.to_string()]);
        }
    }
    if have("resolvectl") {
        run(st, &["resolvectl", "dns", dev, "10.111.222.53"]);
        if only {
            let zones: Vec<String> = ALFIS_ZONES.iter().map(|z| format!("~{z}")).collect();
            let mut a = vec!["resolvectl", "domain", dev];
            a.extend(zones.iter().map(String::as_str));
            run(st, &a);
            run(st, &["resolvectl", "default-route", dev, "no"]);
        } else {
            run(st, &["resolvectl", "domain", dev, "~."]);
            run(st, &["resolvectl", "default-route", dev, "yes"]);
        }
    } else {
        log(st, "vpn", "нет resolvectl (systemd-resolved): DNS идёт мимо VPN-DNS, но запросы всё равно через туннель");
    }

    // Next to the control socket (/run/yggproxy): unix socket paths must stay short.
    let _ = dir;
    let ctl_path = config::socket_path().with_file_name("yggproxy-tun.sock");
    let _ = std::fs::remove_file(&ctl_path);
    let mut cmd = vec![
        helper_bin.display().to_string(),
        "tun".into(),
        "--ctl".into(),
        ctl_path.display().to_string(),
        "--socks".into(),
        format!("127.0.0.1:{}", config::CLIENT_SOCKS),
    ];
    if cfg.client.udp && !cfg.client.ygg_only {
        cmd.push("--udpgw".into());
        cmd.push(format!("127.0.0.1:{}", config::UDPGW));
    }
    if cfg.client.ipv6 {
        cmd.push("--ipv6".into());
    }
    cmd.extend(ygg_args(cfg));
    cmd.extend(["--mtu".into(), "1500".into(), "-v".into(), "warn".into()]);
    let ctl: Arc<Mutex<Option<UnixStream>>> = Arc::new(Mutex::new(None));
    use std::os::fd::AsRawFd;
    let fd = tun.as_raw_fd();
    let (st2, ctl2, path2) = (st.clone(), ctl.clone(), ctl_path.clone());
    let helper = Proc::start(st, "tun", cmd, Arc::new(move |l: &str| {
        helper_line(&st2, "tun", l);
        if l.starts_with("READY tun") {
            match UnixStream::connect(&path2).and_then(|s| send_fd(&s, fd).map(|_| s)) {
                Ok(s) => *ctl2.lock().unwrap() = Some(s), // kept open: closing it stops the helper
                Err(e) => error(&st2, "tun", &format!("не удалось передать TUN: {e}")),
            }
        } else if l == "STATE tun running" {
            st2.lock().unwrap().vpn_active = true;
        }
    }));
    log(st, "vpn", &if only { format!("интерфейс {dev} поднят: только сайты Yggdrasil и ALFIS") } else {
        format!("интерфейс {dev} поднят, выход через {}{}", cfg.client.server, if ygg { ", сайты Yggdrasil и ALFIS — через свой узел" } else { "" })
    });
    Ok(Vpn { tun, helper: Some(helper), ctl, ipv6: cfg.client.ipv6, sig: vpn_sig(cfg), only, ckr: false, v6: None })
}

/// The CKR VPN: a TUN with our tunnel address and the VPN routes; the node reads it (handed
/// over by [`Daemon::ckr_tick`]) and carries every packet to the exit by its key.
#[cfg(unix)]
fn vpn_up_ckr(st: &Shared, cfg: &Config) -> Result<Vpn, String> {
    let c = &cfg.client;
    let addr: std::net::Ipv4Addr = c.ckr_address.trim().parse().map_err(|_| format!("CKR: неверный адрес туннеля «{}»", c.ckr_address))?;
    let tun = open_tun(config::TUN_NAME, false).map_err(|e| format!("TUN {}: {e}", config::TUN_NAME))?;
    let dev = config::TUN_NAME;
    run(st, &["ip", "addr", "replace", &format!("{addr}/32"), "dev", dev]);
    run(st, &["ip", "link", "set", dev, "mtu", "1500", "up"]);
    routes(st, true, c.ipv6);
    if c.ygg_sites && !c.ipv6 {
        run(st, &["ip", "-6", "route", "replace", "200::/7", "dev", dev, "table", &config::TABLE.to_string()]);
    }
    let dns: Vec<&str> = c.ckr_dns.iter().map(|d| d.trim()).filter(|d| d.parse::<std::net::IpAddr>().is_ok()).collect();
    if have("resolvectl") && !dns.is_empty() {
        let mut a = vec!["resolvectl", "dns", dev];
        a.extend(dns.iter().copied());
        run(st, &a);
        run(st, &["resolvectl", "domain", dev, "~."]);
        run(st, &["resolvectl", "default-route", dev, "yes"]);
    }
    log(st, "vpn", &format!("интерфейс {dev} поднят: туннель CKR (весь IP-трафик) через {}, адрес {addr}", c.server));
    Ok(Vpn { tun, helper: None, ctl: Arc::new(Mutex::new(None)), ipv6: c.ipv6, sig: vpn_sig(cfg), only: false, ckr: true, v6: None })
}

#[cfg(unix)]
fn vpn_down(st: &Shared, v: Vpn) {
    *v.ctl.lock().unwrap() = None;
    if let Some(h) = &v.helper {
        h.stop(st, "tun", "VPN выключен");
    }
    if !v.only {
        routes(st, false, v.ipv6);
    }
    if have("resolvectl") {
        quiet(&["resolvectl", "revert", config::TUN_NAME]);
    }
    drop(v.tun); // closes the TUN device
    let mut s = st.lock().unwrap();
    s.vpn_active = false;
}

#[cfg(windows)]
struct Vpn {
    helper: Proc,
    sig: String,
    only: bool,
}

/// Interface index of the adapter with this alias (0 while it does not exist).
#[cfg(windows)]
fn if_index(alias: &str) -> u32 {
    use windows_sys::Win32::NetworkManagement::IpHelper::{ConvertInterfaceAliasToLuid, ConvertInterfaceLuidToIndex};
    let w: Vec<u16> = alias.encode_utf16().chain(std::iter::once(0)).collect();
    let mut luid = unsafe { std::mem::zeroed() };
    let mut idx = 0u32;
    unsafe {
        if ConvertInterfaceAliasToLuid(w.as_ptr(), &mut luid) != 0 || ConvertInterfaceLuidToIndex(&luid, &mut idx) != 0 {
            return 0;
        }
    }
    idx
}

/// Routes and DNS for the Wintun adapter once it exists. They are bound to the adapter, so
/// Windows drops them by itself when ygghelper removes it.
#[cfg(windows)]
fn win_net_setup(st: &Shared, only: bool) {
    let dev = config::TUN_NAME;
    let t0 = Instant::now();
    let idx = loop {
        let i = if_index(dev);
        if i != 0 {
            break i;
        }
        if t0.elapsed() > Duration::from_secs(30) {
            error(st, "vpn", &format!("адаптер {dev} не появился (нужен wintun.dll и права администратора)"));
            return;
        }
        std::thread::sleep(Duration::from_millis(300));
    };
    let i = idx.to_string();
    if only {
        // Only Yggdrasil: 200::/7 into the tunnel, and the ALFIS zones' DNS to the adapter
        // (NRPT rules); the rest of the traffic and DNS stays as it is.
        quiet(&["netsh", "interface", "ipv6", "add", "route", "prefix=200::/7", &format!("interface={i}"), "metric=1", "store=active"]);
        let zones = ALFIS_ZONES.iter().map(|z| format!("'.{z}'")).collect::<Vec<_>>().join(",");
        run(st, &["powershell", "-NoProfile", "-Command", &format!(
            "Get-DnsClientNrptRule | Where-Object Comment -eq 'Ratatoskr' | Remove-DnsClientNrptRule -Force; Add-DnsClientNrptRule -Namespace {zones} -NameServers 10.0.0.1 -Comment 'Ratatoskr'")]);
        quiet(&["ipconfig", "/flushdns"]);
        st.lock().unwrap().vpn_active = true;
        log(st, "vpn", &format!("адаптер {dev} (#{idx}): только Yggdrasil (200::/7) и имена ALFIS"));
        return;
    }
    run(st, &["netsh", "interface", "ipv4", "set", "interface", &i, "metric=1"]);
    for p in ["0.0.0.0/1", "128.0.0.0/1"] {
        run(st, &["netsh", "interface", "ipv4", "add", "route", &format!("prefix={p}"), &format!("interface={i}"), "nexthop=10.0.0.1", "metric=1", "store=active"]);
    }
    // IPv6 too: with IPv6 off tun2proxy drops it (no leak past the tunnel; apps use IPv4).
    for p in ["::/1", "8000::/1"] {
        quiet(&["netsh", "interface", "ipv6", "add", "route", &format!("prefix={p}"), &format!("interface={i}"), "metric=1", "store=active"]);
    }
    // DNS to the adapter; tun2proxy sends it over TCP through the tunnel to 8.8.8.8.
    run(st, &["netsh", "interface", "ipv4", "set", "dnsservers", &format!("name={i}"), "source=static", "address=10.0.0.1", "register=none", "validate=no"]);
    quiet(&["ipconfig", "/flushdns"]);
    st.lock().unwrap().vpn_active = true;
    log(st, "vpn", &format!("адаптер {dev} (#{idx}): маршруты и DNS настроены"));
}

#[cfg(windows)]
fn vpn_up(st: &Shared, _dir: &Path, helper_bin: &Path, cfg: &Config) -> Result<Vpn, String> {
    if cfg.client.ckr {
        log(st, "vpn", "туннель CKR на Windows пока не поддерживается — VPN через прокси");
    }
    let mut cmd = vec![
        helper_bin.display().to_string(),
        "tun".into(),
        "--name".into(),
        config::TUN_NAME.into(),
        "--socks".into(),
        format!("127.0.0.1:{}", config::CLIENT_SOCKS),
        "--dns".into(),
        "over-tcp".into(),
        "--dns-addr".into(),
        "8.8.8.8".into(),
    ];
    let only = cfg.client.ygg_only;
    if cfg.client.udp && !only {
        cmd.push("--udpgw".into());
        cmd.push(format!("127.0.0.1:{}", config::UDPGW));
    }
    // DNS answers are real here (over TCP): IPv6 on keeps the AAAA of Yggdrasil sites.
    if cfg.client.ipv6 || cfg.client.ygg_sites || only {
        cmd.push("--ipv6".into());
    }
    cmd.extend(ygg_args(cfg));
    cmd.extend(["--mtu".into(), "1500".into(), "-v".into(), "warn".into()]);
    let st2 = st.clone();
    let helper = Proc::start(st, "tun", cmd, Arc::new(move |l: &str| {
        helper_line(&st2, "tun", l);
        if l.starts_with("STATE tun running") {
            let st3 = st2.clone();
            std::thread::spawn(move || win_net_setup(&st3, only));
        } else if l == "STATE tun stopped" {
            st2.lock().unwrap().vpn_active = false;
        }
    }));
    log(st, "vpn", &if only { "VPN включается: только сайты Yggdrasil и ALFIS".to_string() } else { format!("VPN включается, выход через {}", cfg.client.server) });
    Ok(Vpn { helper, sig: vpn_sig(cfg), only })
}

#[cfg(windows)]
fn vpn_down(st: &Shared, v: Vpn) {
    v.helper.stop(st, "tun", "VPN выключен");
    if v.only {
        quiet(&["powershell", "-NoProfile", "-Command", "Get-DnsClientNrptRule | Where-Object Comment -eq 'Ratatoskr' | Remove-DnsClientNrptRule -Force"]);
    }
    quiet(&["ipconfig", "/flushdns"]);
    st.lock().unwrap().vpn_active = false;
}

fn vpn_sig(cfg: &Config) -> String {
    // The server is not part of it: the node switches servers by itself (connect.txt).
    let c = &cfg.client;
    format!("{}|{}|{}|{}|{}|{}|{}|{}", c.udp, c.ipv6, c.ygg_sites, c.ygg_only, c.alfis.join(","), c.ckr, c.ckr_address, c.ckr_dns.join(","))
}

/// ALFIS zones: on Linux and Windows only these names go to the tunnel's DNS in the
/// Yggdrasil-only mode (the rest of DNS stays as it is).
const ALFIS_ZONES: &[&str] = &["ygg", "anon", "btn", "conf", "index", "merch", "mirror", "mob", "screen", "srv"];

/// ygghelper tun options for Yggdrasil sites (router in front of tun2proxy, see router.rs).
fn ygg_args(cfg: &Config) -> Vec<String> {
    let c = &cfg.client;
    if !c.ygg_sites && !c.ygg_only {
        return Vec::new();
    }
    let mut a = vec!["--ygg-socks".to_string(), format!("127.0.0.1:{}", config::NODE_SOCKS)];
    let res: Vec<String> = c.alfis.iter().filter_map(|x| config::parse_server(x)).map(|x| x.to_string()).collect();
    if !res.is_empty() {
        a.extend(["--alfis".into(), res.join(",")]);
    }
    if c.ygg_only {
        a.push("--no-exit".into());
    }
    a
}

fn helper_line(st: &Shared, tag: &str, l: &str) {
    if let Some(rest) = l.strip_prefix("STAT ") {
        let kv = parse_kv(rest);
        let mut s = st.lock().unwrap();
        if rest.starts_with("tun") {
            s.tun_tx = kv.get("tx").copied().unwrap_or(s.tun_tx);
            s.tun_rx = kv.get("rx").copied().unwrap_or(s.tun_rx);
        } else if rest.starts_with("server") {
            s.srv = ["active", "total", "denied", "tx", "rx"].map(|k| kv.get(k).copied().unwrap_or(0));
        } else if let Some(c) = rest.strip_prefix("client ")
            && let Some(addr) = c.split(' ').next() {
                s.clients.insert(addr.to_string(), (kv["active"], kv["tx"], kv["rx"], Instant::now()));
            }
    } else if let Some(e) = l.strip_prefix("ERROR ") {
        error(st, tag, e);
    } else if let Some(a) = l.strip_prefix("ACCESS ") {
        let f: Vec<&str> = a.split(' ').collect();
        match f.as_slice() {
            ["bind", id, addr] => log(st, "access", &format!("ключ {id} привязан к устройству {addr}")),
            ["request", addr] => log(st, "access", &format!("запрос доступа от {addr} — одобрить: yggproxy access")),
            _ => log(st, "access", a),
        }
    } else if let Some(addr) = l.strip_prefix("CHAT ") {
        let who = client_name(addr.trim());
        log(st, "chat", &format!("сообщение от {who} — ответить: yggproxy chat"));
    } else if l.starts_with("ygghelper: ") {
        // stderr copy of an ERROR line
    } else {
        log(st, tag, l);
    }
}

fn node_line(st: &Shared, l: &str) {
    // CKR tunnel byte counters, once a second (same line as ygghelper's): not for the log.
    if l.starts_with("STAT tun") {
        return helper_line(st, "node", l);
    }
    {
        let mut s = st.lock().unwrap();
        let val = || l.split_once(':').map(|x| x.1.trim().to_string());
        if l.starts_with("device address:") {
            s.address = val();
        } else if l.starts_with("public key:") {
            s.public_key = val();
        } else if l.starts_with("server rtt:") {
            s.server_rtt = val().map(|v| v.split_once("] ").map(|x| x.1.to_string()).unwrap_or(v));
        } else if l.contains("заменён пир") || l.starts_with("замена ") {
            s.last_swap = Some(format!("{} {l}", now_hms()));
        } else if l.starts_with("lan upstream:")
            && let Some(v) = val().filter(|v| v.starts_with("joined") || v.starts_with("disabled")) {
                s.lan_status = Some(v);
            }
    }
    // The node prints its peer table every 10 s: keep those out of the log.
    if !(l.starts_with("peers:") || l.starts_with("  out ") || l.starts_with("  in ") || l.starts_with("  cand")) {
        log(st, "node", l);
    }
}

// ------------------------------------------------------------------------------------------
// Peer journal

fn peer_journal(st: Shared, dir: PathBuf, cfg: Arc<Mutex<Config>>) {
    use crate::peerstats::{prefer_list, Journal};
    let path = dir.join("peer-journal.json");
    let mut j = Journal::load(&path);
    let mut ticks = 0u64;
    let mut last_prefer = String::new();
    while !platform::stopping() {
        std::thread::sleep(Duration::from_secs(10));
        let (peers, rtt, running) = {
            let s = st.lock().unwrap();
            (s.node_peers.clone(), s.node_rtt.clone(), s.node_running)
        };
        let Some(peers) = peers.filter(|_| running) else { continue };
        // Ping to the server we are connected to (the target the node pings for the VPN).
        let server = rtt.as_ref().and_then(|r| {
            r["servers"].as_array()?.iter().find(|e| e["connected"].as_bool() == Some(true))?["avg_ms"].as_f64()
        });
        j.tick(&peers, server);
        ticks += 1;
        // The journal goes to disk every 5 min (and on shutdown): less wear on flash storage.
        if ticks.is_multiple_of(30) {
            j.save(&path);
        }
        if ticks.is_multiple_of(6) {
            let tracker_peers: Option<Value> = std::fs::read_to_string(dir.join("tracker-peers.json")).ok().and_then(|t| serde_json::from_str(&t).ok());
            let own = cfg.lock().unwrap().network.peers.clone();
            let list = prefer_list(&own, &j, tracker_peers.as_ref(), 12).join("\n");
            if list != last_prefer {
                let _ = std::fs::write(dir.join("prefer.txt"), &list);
                let n = list.lines().count();
                if last_prefer.is_empty() || ticks.is_multiple_of(360) {
                    log(&st, "peers", &format!("приоритет пиров обновлён: {n} (свои лучшие и рейтинг трекеров)"));
                }
                last_prefer = list;
            }
        }
        // Anonymous summary to one tracker every 30 min.
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        if t.saturating_sub(j.last_report) >= 1800 {
            let rep = j.report();
            let n = rep["peers"].as_array().map(|a| a.len()).unwrap_or(0);
            if n > 0 && cfg.lock().unwrap().network.use_trackers {
                j.last_report = t;
                let trackers = crate::tracker_client::with_defaults(&cfg.lock().unwrap().network.trackers);
                for tr in trackers.iter().filter_map(|t| config::parse_server(t)) {
                    if crate::tracker_client::post(tr, "/report", &rep).is_ok() {
                        log(&st, "peers", &format!("статистика {n} пиров отправлена трекеру {tr}"));
                        break;
                    }
                }
            }
        }
    }
    j.save(&path);
}

// ------------------------------------------------------------------------------------------
// Reconcile

struct Daemon {
    st: Shared,
    dir: PathBuf,
    node_bin: PathBuf,
    helper_bin: PathBuf,
    node: Option<Proc>,
    /// Peer settings the running node was started with (public list on, own peers).
    peer_choice: (bool, Vec<String>),
    exit: Option<Proc>,
    vpn: Option<Vpn>,
    /// CKR exit firewall set up: (IPv6, LAN allowed).
    ckr_fw: Option<(bool, bool)>,
}

/// Outbound peers for the node: an exit keeps at least [`EXIT_MIN_TARGET`], so one peer
/// closing does not cut it (and every client reaching it through the network) off.
fn exit_target(cfg: &Config) -> u32 {
    let t = cfg.network.target.clamp(1, 32);
    if cfg.server.enabled { t.max(EXIT_MIN_TARGET) } else { t }
}
const EXIT_MIN_TARGET: u32 = 3;

impl Daemon {
    fn node_args(&self, cfg: &Config, client: bool) -> Vec<String> {
        let n = &cfg.network;
        let d = &self.dir;
        let mut a: Vec<String> = vec![
            self.node_bin.display().to_string(),
            "--key".into(),
            d.join("ygg.key").display().to_string(),
            "--peers".into(),
            d.join("peers.json").display().to_string(),
            "--no-public".into(),
            "--target".into(),
            exit_target(cfg).to_string(),
            "--swap-interval".into(),
            n.swap_interval.clamp(5, 3600).to_string(),
            "--swap-settle".into(),
            n.swap_settle.clamp(10, 3600).to_string(),
            "--api".into(),
            format!("127.0.0.1:{}", config::API),
            "--html-port".into(),
            config::HTML_PORT.to_string(),
            "--socks".into(),
            format!("127.0.0.1:{}", config::NODE_SOCKS),
            "--monitor-file".into(),
            d.join("monitors.txt").display().to_string(),
        ];
        // Peering: clients (and anyone) may connect to us as a Yggdrasil peer on this port.
        if n.listen > 0 {
            a.extend(["--listen".into(), n.listen.to_string()]);
        }
        // The exit's own peer: our only peer while it is reachable (written by write_server_peers).
        a.extend(["--server-peers-file".into(), d.join("server-peers.txt").display().to_string()]);
        // The user's own peers: never replaced by public ones in the peer search.
        for u in n.peers.iter().map(|s| s.trim()).filter(|s| !s.is_empty() && !s.starts_with('#')) {
            a.extend(["--keep-peer".into(), u.to_string()]);
        }
        if n.lan_discovery {
            a.push("--lan-upstream".into());
            if n.lan_target > 0 {
                a.extend(["--lan-target".into(), n.lan_target.to_string()]);
            }
        }
        // The client's server comes from connect.txt (re-read live): switching servers or turning
        // the VPN on and off keeps the node with its peers and paths. The fwmark (Windows: peer
        // sockets on the default-route interface) is always on, so the VPN needs no restart either.
        let _ = client;
        a.extend([
            "--connect-file".into(),
            format!("{}:{}", config::CLIENT_SOCKS, d.join("connect.txt").display()),
            // Peers ranked by how well they carried our traffic (and by the trackers' reports).
            "--prefer-file".into(),
            d.join("prefer.txt").display().to_string(),
            "--rtt-limit".into(),
            n.rtt_limit.clamp(10, 5000).to_string(),
            "--fwmark".into(),
            format!("0x{:x}", config::FWMARK),
        ]);
        // Without a server, peers are picked by the ping to the trackers (not the root); the node
        // skips that when it takes peers (--listen), see tcp_node.
        a.extend(["--search-file".into(), d.join("search.txt").display().to_string()]);
        if cfg.server.enabled {
            let p = config::PORT.to_string();
            a.extend([
                "--forward".into(),
                format!("{p}:{}", config::EXIT_SOCKS),
                "--open".into(),
                p.clone(),
                "--proxy-protocol".into(),
                p,
            ]);
            if ckr_exit_wanted(cfg) {
                a.extend([
                    "--ckr-tun".into(),
                    CKR_EXIT_TUN.into(),
                    "--ckr-allow-file".into(),
                    d.join("ckr-allow.txt").display().to_string(),
                ]);
                // No IPv6 for clients: their IPv6 gets an immediate ICMPv6 error instead of
                // vanishing (apps that try IPv6 first then fall back to IPv4 at once).
                if !cfg.server.ckr_ipv6 {
                    a.push("--ckr-no-ipv6".into());
                }
            }
        }
        // The CKR VPN hands its TUN over this socket whenever it comes up (no node restart).
        #[cfg(all(unix, not(target_os = "android")))]
        a.extend(["--ckr-ctl".into(), ckr_ctl_path().display().to_string()]);
        a.extend(n.extra_args.split_whitespace().map(String::from));
        a
    }

    /// The node's server-peers.txt: the exit's own peers while the VPN uses that exit.
    fn write_server_peers(&self, cfg: &Config) {
        let with_exit = config::parse_server(&cfg.client.server).is_some() && !cfg.client.ygg_only;
        let peers = if cfg.client.enabled && with_exit {
            let fallback = self.st.lock().unwrap().failover.clone().filter(|f| f.0 == cfg.client.server.trim()).map(|f| f.1);
            server_peers(cfg, &fallback.unwrap_or_else(|| cfg.client.server.trim().to_string()))
        } else {
            Vec::new()
        };
        platform::write_if_changed(&self.dir.join("server-peers.txt"), &peers.join("\n"));
    }

    fn reconcile(&mut self, cfg: &Config) {
        let with_exit = config::parse_server(&cfg.client.server).is_some() && !cfg.client.ygg_only;
        let client = cfg.client.enabled && (with_exit || cfg.client.ygg_only);
        if cfg.client.enabled && !client {
            error(&self.st, "vpn", "не задан адрес сервера выхода");
        }
        let any = client || cfg.server.enabled || cfg.network.keep_node;

        write_monitors(&self.st, &self.dir, cfg);
        // A fallback while the chosen server does not answer (see failover_watch).
        let fallback = self.st.lock().unwrap().failover.clone().filter(|f| f.0 == cfg.client.server.trim()).map(|f| f.1);
        let active = fallback.unwrap_or_else(|| cfg.client.server.trim().to_string());
        let line = if client && with_exit { format!("[{active}]:{}", config::PORT) } else { String::new() };
        if platform::write_if_changed(&self.dir.join("connect.txt"), &line)
            && client && with_exit {
                log(&self.st, "vpn", &format!("сервер выхода: {} (узел не перезапускается)", cfg.client.server));
                self.st.lock().unwrap().server_rtt = None;
            }
        self.write_server_peers(cfg);

        // 1. Node.
        if any {
            refresh_public(&self.st, &self.dir, false);
            write_peer_file(&self.dir, cfg);
            let cmd = self.node_args(cfg, client);
            // The node reads its peer file only at start: a changed peer choice needs a restart.
            let peers = (cfg.network.public_peers, cfg.network.peers.clone());
            if self.node.as_ref().map(|p| &p.cmd) != Some(&cmd) || (self.node.is_some() && self.peer_choice != peers) {
                self.peer_choice = peers;
                if let Some(p) = self.node.take() {
                    p.stop(&self.st, "node", "новые параметры узла");
                }
                let st = self.st.clone();
                self.st.lock().unwrap().node_running = true;
                self.node = Some(Proc::start(&self.st, "node", cmd, Arc::new(move |l: &str| node_line(&st, l))));
            }
        } else if let Some(p) = self.node.take() {
            p.stop(&self.st, "node", "клиент и сервер выключены, узел в фоне отключён");
            let mut s = self.st.lock().unwrap();
            s.node_running = false;
            s.node_stats = None;
            s.node_peers = None;
        }

        // CKR exit: forwarding, NAT and the guard rules (the interface itself: ckr_tick).
        let want = ckr_exit_wanted(cfg).then_some((cfg.server.ckr_ipv6, cfg.server.allow_lan));
        if want != self.ckr_fw {
            if let Some((v6, _)) = self.ckr_fw.take() {
                ckr_firewall(&self.st, &self.dir, false, v6, false);
            }
            if let Some((v6, lan)) = want {
                ckr_firewall(&self.st, &self.dir, true, v6, lan);
                self.ckr_fw = want;
            }
        }

        // 2. Exit.
        if cfg.server.enabled {
            let limits = self.dir.join("limits.txt");
            platform::write_if_changed(&limits, &cfg.server.limits.file_text()); // re-read live by the exit
            let mut cmd = vec![
                self.helper_bin.display().to_string(),
                "server".into(),
                "--socks".into(),
                format!("127.0.0.1:{}", config::EXIT_SOCKS),
                "--udpgw".into(),
                format!("127.0.0.1:{}", config::UDPGW),
                "--speedtest".into(),
                format!("127.0.0.1:{}", config::SPEEDTEST),
                "--proxy-protocol".into(),
                "--limits".into(),
                limits.display().to_string(),
                // Closed by default: only devices with a key (or everyone, when made public).
                "--access".into(),
                config::access_path().display().to_string(),
                "-v".into(),
                "warn".into(),
            ];
            if cfg.server.allow_lan {
                cmd.push("--allow-lan".into());
            }
            if ckr_exit_wanted(cfg) {
                // Clients learn from the access check that this exit has CKR too.
                cmd.push("--ckr".into());
            }
            // ... and where it takes peers: they then peer with it directly.
            for u in peer_uris(cfg) {
                cmd.extend(["--peer".into(), u]);
            }
            if !cfg.server.name.trim().is_empty() {
                cmd.extend(["--server-name".into(), cfg.server.name.trim().to_string()]);
            }
            if client {
                // Exit traffic must not loop into our own VPN.
                cmd.extend(["--fwmark".into(), format!("0x{:x}", config::FWMARK)]);
            }
            if self.exit.as_ref().map(|p| &p.cmd) != Some(&cmd) {
                if let Some(p) = self.exit.take() {
                    p.stop(&self.st, "exit", "новые параметры сервера");
                }
                let st = self.st.clone();
                self.exit = Some(Proc::start(&self.st, "exit", cmd, Arc::new(move |l: &str| {
                    helper_line(&st, "exit", l);
                    if l.starts_with("READY") {
                        st.lock().unwrap().exit_active = true;
                    }
                })));
            }
        } else if let Some(p) = self.exit.take() {
            p.stop(&self.st, "exit", "сервер выключен");
            let mut s = self.st.lock().unwrap();
            s.exit_active = false;
            s.clients.clear();
        }

        // 3. VPN (CKR or the proxy: by the setting and what the server in use offers).
        let cfg = &self.vpn_cfg(cfg);
        if client {
            if self.vpn.as_ref().map(|v| v.sig.as_str()) != Some(vpn_sig(cfg).as_str()) {
                if let Some(v) = self.vpn.take() {
                    vpn_down(&self.st, v);
                }
                match vpn_up(&self.st, &self.dir, &self.helper_bin, cfg) {
                    Ok(v) => self.vpn = Some(v),
                    Err(e) => error(&self.st, "vpn", &e),
                }
            }
        } else if let Some(v) = self.vpn.take() {
            vpn_down(&self.st, v);
        }
    }

    fn stop_all(&mut self) {
        if let Some(v) = self.vpn.take() {
            vpn_down(&self.st, v);
        }
        if let Some((v6, _)) = self.ckr_fw.take() {
            ckr_firewall(&self.st, &self.dir, false, v6, false);
        }
        if let Some(p) = self.exit.take() {
            p.stop(&self.st, "exit", "служба завершается");
        }
        if let Some(p) = self.node.take() {
            p.stop(&self.st, "node", "служба завершается");
        }
    }
}

// ------------------------------------------------------------------------------------------
// Crypto-key routing (CKR), Linux: an IP tunnel next to the proxy, Yggdrasil-ng compatible.
// Exit: the node's TUN `ygg-ckr` (clients get 10.77.x.y / fd77:7967:6772::x there), forwarding
// and NAT, guard rules (no LAN, no host services), and who may use it from access.json.
// Client: our TUN handed to the node, which carries every packet to the exit by its key.

const CKR_EXIT_TUN: &str = "ygg-ckr";

/// Exits known to offer CKR (from our access checks and the trackers' lists): address → yes/no.
static CKR_SERVERS: std::sync::LazyLock<Mutex<HashMap<String, bool>>> = std::sync::LazyLock::new(Default::default);

/// The exits' own peers, as they told us in the access check (kept across restarts).
/// Names the servers told us in their access answers (address → name).
static SERVER_NAMES: std::sync::LazyLock<Mutex<HashMap<String, String>>> = std::sync::LazyLock::new(Default::default);

/// A server's name, if it told us one.
pub fn server_name(addr: &str) -> Option<String> {
    let a = config::parse_server(addr)?.to_string();
    SERVER_NAMES.lock().unwrap().get(&a).cloned().filter(|n| !n.is_empty())
}

static SERVER_PEERS: std::sync::LazyLock<Mutex<HashMap<String, Vec<String>>>> = std::sync::LazyLock::new(|| {
    Mutex::new(std::fs::read_to_string(server_peers_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
});

fn server_peers_path() -> PathBuf {
    config::state_dir().join("server-peers.json")
}

fn server_peers_known(server: &str, peers: Vec<String>) {
    let Some(a) = config::parse_server(server) else { return };
    let mut m = SERVER_PEERS.lock().unwrap();
    let changed = if peers.is_empty() { m.remove(&a.to_string()).is_some() } else { m.insert(a.to_string(), peers.clone()).as_ref() != Some(&peers) };
    if changed {
        let _ = std::fs::write(server_peers_path(), serde_json::to_string(&*m).unwrap_or_default());
    }
}

/// The exit's own peers: what it told us, else what its link said.
fn server_peers(cfg: &Config, server: &str) -> Vec<String> {
    let Some(a) = config::parse_server(server).map(|a| a.to_string()) else { return Vec::new() };
    if let Some(p) = SERVER_PEERS.lock().unwrap().get(&a) {
        return p.clone();
    }
    cfg.client.server_peers.iter().find(|(k, _)| config::parse_server(k).map(|x| x.to_string()) == Some(a.clone())).map(|(_, v)| v.clone()).unwrap_or_default()
}

fn ckr_known(server: &str, ckr: bool) {
    if let Some(a) = config::parse_server(server) {
        CKR_SERVERS.lock().unwrap().insert(a.to_string(), ckr);
    }
}

/// Does this exit offer CKR? None: not known yet.
fn ckr_offered(server: &str) -> Option<bool> {
    config::parse_server(server).and_then(|a| CKR_SERVERS.lock().unwrap().get(&a.to_string()).copied())
}

/// The VPN goes through CKR: forced on, or automatic and the exit offers it (Linux only; the
/// Yggdrasil-only mode has no exit).
fn ckr_effective(cfg: &Config, server: &str) -> bool {
    let c = &cfg.client;
    cfg!(all(unix, not(target_os = "android"))) && !c.ygg_only && (c.ckr || (c.ckr_auto && ckr_offered(server) == Some(true)))
}
const CKR_CHAIN: &str = "RATATOSKR-CKR";
const CKR_POOL4: &str = "10.77.0.0/16";
const CKR_POOL6: &str = "fd77:7967:6772::/64";
const CKR_NO_LAN4: &[&str] = &["0.0.0.0/8", "10.0.0.0/8", "100.64.0.0/10", "127.0.0.0/8", "169.254.0.0/16", "172.16.0.0/12", "192.168.0.0/16", "224.0.0.0/3"];
const CKR_NO_LAN6: &[&str] = &["::1/128", "fc00::/7", "fe80::/10", "ff00::/8", "200::/7"];

// ------------------------------------------------------------------------------------------
// Peering: our node as a peer for clients (tcp_node --listen)

/// Where clients can reach our peer port: the addresses set by the owner, else this machine's
/// own (LAN IPv4 and global IPv6; virtual interfaces left out).
fn peer_uris(cfg: &Config) -> Vec<String> {
    let port = cfg.network.listen;
    if port == 0 {
        return Vec::new();
    }
    let fmt = |h: &str| if h.contains(':') && !h.starts_with('[') { format!("tcp://[{h}]:{port}") } else { format!("tcp://{h}:{port}") };
    let set: Vec<String> = cfg.network.peer_host.split(',').map(str::trim).filter(|h| !h.is_empty()).map(fmt).collect();
    if !set.is_empty() {
        return set;
    }
    local_addrs().iter().map(|a| fmt(&a.to_string())).collect()
}

#[cfg(unix)]
fn local_addrs() -> Vec<std::net::IpAddr> {
    use std::net::IpAddr;
    let mut out = Vec::new();
    unsafe {
        let mut ifs: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifs) != 0 {
            return out;
        }
        let mut p = ifs;
        while !p.is_null() {
            let i = &*p;
            p = i.ifa_next;
            if i.ifa_addr.is_null() || i.ifa_flags & libc::IFF_UP as u32 == 0 || i.ifa_flags & libc::IFF_LOOPBACK as u32 != 0 {
                continue;
            }
            let name = std::ffi::CStr::from_ptr(i.ifa_name).to_string_lossy();
            if ["yggproxy", "ygg", "tun", "docker", "veth", "br-", "virbr", "wg", "lo"].iter().any(|x| name.starts_with(x)) {
                continue;
            }
            let ip = match (*i.ifa_addr).sa_family as i32 {
                libc::AF_INET => IpAddr::from((*(i.ifa_addr as *const libc::sockaddr_in)).sin_addr.s_addr.to_ne_bytes()),
                libc::AF_INET6 => IpAddr::from((*(i.ifa_addr as *const libc::sockaddr_in6)).sin6_addr.s6_addr),
                _ => continue,
            };
            let keep = match ip {
                IpAddr::V4(v) => !v.is_link_local() && !v.is_unspecified(),
                // Global unicast only (2000::/3): not Yggdrasil's 200::/7, not link-local or ULA.
                IpAddr::V6(v) => v.octets()[0] & 0xe0 == 0x20,
            };
            if keep && !out.contains(&ip) {
                out.push(ip);
            }
        }
        libc::freeifaddrs(ifs);
    }
    out
}

#[cfg(not(unix))]
fn local_addrs() -> Vec<std::net::IpAddr> {
    Vec::new() // Windows: the owner sets peer_host
}

fn ckr_exit_wanted(cfg: &Config) -> bool {
    cfg!(target_os = "linux") && cfg.server.enabled && cfg.server.ckr
}

#[cfg_attr(not(all(unix, not(target_os = "android"))), allow(dead_code))]
fn ckr_ctl_path() -> PathBuf {
    config::socket_path().with_file_name("yggproxy-ckr.sock")
}

/// Who may use the CKR exit: `*` when the server is public, else the addresses of devices
/// with a valid key (the same rule as the proxy's).
fn ckr_allow_text() -> String {
    let a = crate::access::Access::load(&config::access_path());
    if a.public {
        return "*\n".into();
    }
    let t = crate::access::now();
    let mut v: Vec<&str> = a.keys.iter().filter(|k| k.expires > t).filter_map(|k| k.addr.as_deref()).collect();
    v.sort();
    v.dedup();
    v.iter().map(|x| format!("{x}\n")).collect()
}

/// Forwarding, NAT and guard rules of the CKR exit (`up` = false removes them). The previous
/// forwarding setting is kept in the state directory and restored.
fn ckr_firewall(st: &Shared, dir: &Path, up: bool, ipv6: bool, allow_lan: bool) {
    if !cfg!(target_os = "linux") {
        return;
    }
    let tun = CKR_EXIT_TUN;
    let fams: Vec<(&str, &str, &[&str], &str)> = if ipv6 {
        vec![("iptables", CKR_POOL4, CKR_NO_LAN4, "net.ipv4.ip_forward"), ("ip6tables", CKR_POOL6, CKR_NO_LAN6, "net.ipv6.conf.all.forwarding")]
    } else {
        vec![("iptables", CKR_POOL4, CKR_NO_LAN4, "net.ipv4.ip_forward")]
    };
    let ok = |a: &[&str]| command(a[0]).args(&a[1..]).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
    for (ipt, pool, no_lan, sysctl) in fams {
        #[cfg(unix)]
        if !have(ipt) {
            error(st, "ckr", &format!("нет {ipt}: выход CKR не настроен"));
            continue;
        }
        let saved = dir.join(format!("ckr-{sysctl}.prev"));
        let proc_path = format!("/proc/sys/{}", sysctl.replace('.', "/"));
        let rules: Vec<Vec<&str>> = vec![
            vec!["-t", "nat", "POSTROUTING", "-s", pool, "!", "-d", pool, "-j", "MASQUERADE"],
            vec!["-t", "filter", "FORWARD", "-i", tun, "-j", CKR_CHAIN],
            vec!["-t", "filter", "FORWARD", "-o", tun, "-m", "conntrack", "--ctstate", "RELATED,ESTABLISHED", "-j", "ACCEPT"],
            vec!["-t", "filter", "INPUT", "-i", tun, "-j", "DROP"],
        ];
        // "-t T CHAIN rest" -> [ipt, "-t", T, op, CHAIN, rest...]
        let cmd = |op: &str, r: &[&str]| -> Vec<String> {
            let mut v = vec![ipt.to_string(), r[0].into(), r[1].into(), op.into(), r[2].into()];
            if op == "-I" {
                v.push("1".into());
            }
            v.extend(r[3..].iter().map(|x| x.to_string()));
            v
        };
        if up {
            quiet(&[ipt, "-N", CKR_CHAIN]);
            quiet(&[ipt, "-F", CKR_CHAIN]);
            if !allow_lan {
                for n in no_lan {
                    run(st, &[ipt, "-A", CKR_CHAIN, "-d", n, "-j", "DROP"]);
                }
            }
            run(st, &[ipt, "-A", CKR_CHAIN, "-j", "ACCEPT"]);
            for r in &rules {
                let check = cmd("-C", r);
                let check: Vec<&str> = check.iter().map(String::as_str).collect();
                if !ok(&check) {
                    let add = cmd(if r[1] == "nat" { "-A" } else { "-I" }, r);
                    let add: Vec<&str> = add.iter().map(String::as_str).collect();
                    run(st, &add);
                }
            }
            if !saved.exists() {
                let _ = std::fs::write(&saved, std::fs::read_to_string(&proc_path).unwrap_or_else(|_| "0".into()));
            }
            if sysctl.starts_with("net.ipv6") {
                // IPv6 forwarding would make Linux ignore router advertisements (and lose the
                // IPv6 default route): keep accepting them where they were accepted.
                if let Ok(rd) = std::fs::read_dir("/proc/sys/net/ipv6/conf") {
                    for e in rd.flatten() {
                        let p = e.path().join("accept_ra");
                        if std::fs::read_to_string(&p).map(|v| v.trim() == "1").unwrap_or(false) {
                            let _ = std::fs::write(&p, "2");
                        }
                    }
                }
            }
            let _ = std::fs::write(&proc_path, "1");
        } else {
            for r in &rules {
                let del = cmd("-D", r);
                let del: Vec<&str> = del.iter().map(String::as_str).collect();
                while ok(&del) {}
            }
            quiet(&[ipt, "-F", CKR_CHAIN]);
            quiet(&[ipt, "-X", CKR_CHAIN]);
            if let Ok(prev) = std::fs::read_to_string(&saved) {
                let _ = std::fs::write(&proc_path, prev.trim());
                let _ = std::fs::remove_file(&saved);
            }
        }
    }
    log(st, "ckr", if up { "выход CKR: пересылка и NAT включены (10.77.0.0/16)" } else { "выход CKR: пересылка и NAT убраны" });
}

impl Daemon {
    /// The config the VPN is built from: `client.ckr` = whether it goes through CKR now (forced,
    /// or automatic with an exit that offers it — the fallback one while failover is on).
    fn vpn_cfg(&self, cfg: &Config) -> Config {
        let active = self.st.lock().unwrap().failover.clone().filter(|f| f.0 == cfg.client.server.trim()).map(|f| f.1)
            .unwrap_or_else(|| cfg.client.server.trim().to_string());
        let mut c = cfg.clone();
        c.client.ckr = ckr_effective(cfg, &active);
        c
    }

    /// The server in use changed its CKR offer (or we learned it): rebuild the VPN.
    fn vpn_mode_changed(&self, cfg: &Config) -> bool {
        self.vpn.as_ref().is_some_and(|v| v.sig != vpn_sig(&self.vpn_cfg(cfg)))
    }

    /// Every 2 s: the CKR exit's interface and allow list; the CKR VPN's TUN handed to the
    /// node (again after a node restart) and our Yggdrasil address put on it.
    fn ckr_tick(&mut self, cfg: &Config) {
        if ckr_exit_wanted(cfg) && self.node.is_some() {
            platform::write_if_changed(&self.dir.join("ckr-allow.txt"), &ckr_allow_text());
            let flags = std::fs::read_to_string(format!("/sys/class/net/{CKR_EXIT_TUN}/flags")).ok();
            if let Some(f) = flags {
                let up = u32::from_str_radix(f.trim().trim_start_matches("0x"), 16).map(|v| v & 1 == 1).unwrap_or(false);
                if !up {
                    run(&self.st, &["ip", "addr", "replace", "10.77.0.1/16", "dev", CKR_EXIT_TUN]);
                    if cfg.server.ckr_ipv6 {
                        run(&self.st, &["ip", "-6", "addr", "replace", "fd77:7967:6772::1/64", "dev", CKR_EXIT_TUN, "nodad"]);
                    }
                    run(&self.st, &["ip", "link", "set", CKR_EXIT_TUN, "mtu", "1500", "up"]);
                    log(&self.st, "ckr", &format!("интерфейс {CKR_EXIT_TUN} поднят"));
                }
            }
        }
        #[cfg(all(unix, not(target_os = "android")))]
        if let Some(v) = self.vpn.as_mut().filter(|v| v.ckr) {
            use std::io::Read;
            use std::os::fd::AsRawFd;
            let mut ctl = v.ctl.lock().unwrap();
            let gone = match ctl.as_mut() {
                None => true,
                Some(s) => {
                    let mut b = [0u8; 16];
                    match s.read(&mut b) {
                        Ok(0) => true,
                        Ok(_) => false,
                        Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
                    }
                }
            };
            if gone {
                let was = ctl.take().is_some();
                match UnixStream::connect(ckr_ctl_path()).and_then(|s| send_fd(&s, v.tun.as_raw_fd()).and_then(|_| s.set_nonblocking(true)).map(|_| s)) {
                    Ok(s) => {
                        *ctl = Some(s);
                        self.st.lock().unwrap().vpn_active = true;
                        log(&self.st, "vpn", "туннель CKR передан узлу");
                    }
                    Err(e) => {
                        self.st.lock().unwrap().vpn_active = false;
                        if was {
                            error(&self.st, "vpn", &format!("узел отпустил туннель CKR, передаю снова: {e}"));
                        }
                    }
                }
            }
            drop(ctl);
            // Traffic: what the node wrote into the TUN came from the exit (↓).
            let stat = |n: &str| std::fs::read_to_string(format!("/sys/class/net/{}/statistics/{n}", config::TUN_NAME)).ok().and_then(|v| v.trim().parse::<u64>().ok());
            if let (Some(rx), Some(tx)) = (stat("rx_bytes"), stat("tx_bytes")) {
                let mut s = self.st.lock().unwrap();
                s.tun_rx = rx;
                s.tun_tx = tx;
            }
            let addr = self.st.lock().unwrap().address.clone();
            if let Some(a) = addr.filter(|a| v.v6.as_deref() != Some(a.as_str())) {
                if run(&self.st, &["ip", "-6", "addr", "replace", &format!("{a}/128"), "dev", config::TUN_NAME, "nodad"]) {
                    v.v6 = Some(a);
                }
            }
        }
    }
}

// ------------------------------------------------------------------------------------------
// Access to a closed exit

fn access_summary() -> Value {
    let a = crate::access::Access::load(&config::access_path());
    let t = crate::access::now();
    json!({"public": a.public, "keys": a.keys.len(), "active": a.keys.iter().filter(|k| k.addr.is_some() && k.expires > t).count(),
           "requests": a.requests.len(), "password": a.password.is_some()})
}

/// A client's name for the owner: its key's name and device, or its request's device name.
fn client_name(addr: &str) -> String {
    let a = crate::access::Access::load(&config::access_path());
    if let Some(k) = a.keys.iter().find(|k| k.addr.as_deref() == Some(addr)) {
        let dev = k.device.as_str();
        return match (k.name.is_empty() || k.name == dev, dev.is_empty()) {
            (true, true) => addr.to_string(),
            (true, false) => format!("{dev} ({addr})"),
            (false, true) => format!("{} ({addr})", k.name),
            (false, false) => format!("{} — {dev} ({addr})", k.name),
        };
    }
    if let Some(r) = a.requests.iter().find(|r| r.addr == addr) {
        return format!("{} ({addr}, ждёт доступа)", r.name);
    }
    addr.to_string()
}

/// `{"cmd":"chat","op":…}`, the owner's side: list (conversations, `seen` ms), history (`addr`,
/// `since`), send (`addr`, `text`).
fn chat_cmd(req: &Value, st: &Shared) -> Value {
    use crate::chat;
    let path = config::access_path();
    let addr = crate::access::norm_addr(req["addr"].as_str().unwrap_or(""));
    match req["op"].as_str().unwrap_or("list") {
        "list" => {
            let v: Vec<Value> = chat::conversations(&path, req["seen"].as_u64().unwrap_or(0))
                .into_iter()
                .map(|(a, last, new)| json!({"addr": a, "name": client_name(&a), "last": last, "new": new}))
                .collect();
            json!({"chats": v, "now": chat::now_ms()})
        }
        "history" => match addr {
            Some(a) => json!({"lines": chat::conversation(&path, &a, req["since"].as_u64().unwrap_or(0), 500), "name": client_name(&a)}),
            None => json!({"error": "нужен адрес Yggdrasil"}),
        },
        "send" => {
            let Some(a) = addr else { return json!({"error": "нужен адрес Yggdrasil"}) };
            let Some(text) = chat::clean(req["text"].as_str().unwrap_or("")) else { return json!({"error": "сообщение пустое или длиннее 1000 байт"}) };
            match chat::append(&chat::out_path(&path), &a, &text) {
                Ok(t) => {
                    log(st, "chat", &format!("ответ для {a}"));
                    json!({"t": t})
                }
                Err(e) => json!({"error": e.to_string()}),
            }
        }
        other => json!({"error": format!("неизвестная операция {other:?}")}),
    }
}

/// `{"cmd":"access","op":…}`: list (default), new, approve, renew, unbind, revoke, deny, public,
/// password (`on`: true = a new password for keys of `days` days, false = off).
fn access_cmd(req: &Value, st: &Shared, cfg: &Config) -> Value {
    use crate::access::{self, Access};
    let path = config::access_path();
    let t = access::now();
    let s = |k: &str| req[k].as_str().unwrap_or("").to_string();
    let days = req["days"].as_u64().unwrap_or(30).clamp(1, access::MAX_DAYS as u64) as u32;
    let addr = access::norm_addr(&s("addr"));
    let op = req["op"].as_str().unwrap_or("list");
    let r: Result<(), String> = match op {
        "list" => Ok(()),
        "new" => Access::update(&path, |a| { a.create(&s("name"), days, None, t); }).map_err(|e| e.to_string()),
        "approve" => match &addr {
            Some(ad) => Access::update(&path, |a| { a.create(&s("name"), days, Some(ad), t); }).map_err(|e| e.to_string()),
            None => Err("нужен адрес Yggdrasil".into()),
        },
        "renew" => Access::update(&path, |a| a.renew(&s("id"), Some(days), t).is_some()).map_err(|e| e.to_string())
            .and_then(|ok| if ok { Ok(()) } else { Err("нет такого ключа".into()) }),
        "unbind" => Access::update(&path, |a| a.unbind(&s("id")).is_some()).map_err(|e| e.to_string())
            .and_then(|ok| if ok { Ok(()) } else { Err("нет такого ключа".into()) }),
        "revoke" => Access::update(&path, |a| a.revoke(&s("id"))).map(|_| ()).map_err(|e| e.to_string()),
        "deny" => match &addr {
            Some(ad) => Access::update(&path, |a| a.deny(ad, t)).map(|_| ()).map_err(|e| e.to_string()),
            None => Err("нужен адрес Yggdrasil".into()),
        },
        "forget" => match &addr {
            Some(ad) => Access::update(&path, |a| a.forget_denied(ad)).map(|_| ()).map_err(|e| e.to_string()),
            None => Err("нужен адрес Yggdrasil".into()),
        },
        "password" => if req["on"].as_bool().unwrap_or(false) {
            Access::update(&path, |a| { a.set_password(days, t); }).map_err(|e| e.to_string())
        } else {
            Access::update(&path, |a| { a.clear_password(); }).map_err(|e| e.to_string())
        },
        "public" => {
            let on = req["on"].as_bool().unwrap_or(false);
            Access::update(&path, |a| a.set_public(on, req["accept_risk"].as_bool().unwrap_or(false), t))
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|_| "сначала нужно принять риск публичного сервера".to_string()))
        }
        other => Err(format!("неизвестная операция {other:?}")),
    };
    if let Err(e) = r {
        return json!({"error": e});
    }
    let msg = match op {
        "new" => Some("создан новый ключ доступа".to_string()),
        "approve" => Some(format!("доступ для {} одобрен на {days} дн.", s("addr"))),
        "renew" => Some(format!("ключ {} продлён на {days} дн.", s("id"))),
        "unbind" => Some(format!("ключ {} отвязан от устройства", s("id"))),
        "revoke" => Some(format!("ключ {} удалён", s("id"))),
        "deny" => Some(format!("запрос {} отклонён — устройство узнает об этом", s("addr"))),
        "forget" => Some(format!("{} снова может запросить доступ", s("addr"))),
        "password" => Some(if req["on"].as_bool() == Some(true) { format!("пароль доступа включён (новое устройство получает ключ на {days} дн.)") } else { "пароль доступа выключен".into() }),
        "public" => Some(if req["on"].as_bool() == Some(true) { "сервер стал ПУБЛИЧНЫМ: риск принят".into() } else { "сервер снова закрыт".into() }),
        _ => None,
    };
    if let Some(m) = msg {
        log(st, "access", &m);
    }
    let a = Access::load(&path);
    let server = st.lock().unwrap().address.clone();
    let keys: Vec<Value> = a.keys.iter().map(|k| {
        let mut v = serde_json::to_value(k).unwrap();
        if let Some(srv) = &server {
            v["link"] = json!(config::with_peers(&access::link(srv, &k.key), &peer_uris(cfg)));
        }
        v["active"] = json!(k.expires > t);
        v
    }).collect();
    json!({"public": a.public, "public_accepted": a.public_accepted, "password": a.password, "keys": keys, "requests": a.requests, "denied": a.denied,
           "now": t, "server": server, "risk": access::PUBLIC_RISK_RU})
}

/// Client: ask a server about access through the node (`--socks`): our address with access →
/// ok; else the key (or, without one and with `record`, a request with `message` to the owner).
/// Also when the access ends (unix time; 0: public or unknown).
pub fn probe_access(server: &str, key: &str, device: &str, message: &str, record: bool) -> Result<(crate::access::Auth, u64), String> {
    let ip: std::net::Ipv6Addr = server.trim().parse().map_err(|_| "неверный адрес сервера")?;
    let mut s = TcpStream::connect_timeout(&([127, 0, 0, 1], config::NODE_SOCKS).into(), Duration::from_secs(2)).map_err(|e| format!("узел: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(40))).ok();
    let mut b = [0u8; 22];
    s.write_all(&[5, 1, 0]).map_err(|e| e.to_string())?;
    s.read_exact(&mut b[..2]).map_err(|e| e.to_string())?;
    let p = config::PORT.to_be_bytes();
    let mut req = vec![5, 1, 0, 4];
    req.extend_from_slice(&ip.octets());
    req.extend_from_slice(&p);
    s.write_all(&req).map_err(|e| e.to_string())?;
    s.read_exact(&mut b).map_err(|_| "сервер недоступен".to_string())?;
    if b[1] != 0 {
        return Err("сервер недоступен".into());
    }
    let user = if message.trim().is_empty() { device.to_string() } else { format!("{device}\x1f{}", message.trim()) };
    let (u, k) = (&user.as_bytes()[..user.len().min(255)], &key.as_bytes()[..key.len().min(255)]);
    // 0x80: our own method (status and the key's end); 2 for older servers.
    s.write_all(&[5, 3, 0x80, 2, 0]).map_err(|e| e.to_string())?;
    s.read_exact(&mut b[..2]).map_err(|_| "сервер не ответил".to_string())?;
    match b[1] {
        0 => Ok((crate::access::Auth::Ok, 0)),
        0x80 => {
            let mut m = vec![1, record as u8, u.len() as u8];
            m.extend_from_slice(u);
            m.push(k.len() as u8);
            m.extend_from_slice(k);
            s.write_all(&m).map_err(|e| e.to_string())?;
            let mut r = [0u8; 10];
            s.read_exact(&mut r).map_err(|_| "сервер не ответил".to_string())?;
            let a = crate::access::Auth::from_code(r[1]).ok_or_else(|| format!("неизвестный ответ {}", r[1]))?;
            // 0.1.17+: one more byte, what the exit offers (bit 0: CKR, bit 1: its peers follow
            // as [n, (len, URI) * n]); older ones close here.
            let mut f = [0u8; 1];
            s.set_read_timeout(Some(Duration::from_secs(3))).ok();
            let flags = if matches!(s.read(&mut f), Ok(1)) { f[0] } else { 0 };
            ckr_known(&ip.to_string(), flags & 1 == 1);
            let mut peers = Vec::new();
            if flags & 2 == 2 && s.read_exact(&mut f).is_ok() {
                for _ in 0..f[0].min(8) {
                    let mut l = [0u8; 1];
                    if s.read_exact(&mut l).is_err() {
                        break;
                    }
                    let mut u = vec![0u8; l[0] as usize];
                    if s.read_exact(&mut u).is_err() {
                        break;
                    }
                    peers.extend(String::from_utf8(u).ok().filter(|u| u.starts_with("tcp://") || u.starts_with("tls://")));
                }
            }
            server_peers_known(&ip.to_string(), peers);
            // 0.1.24+: the server's name (bit 2).
            if flags & 4 == 4 && s.read_exact(&mut f).is_ok() {
                let mut n = vec![0u8; f[0] as usize];
                if s.read_exact(&mut n).is_ok() {
                    let n = String::from_utf8_lossy(&n).chars().filter(|c| !c.is_control()).collect::<String>();
                    SERVER_NAMES.lock().unwrap().insert(ip.to_string(), n.trim().to_string());
                }
            } else {
                SERVER_NAMES.lock().unwrap().remove(&ip.to_string());
            }
            Ok((a, u64::from_be_bytes(r[2..10].try_into().unwrap())))
        }
        2 => {
            if key.is_empty() && !record {
                return Ok((crate::access::Auth::Closed, 0));
            }
            let mut m = vec![1, u.len() as u8];
            m.extend_from_slice(u);
            m.push(k.len() as u8);
            m.extend_from_slice(k);
            s.write_all(&m).map_err(|e| e.to_string())?;
            s.read_exact(&mut b[..2]).map_err(|_| "сервер не ответил".to_string())?;
            crate::access::Auth::from_code(b[1]).map(|a| (a, 0)).ok_or_else(|| format!("неизвестный ответ {}", b[1]))
        }
        _ => Err("сервер не принимает ключи (старая версия?)".into()),
    }
}

pub fn access_text(code: &str) -> &'static str {
    match code {
        "ok" => "доступ есть",
        "pending" => "нет доступа — запрос отправлен владельцу сервера, ждите одобрения",
        "bad_key" => "неверный ключ доступа",
        "expired" => "срок ключа истёк — попросите владельца продлить",
        "other_device" => "этот ключ уже привязан к другому устройству",
        "closed" => "сервер закрыт: нужен ключ или запрос доступа",
        "denied" => "владелец сервера отклонил запрос доступа",
        _ => "",
    }
}

/// Client: check access to the selected server — every 20 s until it is granted, then every 5 min.
fn access_watch(st: Shared, cfg: Arc<Mutex<Config>>) {
    let mut last: Option<(String, String, Instant)> = None;
    let mut last_requests = Instant::now();
    while !platform::stopping() {
        std::thread::sleep(Duration::from_secs(2));
        // Our pending requests, every minute (a check, nothing new is recorded): the owner's
        // decision is shown and logged; decided ones stay listed for a day.
        if last_requests.elapsed() >= Duration::from_secs(60) && st.lock().unwrap().node_running {
            last_requests = Instant::now();
            let pending: Vec<String> = {
                let mut s = st.lock().unwrap();
                s.requests.retain(|_, (c, t)| c == "pending" || t.elapsed() < Duration::from_secs(86400));
                s.requests.iter().filter(|(_, (c, _))| c == "pending").map(|(k, _)| k.clone()).collect()
            };
            for srv in pending {
                let Ok((a, _)) = probe_access(&srv, "", &config::device_name(), "", false) else { continue };
                let code = a.name().to_string();
                if code == "pending" {
                    continue;
                }
                match a {
                    crate::access::Auth::Ok => log(&st, "access", &format!("{srv}: владелец одобрил запрос — доступ есть")),
                    _ => error(&st, "access", &format!("{srv}: {}", access_text(&code))),
                }
                st.lock().unwrap().requests.insert(srv, (code, Instant::now()));
            }
        }
        let c = cfg.lock().unwrap().client.clone();
        let server = c.server.trim().to_string();
        if !c.enabled || c.ygg_only || config::parse_server(&server).is_none() || !st.lock().unwrap().node_running {
            last = None;
            continue;
        }
        let key = c.keys.get(&server).cloned().unwrap_or_default();
        let sig = format!("{server} {key}");
        let wait = match &last {
            Some((s, code, t)) if *s == sig => {
                // Automatic CKR: every minute, so a server that drops CKR is noticed soon.
                if code == "ok" { Duration::from_secs(if c.ckr_auto && !c.ckr { 60 } else { 300 }) } else { Duration::from_secs(20) }
                    .saturating_sub(t.elapsed())
            }
            _ => Duration::ZERO,
        };
        if !wait.is_zero() {
            continue;
        }
        let (code, exp) = match probe_access(&server, &key, &config::device_name(), "", true) {
            Ok((a, exp)) => (a.name().to_string(), exp),
            Err(e) => (format!("error: {e}"), 0),
        };
        if last.as_ref().map(|l| (&l.0, &l.1)) != Some((&sig, &code)) {
            let text = access_text(&code);
            if !text.is_empty() {
                if code == "ok" { log(&st, "access", &format!("{server}: {text}")) } else { error(&st, "access", &format!("{server}: {text}")) }
            }
        }
        st.lock().unwrap().access = Some((server, code.clone(), Instant::now(), exp));
        last = Some((sig, code, Instant::now()));
    }
}

// ------------------------------------------------------------------------------------------
// Failover: the chosen server stops answering

/// SOCKS greeting through the client tunnel (local port → node → exit) within `secs`: the
/// exit answers and lets us in.
fn exit_answers(secs: u64) -> bool {
    let Ok(mut s) = TcpStream::connect_timeout(&([127, 0, 0, 1], config::CLIENT_SOCKS).into(), Duration::from_secs(2)) else { return false };
    let _ = s.set_read_timeout(Some(Duration::from_secs(secs)));
    let mut b = [0u8; 2];
    s.write_all(&[5, 1, 0]).is_ok() && s.read_exact(&mut b).is_ok() && b == [5, 0]
}

/// CKR: the exit answers our node's pings (a Yggdrasil-ng exit has no proxy to ask).
fn ckr_answers(st: &Shared, server: &str) -> bool {
    let Some(want) = config::parse_server(server) else { return false };
    let rtt = st.lock().unwrap().node_rtt.clone();
    rtt.as_ref().and_then(|r| r["servers"].as_array().cloned()).into_iter().flatten().any(|e| {
        e["address"].as_str().and_then(config::parse_server) == Some(want) && e["age_ms"].as_u64().is_some_and(|a| a < 12_000)
    })
}

fn set_connect(dir: &Path, server: &str) {
    platform::write_if_changed(&dir.join("connect.txt"), &format!("[{server}]:{}", config::PORT));
}

/// Another server we may use now (our key or public): the lowest ping among those answering.
fn pick_fallback(st: &Shared, cfg: &Config, skip: &[&str]) -> Option<String> {
    let (rtt, exits) = {
        let s = st.lock().unwrap();
        (s.node_rtt.clone(), s.tracker_exits.iter().map(|e| e.0.clone()).collect::<Vec<_>>())
    };
    let ping: HashMap<String, u64> = rtt.as_ref().and_then(|r| r["servers"].as_array().cloned()).into_iter().flatten()
        .filter_map(|e| Some((config::parse_server(e["address"].as_str()?)?.to_string(), e["rtt_ms"].as_u64()?)))
        .collect();
    let mut cands: Vec<String> = cfg.client.servers.iter().chain(exits.iter())
        .filter_map(|a| config::parse_server(a)).map(|a| a.to_string())
        .filter(|a| !skip.contains(&a.as_str()) && ping.contains_key(a))
        .collect();
    cands.sort();
    cands.dedup();
    // Exits with CKR first when CKR is wanted, then by ping.
    let want_ckr = cfg.client.ckr || cfg.client.ckr_auto;
    cands.sort_by_key(|a| (want_ckr && ckr_offered(a) != Some(true), ping[a]));
    let dev = config::device_name();
    // The best few at once (each check may wait on the network); the lowest ping that lets us in.
    let found: Vec<(String, bool)> = std::thread::scope(|sc| {
        let hs: Vec<_> = cands.iter().take(6).map(|a| {
            let key = cfg.client.keys.get(a).cloned().unwrap_or_default();
            let dev = dev.clone();
            sc.spawn(move || (a.clone(), matches!(probe_access(a, &key, &dev, "", false), Ok((crate::access::Auth::Ok, _)))))
        }).collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    found.into_iter().find(|f| f.1).map(|f| f.0)
}

/// If the server in use does not answer for 10 s, switch to another one we may use; meanwhile
/// check the chosen server in the background (its key and whether it answers) and go back to it
/// as soon as it does.
fn failover_watch(st: Shared, cfg: Arc<Mutex<Config>>, dir: PathBuf) {
    let mut grace_until = Instant::now();
    let mut last_primary_check = Instant::now();
    let mut warned = false;
    while !platform::stopping() {
        std::thread::sleep(Duration::from_secs(5));
        let c = cfg.lock().unwrap().clone();
        let primary = c.client.server.trim().to_string();
        let on = c.client.enabled && !c.client.ygg_only && config::parse_server(&primary).is_some();
        // CKR: pings decide (the exit may be Yggdrasil-ng, without our proxy).
        let active_now = st.lock().unwrap().failover.clone().filter(|f| f.0 == primary).map(|f| f.1).unwrap_or_else(|| primary.clone());
        let ckr = ckr_effective(&c, &active_now);
        let (vpn, node) = { let s = st.lock().unwrap(); (s.vpn_active, s.node_running) };
        if !on || !node {
            st.lock().unwrap().failover = None;
            continue;
        }
        let fb = st.lock().unwrap().failover.clone().filter(|f| f.0 == primary);
        if fb.is_none() && st.lock().unwrap().failover.is_some() {
            st.lock().unwrap().failover = None; // the user chose another server
        }
        // Using a fallback: the chosen server again every 20 s (answers and still lets us in).
        if let Some((_, alt)) = &fb
            && last_primary_check.elapsed() >= Duration::from_secs(20) {
                last_primary_check = Instant::now();
                let key = c.client.keys.get(&primary).cloned().unwrap_or_default();
                let back = if ckr {
                    ckr_answers(&st, &primary)
                } else {
                    matches!(probe_access(&primary, &key, &config::device_name(), "", false), Ok((crate::access::Auth::Ok, _)))
                };
                if back {
                    log(&st, "vpn", &format!("{primary} снова отвечает — возвращаюсь на него с {alt}"));
                    st.lock().unwrap().failover = None;
                    set_connect(&dir, &primary);
                    grace_until = Instant::now() + Duration::from_secs(20);
                    continue;
                }
            }
        if !vpn || Instant::now() < grace_until {
            continue;
        }
        let active = fb.as_ref().map(|f| f.1.clone()).unwrap_or_else(|| primary.clone());
        if if ckr { ckr_answers(&st, &active) } else { exit_answers(10) } {
            warned = false;
            continue;
        }
        match pick_fallback(&st, &c, &[primary.as_str(), active.as_str()]) {
            Some(alt) => {
                error(&st, "vpn", &format!("{active} не отвечает больше 10 с — временно через {alt}; {primary} проверяется в фоне"));
                st.lock().unwrap().failover = Some((primary.clone(), alt.clone()));
                st.lock().unwrap().server_rtt = None;
                set_connect(&dir, &alt);
                grace_until = Instant::now() + Duration::from_secs(20);
                last_primary_check = Instant::now();
                warned = false;
            }
            None if !warned => {
                error(&st, "vpn", &format!("{active} не отвечает больше 10 с, а другого сервера с доступом нет — жду"));
                warned = true;
            }
            None => {}
        }
    }
}

// ------------------------------------------------------------------------------------------
// Control socket

enum Msg {
    Reconcile,
    RefreshPeers,
    RefreshTrackers,
}

fn status_json(st: &Shared, cfg: &Config) -> Value {
    let s = st.lock().unwrap();
    let clients: Vec<Value> = s
        .clients
        .iter()
        .filter(|(_, c)| c.3.elapsed() < Duration::from_secs(10))
        .map(|(a, c)| json!({"address": a, "active": c.0, "tx": c.1, "rx": c.2}))
        .collect();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "port": config::PORT,
        "node": {"running": s.node_running, "address": s.address, "public_key": s.public_key,
                 "lan": s.lan_status, "stats": s.node_stats, "peers": s.node_peers},
        "server": {"enabled": cfg.server.enabled, "active": s.exit_active,
                   "link": s.address.as_ref().map(|a| config::with_peers(&config::connect_link(a), &peer_uris(cfg))),
                   "listen": cfg.network.listen, "peer_uris": peer_uris(cfg),
                   "active_conns": s.srv[0], "total": s.srv[1], "denied": s.srv[2], "tx": s.srv[3], "rx": s.srv[4],
                   "clients": clients, "limits": cfg.server.limits, "ckr": ckr_exit_wanted(cfg), "ckr_ipv6": cfg.server.ckr_ipv6, "name": cfg.server.name,
                   "access": access_summary()},
        "client": {"enabled": cfg.client.enabled, "server": cfg.client.server, "server_name": server_name(&cfg.client.server), "active": s.vpn_active,
                   "rx": s.tun_rx, "tx": s.tun_tx, "server_rtt": s.server_rtt, "last_swap": s.last_swap,
                   "servers": cfg.client.servers, "ygg_sites": cfg.client.ygg_sites, "ygg_only": cfg.client.ygg_only,
                   "ckr": ckr_effective(cfg, &s.failover.as_ref().filter(|f| f.0 == cfg.client.server.trim()).map(|f| f.1.clone()).unwrap_or_else(|| cfg.client.server.trim().to_string())),
                   "ckr_mode": if cfg.client.ckr { "on" } else if cfg.client.ckr_auto { "auto" } else { "off" },
                   "ckr_address": cfg.client.ckr_address,
                   "ckr_servers": CKR_SERVERS.lock().unwrap().iter().filter(|(_, v)| **v).map(|(k, _)| k.clone()).collect::<Vec<_>>(),
                   "access": s.access.as_ref().filter(|a| a.0 == cfg.client.server.trim()).map(|a| a.1.clone()),
                   "access_expires": s.access.as_ref().filter(|a| a.0 == cfg.client.server.trim()).map(|a| a.3),
                   "failover": s.failover.as_ref().filter(|f| f.0 == cfg.client.server.trim()).map(|f| f.1.clone()),
                   "requests": s.requests.iter().map(|(srv, (c, _))| json!({"server": srv, "status": c, "text": access_text(c)})).collect::<Vec<_>>()},
        "rtt": s.node_rtt,
        "trackers": {"enabled": cfg.network.use_trackers, "list": cfg.network.trackers, "status": s.tracker_status,
                     "exits": s.tracker_exits.iter().map(|(a, r, p)| json!({"address": a, "tracker_rtt_ms": r, "public": p})).collect::<Vec<_>>()},
        "last_error": s.last_error,
        "update": s.update,
    })
}

fn handle_conn(conn: platform::Stream, st: Shared, cfg: Arc<Mutex<Config>>, tx: mpsc::Sender<Msg>) {
    let mut r = BufReader::new(match conn.try_clone() {
        Ok(c) => c,
        Err(_) => return,
    });
    let mut w = conn;
    let mut line = String::new();
    while r.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
        let req: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
        line.clear();
        let resp = match req["cmd"].as_str().unwrap_or("") {
            "status" => status_json(&st, &cfg.lock().unwrap()),
            "config" => serde_json::to_value(&*cfg.lock().unwrap()).unwrap(),
            "set" => match serde_json::from_value::<Config>(req["config"].clone()) {
                Ok(new) => {
                    if let Err(e) = new.save() {
                        json!({"error": format!("не удалось сохранить настройки: {e}")})
                    } else {
                        let old = std::mem::replace(&mut *cfg.lock().unwrap(), new.clone());
                        if old.server.limits != new.server.limits {
                            let _ = std::fs::write(config::state_dir().join("limits.txt"), new.server.limits.file_text());
                        }
                        let _ = tx.send(Msg::Reconcile);
                        json!({"ok": true})
                    }
                }
                Err(e) => json!({"error": format!("неверные настройки: {e}")}),
            },
            "logs" => {
                let since = req["since"].as_u64().unwrap_or(0);
                let s = st.lock().unwrap();
                let lines: Vec<&String> = s.logs.iter().filter(|(n, _)| *n > since).map(|(_, l)| l).collect();
                json!({"seq": s.log_seq, "lines": lines})
            }
            "clear_logs" => {
                st.lock().unwrap().logs.clear();
                json!({"ok": true})
            }
            "access" => access_cmd(&req, &st, &cfg.lock().unwrap().clone()),
            "chat" => chat_cmd(&req, &st),
            // Client: an access request with a message to a server's owner.
            "request_access" => {
                let server = req["server"].as_str().unwrap_or("").to_string();
                match probe_access(&server, "", &config::device_name(), req["message"].as_str().unwrap_or(""), true) {
                    Ok((a, exp)) => {
                        log(&st, "access", &format!("{server}: запрос доступа — {}", access_text(a.name())));
                        // Followed until the owner decides (see access_watch).
                        st.lock().unwrap().requests.insert(server.clone(), (a.name().to_string(), Instant::now()));
                        json!({"status": a.name(), "text": access_text(a.name()), "expires": exp})
                    }
                    Err(e) => json!({"error": e}),
                }
            }
            "refresh_trackers" => {
                let _ = tx.send(Msg::RefreshTrackers);
                json!({"ok": true})
            }
            "refresh_peers" => {
                let _ = tx.send(Msg::RefreshPeers);
                json!({"ok": true})
            }
            other => json!({"error": format!("неизвестная команда {other:?}")}),
        };
        if w.write_all(format!("{resp}\n").as_bytes()).is_err() {
            return;
        }
    }
}

pub fn main() -> Result<(), String> {
    if !platform::is_admin() {
        return Err(if cfg!(windows) {
            "служба должна работать от администратора (yggproxy install ставит её службой Windows)".into()
        } else {
            "служба должна работать от root (sudo yggproxy daemon или systemctl start yggproxy)".into()
        });
    }
    let dir = config::state_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let (node_bin, helper_bin) = install_bins(&dir).map_err(|e| format!("бинарники: {e}"))?;
    let st: Shared = Arc::new(Mutex::new(St::default()));
    let cfg = Arc::new(Mutex::new(Config::load()));
    log(&st, "service", &format!("yggproxy {} запущен, настройки {}", env!("CARGO_PKG_VERSION"), config::config_path().display()));

    platform::on_stop_signal();
    // Leftovers of a crash: stale rules would black-hole traffic.
    #[cfg(unix)]
    routes(&st, false, true);

    let (tx, rx) = mpsc::channel::<Msg>();
    let listener = platform::listen().map_err(|e| format!("{}: {e}", platform::ctl_name()))?;
    {
        let (st, cfg, tx) = (st.clone(), cfg.clone(), tx.clone());
        std::thread::spawn(move || {
            for c in listener.incoming().flatten() {
                let (st, cfg, tx) = (st.clone(), cfg.clone(), tx.clone());
                std::thread::spawn(move || handle_conn(c, st, cfg, tx));
            }
        });
    }

    // Node statistics every second on their own thread: the main loop may wait on a download
    // or a restart, and the window/console must not freeze with it.
    {
        let st = st.clone();
        std::thread::spawn(move || {
            while !platform::stopping() {
                let t0 = Instant::now();
                if st.lock().unwrap().node_running {
                    let (stats, peers, rtt) = (http_json("/api/stats"), http_json("/api/peers"), http_json("/api/rtt"));
                    let mut s = st.lock().unwrap();
                    s.node_stats = stats;
                    s.node_peers = peers;
                    s.node_rtt = rtt;
                }
                std::thread::sleep(Duration::from_millis(1000).saturating_sub(t0.elapsed()));
            }
        });
    }

    // Peer journal: every 10 s what each peer did; every minute the node's priority list; every
    // 30 min an anonymous summary to a tracker (no client address, no exit server).
    {
        let (st, dir, cfg) = (st.clone(), dir.clone(), cfg.clone());
        std::thread::spawn(move || peer_journal(st, dir, cfg));
    }

    // New versions on GitHub: a minute after the start, then every 12 h.
    {
        let st = st.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(60));
            while !platform::stopping() {
                if let Ok(u) = crate::update::available() {
                    if let Some(v) = &u {
                        let known = st.lock().unwrap().update.as_ref().map(|x| x["version"].clone());
                        if known.as_ref() != Some(&v["version"]) {
                            log(&st, "update", &format!("доступна версия {} — yggproxy update", v["version"].as_str().unwrap_or("?")));
                        }
                    }
                    st.lock().unwrap().update = u;
                }
                for _ in 0..(12 * 3600 / 5) {
                    if platform::stopping() { break; }
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
        });
    }

    // Client: another server while the chosen one does not answer.
    {
        let (st, cfg, dir) = (st.clone(), cfg.clone(), dir.clone());
        std::thread::spawn(move || failover_watch(st, cfg, dir));
    }

    // Client: access to a closed server (a key, or a request to its owner).
    {
        let (st, cfg) = (st.clone(), cfg.clone());
        std::thread::spawn(move || access_watch(st, cfg));
    }

    let mut d = Daemon { st: st.clone(), dir: dir.clone(), node_bin, helper_bin, node: None, peer_choice: (true, Vec::new()), exit: None, vpn: None, ckr_fw: None };
    let mut last_ckr = Instant::now();
    let snapshot = cfg.lock().unwrap().clone();
    d.reconcile(&snapshot);
    let mut last_peer_check = Instant::now();
    let mut last_tracker_peers: Option<Instant> = None;
    let mut last_trackers: Option<Instant> = None;
    let trackers_busy = Arc::new(AtomicBool::new(false));
    while !platform::stopping() {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(Msg::Reconcile) => {
                let c = cfg.lock().unwrap().clone();
                d.reconcile(&c);
            }
            Ok(Msg::RefreshPeers) => {
                refresh_public(&st, &dir, true);
                let c = cfg.lock().unwrap().clone();
                write_peer_file(&dir, &c);
                if let Some(p) = d.node.take() {
                    p.stop(&st, "node", "обновление списка пиров");
                }
                d.reconcile(&c);
            }
            Ok(Msg::RefreshTrackers) => last_trackers = None,
            Err(_) => {}
        }
        if last_ckr.elapsed() >= Duration::from_secs(2) {
            last_ckr = Instant::now();
            let c = cfg.lock().unwrap().clone();
            d.ckr_tick(&c);
            d.write_server_peers(&c);
            if d.vpn_mode_changed(&c) {
                log(&st, "vpn", "сервер предлагает другой режим (CKR или прокси) — перестраиваю VPN");
                d.reconcile(&c);
            }
        }
        // Trackers: exits and more trackers every 2 min, checked public peers hourly (fetched
        // directly through a yggdrasil-go TUN or through the node's --socks).
        let use_trackers = cfg.lock().unwrap().network.use_trackers;
        if use_trackers && d.node.is_some() && st.lock().unwrap().node_stats.is_some()
            && last_trackers.is_none_or(|t| t.elapsed() >= Duration::from_secs(120))
            && !trackers_busy.load(Ordering::Relaxed)
        {
            last_trackers = Some(Instant::now());
            let with_peers = last_tracker_peers.is_none_or(|t| t.elapsed() >= Duration::from_secs(3600));
            if with_peers {
                last_tracker_peers = Some(Instant::now());
            }
            trackers_busy.store(true, Ordering::Relaxed);
            let (st2, dir2, cfg2, busy) = (st.clone(), dir.clone(), cfg.clone(), trackers_busy.clone());
            std::thread::spawn(move || {
                refresh_trackers(st2, dir2, cfg2, with_peers);
                busy.store(false, Ordering::Relaxed);
            });
        }
        if last_peer_check.elapsed() >= Duration::from_secs(600) && d.node.is_some() {
            last_peer_check = Instant::now();
            refresh_public(&st, &dir, false);
        }
    }
    log(&st, "service", "получен сигнал остановки");
    d.stop_all();
    platform::unlisten();
    Ok(())
}

#[cfg(test)]
mod peer_file_tests {
    use super::*;

    fn written(public: bool, own: &[&str]) -> Value {
        let dir = std::env::temp_dir().join(format!("ygg-peers-{}-{public}-{}", std::process::id(), own.len()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("public-peers.json"), r#"{"x":{"tls://p:1":{"up":true}}}"#).unwrap();
        std::fs::write(dir.join("tracker-peers.json"), r#"{"tcp://t:1":{"up":true}}"#).unwrap();
        let mut cfg = Config::default();
        cfg.network.public_peers = public;
        cfg.network.peers = own.iter().map(|s| s.to_string()).collect();
        write_peer_file(&dir, &cfg);
        let v = serde_json::from_str(&std::fs::read_to_string(dir.join("peers.json")).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        v
    }

    #[test]
    fn own_peers_only_without_public_list() {
        let v = written(false, &["tcp://mine:1"]);
        assert!(v["custom"]["tcp://mine:1"].is_object());
        assert!(v.get("public").is_none() && v.get("tracker").is_none());
        // No own peer: the trackers' peers keep the node connected.
        let v = written(false, &[]);
        assert!(v.get("public").is_none() && v["tracker"].is_object());
        let v = written(true, &["tcp://mine:1"]);
        assert!(v["public"].is_object() && v["tracker"].is_object());
    }
}
