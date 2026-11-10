//! glidekm-client: receives input from the Windows server and injects it via
//! /dev/uinput. Works in SteamOS Game Mode (gamescope) and Desktop Mode.
//!
//! Settings come from the config file (edited by glidekm Settings, watched
//! and applied live); state is published to the runtime status file.

mod clipboard;
mod screen;
mod settings;
mod sink;
mod state;
mod uinput;
mod updater;

use glidekm_core::config::Config;
use glidekm_core::event::{encode_all, Event};
use glidekm_core::ipc::{self, ClientConfig, Status};
use glidekm_core::session::{self, Transport, PKT_DATA, PKT_DISCOVER, PKT_INIT};
use glidekm_core::{debug, discovery, info, warn};
use settings::ConfigWatch;
use sink::{Output, Recorder, RetryUinput, Sink};
use state::State;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const USAGE: &str =
    "glidekm-client [--config FILE] [--passphrase P] [--port N] [--width W --height H]
                [--status-file FILE] [--dry-run] [--verbose]
Settings are normally changed with the glidekm Settings app (or the Decky plugin).
Config file default: $XDG_CONFIG_HOME/glidekm/client.conf (~/.config/glidekm/client.conf)";

fn main() {
    if let Err(e) = run() {
        warn!("{e}");
        std::process::exit(1);
    }
}

/// Everything the receive loop needs besides the socket.
struct Daemon {
    st: State<Output>,
    watch: ConfigWatch,
    cfg: ClientConfig,
    status: Status,
    json_status: Option<PathBuf>,
    updater: updater::Updater,
    screens: screen::Detector,
    clip: clipboard::Clip,
    /// Last outgoing clipboard transfer, kept for repair requests.
    clip_out: Option<glidekm_core::clip::Outbox>,
    /// Files the PC offered, and a Ctrl+V held back until they arrive.
    offers: glidekm_core::clip::Offers,
    /// Files copied here, offered to the PC: (transfer id, files, last offered).
    pending: Option<(u32, glidekm_core::clip::FileOffer, Option<Instant>)>,
    /// Clipboard writes asked for / finished, and the write after which to
    /// tap Ctrl+V (the received files are then on the clipboard).
    writes: (u64, u64),
    paste_after_write: Option<u64>,
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("glidekm-client {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let mut flags = Config::default();
    flags.apply_args(&args);
    glidekm_core::log::set_verbose(flags.flag("verbose"));
    // Mirror the log for glidekm Settings (appended; restarted when > 1 MB).
    if ipc::private_dir(&ipc::runtime_dir()).is_ok() {
        let p = ipc::log_path();
        let big = std::fs::metadata(&p)
            .map(|m| m.len() > 1 << 20)
            .unwrap_or(false);
        let f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(!big)
            .truncate(big)
            .open(&p);
        if let Ok(f) = f {
            glidekm_core::log::set_file(f);
        }
    }

    let path = flags
        .get("config")
        .map(PathBuf::from)
        .unwrap_or_else(ipc::client_config_path);
    info!(
        "glidekm-client {} | config {}",
        env!("CARGO_PKG_VERSION"),
        path.display()
    );
    let watch = ConfigWatch::new(path, args);
    let cfg = watch.load().unwrap_or_else(|e| {
        warn!("config: {e} - using defaults");
        ClientConfig::default()
    });

    let out = if flags.flag("dry_run") {
        Output::Dry(Recorder {
            echo: true,
            ..Default::default()
        })
    } else {
        Output::Real(RetryUinput::new())
    };
    let auto_update = cfg.auto_update;
    let mut d = Daemon {
        st: State::new(out, 1280, 800),
        watch,
        cfg,
        status: Status {
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").into(),
            ..Default::default()
        },
        json_status: flags.get("status_file").map(PathBuf::from),
        updater: updater::Updater::spawn(auto_update),
        screens: screen::Detector::new(),
        clip: clipboard::Clip::spawn(),
        clip_out: None,
        offers: Default::default(),
        pending: None,
        writes: (0, 0),
        paste_after_write: None,
    };

    // Each iteration (re)applies the configuration; `serve` returns when the
    // config file changed.
    loop {
        let fixed = d.cfg.fixed_size();
        let (w, h) = match fixed {
            Some(f) => {
                d.status.screen_source = "set manually".into();
                f
            }
            None => match d.screens.detect() {
                Some(det) => {
                    d.status.screen_source = det.source;
                    (det.w, det.h)
                }
                None => {
                    d.status.screen_source = "not detected - assuming the Deck's screen".into();
                    (1280, 800)
                }
            },
        };
        d.st.deactivate();
        d.st.width = w;
        d.st.height = h;
        d.status.port = d.cfg.port;
        d.status.screen_auto = fixed.is_none();
        d.status.passphrase_set = !d.cfg.passphrase.is_empty();
        info!(
            "screen {w}x{h}{}",
            if fixed.is_some() {
                " (from config)"
            } else {
                ""
            }
        );
        let psk = Some(session::psk_for(&d.cfg.passphrase));
        match UdpSocket::bind(("0.0.0.0", d.cfg.port)) {
            Ok(sock) => {
                sock.set_read_timeout(Some(Duration::from_millis(100))).ok();
                info!("listening on udp {}", d.cfg.port);
                d.status.net_error.clear();
                d.status.listening = true;
                serve(&sock, psk, &mut d);
            }
            Err(e) => {
                let msg = format!(
                    "cannot listen on UDP {}: {e} (is another glidekm client, e.g. the Decky plugin, running?)",
                    d.cfg.port
                );
                if d.status.net_error != msg {
                    warn!("{msg}");
                }
                d.status.net_error = msg;
                d.status.listening = false;
                // Keep publishing and retry; new settings apply right away.
                for _ in 0..10 {
                    publish(&mut d, None, "");
                    if let Some(c) = d.watch.poll() {
                        d.cfg = c;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }
}

struct Peer {
    addr: SocketAddr,
    tr: std::sync::Arc<Transport>,
    last_rx: Instant,
    last_hello: Option<Instant>,
}

fn publish(d: &mut Daemon, peer: Option<&Peer>, rejected: &str) {
    d.st.sink.tick();
    // Settings app asked for an update check.
    if std::fs::remove_file(ipc::update_request_path()).is_ok() {
        d.updater.request_now();
    }
    // Install a staged update only while nobody is using the Deck.
    if !d.st.active {
        d.updater.install_if_staged();
    }
    {
        let u = d.updater.state.lock().unwrap();
        d.status.update_status = u.status.clone();
        d.status.update_available = u.available.clone();
        d.status.update_unsupported = u.unsupported;
    }
    let s = &mut d.status;
    s.updated = session::now_millis();
    s.server = peer.map(|p| p.addr.to_string()).unwrap_or_default();
    s.active = d.st.active;
    s.capture = d.st.capture;
    s.width = d.st.width;
    s.height = d.st.height;
    s.input_error = d.st.sink.error().to_string();
    s.last_rejected = rejected.to_string();
    settings::publish(s, d.json_status.as_ref());
}

fn serve(sock: &UdpSocket, psk: Option<[u8; 32]>, d: &mut Daemon) {
    let mut peer: Option<Peer> = None;
    let mut last_ts = 0u64;
    let mut buf = vec![0u8; 2048];
    let mut last_detect = Instant::now();
    let mut last_publish = Instant::now() - Duration::from_secs(10);
    let mut last_published = Status::default();
    let mut last_watch = Instant::now();
    let mut rejected = String::new();
    let mut clip_asm = glidekm_core::clip::Assembler::default();
    let mut clip_id = (session::now_millis() as u32) | 1;
    let autodetect = d.cfg.fixed_size().is_none();
    let mut last_announce: Option<Instant> = None;
    let _ = sock.set_broadcast(true);

    loop {
        match sock.recv_from(&mut buf) {
            Ok((n, from)) => {
                let pkt = &buf[..n];
                match pkt.first() {
                    Some(&PKT_DISCOVER) if pkt.get(1..9) == Some(&session::DISCOVER_MAGIC[..]) => {
                        let _ = sock.send_to(&discovery::reply(&hostname()), from);
                    }
                    Some(&PKT_INIT) => {
                        let Some(psk) = psk.as_ref() else {
                            rejected = format!(
                                "{} tried to connect, but no passphrase is set here",
                                from.ip()
                            );
                            continue;
                        };
                        match session::respond(psk, pkt, &mut last_ts) {
                            Ok((tr, resp)) => {
                                let _ = sock.send_to(&resp, from);
                                if peer.as_ref().map(|p| p.addr) != Some(from) {
                                    info!("server connected: {from}");
                                } else {
                                    debug!("session renewed with {from}");
                                }
                                rejected.clear();
                                d.st.deactivate();
                                peer = Some(Peer {
                                    addr: from,
                                    tr: std::sync::Arc::new(tr),
                                    last_rx: Instant::now(),
                                    last_hello: None,
                                });
                                send_hello(sock, peer.as_mut().unwrap(), &d.st);
                            }
                            Err(session::Error::Replay) => debug!("stale handshake from {from}"),
                            Err(e) => {
                                debug!("rejected handshake from {from}: {e}");
                                rejected = format!(
                                    "{} tried to connect with a different passphrase",
                                    from.ip()
                                );
                            }
                        }
                    }
                    Some(&PKT_DATA) => {
                        let Some(p) = peer.as_mut().filter(|p| p.addr == from) else {
                            continue;
                        };
                        match p.tr.open(pkt) {
                            Ok(plain) => {
                                p.last_rx = Instant::now();
                                let mut heartbeat = false;
                                for ev in Event::decode_all(&plain) {
                                    if matches!(ev, Event::Heartbeat { .. }) {
                                        heartbeat = true;
                                    } else {
                                        debug!("rx {ev:?}");
                                    }
                                    if matches!(ev, Event::Enter { .. }) {
                                        // Re-checked on every entry: the user can switch
                                        // between Game Mode and Desktop Mode at any time.
                                        let rel = game_mode();
                                        if rel != d.st.rel_pointer {
                                            info!(
                                                "pointer: {}",
                                                if rel {
                                                    "relative (Game Mode)"
                                                } else {
                                                    "absolute"
                                                }
                                            );
                                        }
                                        d.st.rel_pointer = rel;
                                    }
                                    if let Event::ClipNack { id, missing } = &ev {
                                        if let Some(ob) = d.clip_out.as_ref() {
                                            send_paced(sock, p, ob.resend(*id, missing));
                                        }
                                        continue;
                                    }
                                    if let Event::Clip {
                                        id,
                                        kind,
                                        idx,
                                        count,
                                        data,
                                    } = &ev
                                    {
                                        if let Some(t) =
                                            clip_asm.push(*id, *kind, *idx, *count, data)
                                        {
                                            let paste = d.offers.arrived(Some(*id));
                                            if !paste {
                                                d.offers.clear();
                                            }
                                            d.pending = None; // our clipboard is replaced
                                            d.writes.0 += 1;
                                            if paste {
                                                d.paste_after_write = Some(d.writes.0);
                                            }
                                            let _ = d.clip.set.send(t);
                                        }
                                        continue;
                                    }
                                    if let Event::ClipOffer { id, .. } = &ev {
                                        d.offers.offer(*id);
                                        continue;
                                    }
                                    if let Event::ClipPull { id } = &ev {
                                        // The PC pastes: now our files travel.
                                        if let Some((pid, offer, _)) =
                                            d.pending.as_ref().filter(|o| o.0 == *id)
                                        {
                                            let c = glidekm_core::clip::load_files(&offer.paths)
                                                .map(glidekm_core::clip::Content::Files);
                                            let chunks =
                                                c.and_then(|c| glidekm_core::clip::split(*pid, &c));
                                            match chunks {
                                                Some(ch) => {
                                                    d.clip_out =
                                                        Some(glidekm_core::clip::Outbox::new(
                                                            *pid,
                                                            ch.clone(),
                                                        ));
                                                    send_paced(sock, p, ch);
                                                }
                                                _ => {
                                                    warn!("clipboard: cannot send the copied files")
                                                }
                                            }
                                        }
                                        continue;
                                    }
                                    // Ctrl+V while the PC offers files: hold it
                                    // back until they are on the clipboard here.
                                    if let Event::Key {
                                        code: state::KEY_V,
                                        down: true,
                                    } = ev
                                    {
                                        if d.st.active && d.st.ctrl_only() && d.offers.paste() {
                                            continue;
                                        }
                                    }
                                    d.st.handle(ev);
                                }
                                d.st.sink.flush();
                                if heartbeat
                                    && p.last_hello
                                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
                                {
                                    send_hello(sock, p, &d.st);
                                }
                            }
                            Err(e) => debug!("drop packet: {e}"),
                        }
                    }
                    _ => {}
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => warn!("recv: {e}"),
        }

        // Clipboard changes made here go to the PC.
        d.clip
            .connected
            .store(peer.is_some(), std::sync::atomic::Ordering::Relaxed);
        while let Ok(local) = d.clip.changed.try_recv() {
            let Some(p) = peer.as_ref() else { continue };
            d.offers.clear();
            match local {
                // Copied files are only announced (below); they are read
                // and sent when the PC pastes.
                clipboard::Local::Files(o) => {
                    debug!("clipboard: offering {} files ({} bytes)", o.count, o.size);
                    d.pending = Some((clip_id, o, None));
                }
                clipboard::Local::Content(content) => {
                    d.pending = None;
                    let Some(chunks) = glidekm_core::clip::split(clip_id, &content) else {
                        continue;
                    };
                    debug!("clipboard: sending {} bytes", content.size());
                    d.clip_out = Some(glidekm_core::clip::Outbox::new(clip_id, chunks.clone()));
                    send_paced(sock, p, chunks);
                }
            }
            clip_id = clip_id.wrapping_add(1);
        }

        // Keep reminding the PC of our offer (packets get lost, it may
        // reconnect).
        if let (Some(p), Some((id, o, last))) = (peer.as_ref(), d.pending.as_mut()) {
            if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
                *last = Some(Instant::now());
                let ev = Event::ClipOffer {
                    id: *id,
                    count: o.count,
                    size: o.size as u32,
                };
                if let Ok(pkt) = p.tr.seal(&encode_all(&[ev])) {
                    let _ = sock.send_to(&pkt, p.addr);
                }
            }
        }

        // A held-back Ctrl+V: ask the PC for its files, and paste once they
        // are on the clipboard.
        if let (Some(p), Some(id)) = (peer.as_ref(), d.offers.poll(&clip_asm)) {
            debug!("clipboard: pasting - asking the PC for its files");
            if let Ok(pkt) = p.tr.seal(&encode_all(&[Event::ClipPull { id }])) {
                let _ = sock.send_to(&pkt, p.addr);
            }
        }
        while let Ok(ok) = d.clip.written.try_recv() {
            d.writes.1 += 1;
            if d.paste_after_write == Some(d.writes.1) {
                d.paste_after_write = None;
                if ok && d.st.active {
                    d.st.paste();
                }
            }
        }

        // Ask the PC again for chunks of an incoming transfer that stalled.
        if let (Some(p), Some((id, missing))) =
            (peer.as_ref(), clip_asm.stalled(Duration::from_millis(300)))
        {
            debug!("clipboard: asking for {} missing chunks", missing.len());
            if let Ok(pkt) = p.tr.seal(&encode_all(&[Event::ClipNack { id, missing }])) {
                let _ = sock.send_to(&pkt, p.addr);
            }
        }

        // Watchdog: never leave keys held if the server vanishes.
        if let Some(p) = &peer {
            if p.last_rx.elapsed() > Duration::from_millis(glidekm_core::SERVER_TIMEOUT_MS)
                && d.st.active
            {
                warn!("server silent, releasing input");
                d.st.deactivate();
            }
            if p.last_rx.elapsed() > Duration::from_secs(10) {
                info!("server {} gone", p.addr);
                peer = None;
            }
        }

        // Not connected: tell PCs on the LAN where we are (they find us even
        // if their own broadcast probe is filtered).
        if peer.is_none()
            && psk.is_some()
            && last_announce.is_none_or(|t| t.elapsed() >= Duration::from_secs(3))
        {
            last_announce = Some(Instant::now());
            discovery::broadcast(
                sock,
                &discovery::announce(d.cfg.port, &hostname()),
                glidekm_core::DEFAULT_PORT,
            );
        }

        // Dock/undock changes the screen; re-check every few seconds.
        if autodetect && last_detect.elapsed() > Duration::from_secs(5) {
            last_detect = Instant::now();
            if let Some(det) = d.screens.detect() {
                let (w, h) = (det.w, det.h);
                d.status.screen_source = det.source.clone();
                if (w, h) != (d.st.width, d.st.height) {
                    info!("screen changed to {w}x{h} ({})", det.source);
                    d.st.width = w;
                    d.st.height = h;
                    if let Some(p) = peer.as_mut() {
                        send_hello(sock, p, &d.st);
                    }
                }
            }
        }

        // Settings changed on disk (glidekm Settings saved): apply.
        if last_watch.elapsed() >= Duration::from_millis(500) {
            last_watch = Instant::now();
            if let Some(c) = d.watch.poll() {
                d.updater
                    .auto
                    .store(c.auto_update, std::sync::atomic::Ordering::Relaxed);
                if c != d.cfg {
                    info!(
                        "settings changed in {} - applying",
                        d.watch.path().display()
                    );
                    d.cfg = c;
                    d.st.deactivate();
                    return;
                }
            }
        }

        // Publish state: on change (checked 10x/s) and as a 1 s heartbeat.
        if last_publish.elapsed() >= Duration::from_millis(100) {
            let mut probe = d.status.clone();
            probe.server = peer
                .as_ref()
                .map(|p| p.addr.to_string())
                .unwrap_or_default();
            probe.active = d.st.active;
            probe.capture = d.st.capture;
            probe.width = d.st.width;
            probe.height = d.st.height;
            probe.last_rejected = rejected.clone();
            probe.updated = last_published.updated;
            if probe != last_published || last_publish.elapsed() >= Duration::from_secs(1) {
                publish(d, peer.as_ref(), &rejected);
                last_published = d.status.clone();
                last_publish = Instant::now();
            }
        }
    }
}

/// True while SteamOS Game Mode (gamescope) is running. gamescope/Steam ignore
/// absolute pointer devices there, so the pointer is driven with relative events.
fn game_mode() -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return false;
    };
    dir.flatten().any(|e| {
        e.file_name()
            .to_str()
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
            && std::fs::read_to_string(e.path().join("comm"))
                .is_ok_and(|c| c.starts_with("gamescope"))
    })
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .map(|s| s.trim().chars().take(64).collect())
        .unwrap_or_default()
}

/// Send clipboard chunks to the PC from a background thread, paced so a big
/// transfer neither floods the link nor stalls input handling.
fn send_paced(sock: &UdpSocket, p: &Peer, chunks: Vec<Event>) {
    let Ok(sock) = sock.try_clone() else { return };
    let (tr, addr) = (p.tr.clone(), p.addr);
    std::thread::spawn(move || {
        for (i, c) in chunks.into_iter().enumerate() {
            if let Ok(pkt) = tr.seal(&encode_all(&[c])) {
                let _ = sock.send_to(&pkt, addr);
            }
            if i % 4 == 3 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    });
}

fn send_hello<S: Sink>(sock: &UdpSocket, p: &mut Peer, st: &State<S>) {
    let msg = encode_all(&[Event::Hello {
        width: st.width,
        height: st.height,
    }]);
    if let Ok(pkt) = p.tr.seal(&msg) {
        let _ = sock.send_to(&pkt, p.addr);
        p.last_hello = Some(Instant::now());
    }
}
