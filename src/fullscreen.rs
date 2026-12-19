//! A video on the whole screen in its own window, at the quality of the screen: mpv is the engine (it decodes on
//! the graphics card and draws the picture), the rest is ours — our bar over the picture (mpv's OSD overlay, in the
//! tool's colours), our keys. mpv is started with none of its own: no OSC, no OSD, no key bindings, no config, no
//! scripts; it is driven through its IPC socket.
//!
//! The keys are bound to `script-message lvim <what>` in an input file of ours, so every key comes to us; we tell
//! mpv what to do. `f` / `q` / Esc (or closing the window) come back, and the tool's player goes on from where the
//! window was.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// The tool's colours for the bar (RGB).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Colors {
    pub text: [u8; 3],
    pub dim: [u8; 3],
    pub played: [u8; 3],
    pub rest: [u8; 3],
    pub panel: [u8; 3],
    pub key_fg: [u8; 3],
    pub key_bg: [u8; 3],
}

impl Default for Colors {
    fn default() -> Self {
        Colors {
            text: [0xd8, 0xde, 0xe9],
            dim: [0x7f, 0x84, 0x8e],
            played: [0x56, 0xb6, 0xc2],
            rest: [0x5c, 0x63, 0x70],
            panel: [0x1e, 0x22, 0x2a],
            key_fg: [0x1e, 0x22, 0x2a],
            key_bg: [0x56, 0xb6, 0xc2],
        }
    }
}

/// How the window ended.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    /// where the picture was
    pub pos: f64,
    /// it was playing (not paused, not at the end)
    pub playing: bool,
    pub volume: f32,
    /// `x`: stop, not only come back
    pub stopped: bool,
    pub error: Option<String>,
}

/// A window on the whole screen; it is closed (mpv quits) when dropped.
pub struct Fullscreen {
    done: Arc<Mutex<Option<Outcome>>>,
    quit: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    press: mpsc::Sender<Value>,
}

/// Where the window starts and how it looks.
pub struct Start<'a> {
    /// the program: mpv, or another build of it
    pub program: &'a str,
    pub path: &'a Path,
    pub pos: f64,
    pub paused: bool,
    pub volume: f32,
    pub colors: Colors,
    /// the keys shown under the bar: (key, what it does)
    pub keys: Vec<(&'static str, &'static str)>,
    /// more options for mpv (the tests: no window, no sound)
    pub extra: Vec<String>,
}

impl Fullscreen {
    pub fn open(s: Start) -> Result<Fullscreen, String> {
        let dir = runtime_dir();
        static RUN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tag = format!("lvim-player-{}-{}", std::process::id(), RUN.fetch_add(1, Ordering::Relaxed));
        let sock = dir.join(format!("{tag}.sock"));
        let conf = dir.join(format!("{tag}.input.conf"));
        let _ = std::fs::remove_file(&sock);
        std::fs::write(&conf, input_conf()).map_err(|e| format!("the window's keys: {e}"))?;
        // the left button, down and up apart (input.conf gives only the press): a click and a drag on the line
        let lua = dir.join(format!("{tag}.mouse.lua"));
        std::fs::write(&lua, MOUSE_LUA).map_err(|e| format!("the window's mouse: {e}"))?;
        let child = Command::new(s.program)
            .args([
                "--no-config",
                "--fs",
                "--force-window=immediate",
                "--keep-open=yes",
                "--idle=no",
                "--no-osc",
                "--osd-level=0",
                "--no-osd-bar",
                "--osd-on-seek=no",
                "--no-input-default-bindings",
                "--input-builtin-bindings=no",
                "--load-scripts=no",
                "--load-stats-overlay=no",
                "--load-console=no",
                "--load-select=no",
                "--load-commands=no",
                "--load-positioning=no",
                "--load-auto-profiles=no",
                "--no-terminal",
                "--hwdec=auto-safe",
                "--cursor-autohide=1500",
                // a drag with the mouse is ours (the line), not a move of the window: that would take the button's up
                "--no-window-dragging",
                "--volume-max=100",
                "--title=lvim-player",
            ])
            .arg(format!("--input-conf={}", conf.display()))
            .arg(format!("--script={}", lua.display()))
            .arg(format!("--input-ipc-server={}", sock.display()))
            .arg(format!("--start={:.3}", s.pos.max(0.0)))
            .arg(format!("--volume={:.0}", (s.volume.clamp(0.0, 1.0) * 100.0).round()))
            .arg(format!("--pause={}", if s.paused { "yes" } else { "no" }))
            .args(&s.extra)
            .arg("--")
            .arg(s.path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("full screen needs {} ({e})", s.program))?;
        let done = Arc::new(Mutex::new(None));
        let quit = Arc::new(AtomicBool::new(false));
        let (press, pressed) = mpsc::channel::<Value>();
        let thread = {
            let (done, quit) = (done.clone(), quit.clone());
            let st = Seen { pos: s.pos, paused: s.paused, volume: s.volume, ..Seen::default() };
            let (colors, keys) = (s.colors, s.keys);
            std::thread::Builder::new()
                .name("lvim-player-fullscreen".into())
                .spawn(move || {
                    let out = run(child, &sock, st, colors, &keys, &quit, &pressed);
                    let _ = std::fs::remove_file(&sock);
                    let _ = std::fs::remove_file(&conf);
                    let _ = std::fs::remove_file(&lua);
                    if let Ok(mut d) = done.lock() {
                        *d = Some(out);
                    }
                })
                .map_err(|e| e.to_string())?
        };
        Ok(Fullscreen { done, quit, thread: Some(thread), press })
    }

    /// Press a key in the window, as mpv names it (`SPACE`, `l`, `ESC`): it goes through our bindings as a key of
    /// the keyboard would.
    pub fn press(&self, key: &str) {
        let _ = self.press.send(json!(["keypress", key]));
    }

    /// A key (or mouse button) down or up (`down` false), as mpv names it.
    pub fn key(&self, key: &str, down: bool) {
        let _ = self.press.send(json!([if down { "keydown" } else { "keyup" }, key]));
    }

    /// The window is closed: how it ended.
    pub fn done(&self) -> Option<Outcome> {
        self.done.lock().ok().and_then(|d| d.clone())
    }
}

impl Drop for Fullscreen {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The user's runtime directory (private), else the temporary one.
fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_dir()).unwrap_or_else(std::env::temp_dir)
}

/// Every key we use, to a message of ours (the Bulgarian phonetic letters too); nothing else does anything.
fn input_conf() -> String {
    let keys: &[(&str, &str)] = &[
        ("SPACE", "toggle"),
        ("p", "toggle"),
        ("п", "toggle"),
        ("LEFT", "seek -5"),
        ("h", "seek -5"),
        ("х", "seek -5"),
        ("RIGHT", "seek 5"),
        ("l", "seek 5"),
        ("л", "seek 5"),
        ("H", "seek -30"),
        ("Х", "seek -30"),
        ("L", "seek 30"),
        ("Л", "seek 30"),
        ("0", "start"),
        ("UP", "volume 5"),
        ("k", "volume 5"),
        ("к", "volume 5"),
        ("+", "volume 5"),
        ("=", "volume 5"),
        ("DOWN", "volume -5"),
        ("j", "volume -5"),
        ("й", "volume -5"),
        ("-", "volume -5"),
        ("x", "stop"),
        ("ь", "stop"),
        ("f", "back"),
        ("ф", "back"),
        ("q", "back"),
        ("щ", "back"),
        ("ESC", "back"),
        ("CLOSE_WIN", "back"),
        ("MOUSE_MOVE", "show"),
        // any other key shows the bar (and does nothing else); the letters follow below
        ("ENTER", "show"),
        ("TAB", "show"),
        ("BS", "show"),
        ("PGUP", "show"),
        ("PGDWN", "show"),
        ("HOME", "show"),
        ("END", "show"),
    ];
    let mut conf: String = keys.iter().map(|(k, w)| format!("{k} script-message lvim {w}\n")).collect();
    // every other letter and digit, both layouts (`ANY_UNICODE` would win over the keys above)
    let letters = ('a'..='z').chain('A'..='Z').chain('0'..='9').chain("абвгдежзийклмнопрстуфхцчшщъьюяАБВГДЕЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЬЮЯ".chars());
    for c in letters {
        let k = c.to_string();
        if !keys.iter().any(|(b, _)| *b == k) {
            conf.push_str(&format!("{k} script-message lvim show\n"));
        }
    }
    conf
}

/// The only script mpv runs: it tells us when the left button goes down and up.
const MOUSE_LUA: &str = r#"mp.add_forced_key_binding("MBTN_LEFT", "lvim-mouse", function(e)
  if e.event == "down" then mp.commandv("script-message", "lvim", "press")
  elseif e.event == "up" then mp.commandv("script-message", "lvim", "release")
  elseif e.event == "press" then
    mp.commandv("script-message", "lvim", "press")
    mp.commandv("script-message", "lvim", "release")
  end
end, {complex = true})
"#;

/// What mpv told us of itself.
#[derive(Clone, Debug, Default)]
pub struct Seen {
    /// the mouse, in the window's pixels
    mouse: (f64, f64),
    pos: f64,
    duration: Option<f64>,
    paused: bool,
    volume: f32,
    eof: bool,
    /// the window's size in pixels
    osd: (f64, f64),
}

fn send(sock: &mut UnixStream, cmd: Value) -> bool {
    let mut line = json!({ "command": cmd }).to_string();
    line.push('\n');
    sock.write_all(line.as_bytes()).is_ok()
}

/// Talk to mpv until it ends: what it says changes what is seen, our messages are its keys, the bar is drawn again
/// when something on it changed (at most 30 times a second), and hidden while it plays and nothing moves.
fn run(
    mut child: Child,
    sock_path: &Path,
    mut seen: Seen,
    colors: Colors,
    keys: &[(&str, &str)],
    quit: &AtomicBool,
    pressed: &mpsc::Receiver<Value>,
) -> Outcome {
    let mut out = Outcome { pos: seen.pos, playing: !seen.paused, volume: seen.volume, stopped: false, error: None };
    // the socket appears a moment after mpv starts
    let started = Instant::now();
    let mut sock = loop {
        if let Ok(s) = UnixStream::connect(sock_path) {
            break s;
        }
        if let Ok(Some(_)) = child.try_wait() {
            out.error = Some("the full-screen window ended at once (can mpv open a window here?)".into());
            return out;
        }
        if started.elapsed() > Duration::from_secs(5) || quit.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            out.error = Some("the full-screen window did not answer in 5 s".into());
            return out;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let (tx, rx) = mpsc::channel::<Value>();
    if let Ok(r) = sock.try_clone() {
        std::thread::spawn(move || {
            for line in BufReader::new(r).lines() {
                let Ok(line) = line else { break };
                if let Ok(v) = serde_json::from_str::<Value>(&line)
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
    }
    for (i, p) in ["time-pos", "pause", "volume", "duration", "osd-dimensions", "eof-reached", "mouse-pos"].iter().enumerate() {
        send(&mut sock, json!(["observe_property", i + 1, p]));
    }
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    let mut shown_at = Instant::now();
    let mut dirty = true;
    let mut visible = true;
    let mut drawn = String::new();
    let mut stopped = false;
    let mut pending: VecDeque<String> = VecDeque::new();
    // the line is being dragged: the place the mouse is at, and when mpv was last sent there
    let mut drag: Option<f64> = None;
    // it played when the drag began: it plays again when the button is up
    let mut drag_resume = false;
    let mut drag_sent = Instant::now();
    loop {
        if quit.load(Ordering::Relaxed) {
            send(&mut sock, json!(["quit"]));
            break;
        }
        while let Ok(k) = pressed.try_recv() {
            send(&mut sock, k);
        }
        match rx.recv_timeout(Duration::from_millis(33)) {
            Ok(v) => {
                if v["event"] == "property-change" {
                    let d = &v["data"];
                    match v["name"].as_str() {
                        // while the line is dragged the bar shows where the mouse is, not the frames on the way
                        Some("time-pos") if drag.is_none() => seen.pos = d.as_f64().unwrap_or(seen.pos),
                        Some("pause") => {
                            seen.paused = d.as_bool().unwrap_or(seen.paused);
                            shown_at = Instant::now();
                        }
                        Some("volume") => seen.volume = (d.as_f64().unwrap_or(seen.volume as f64 * 100.0) / 100.0) as f32,
                        Some("duration") => seen.duration = d.as_f64(),
                        Some("osd-dimensions") => seen.osd = (d["w"].as_f64().unwrap_or(0.0), d["h"].as_f64().unwrap_or(0.0)),
                        Some("eof-reached") => seen.eof = d.as_bool().unwrap_or(false),
                        // the mouse moved over the window: the bar shows
                        Some("mouse-pos") => {
                            seen.mouse = (d["x"].as_f64().unwrap_or(0.0), d["y"].as_f64().unwrap_or(0.0));
                            shown_at = Instant::now();
                            if let (Some(_), Some(dur)) = (drag, seen.duration) {
                                let t = fraction_x(&seen, seen.mouse.0) * dur;
                                drag = Some(t);
                                seen.pos = t;
                                // the picture follows, at most 12 times a second; exactly (a seek to a key frame goes back,
                                // in a long one to the start)
                                if drag_sent.elapsed() >= Duration::from_millis(80) {
                                    send(&mut sock, json!(["seek", t, "absolute+exact"]));
                                    drag_sent = Instant::now();
                                }
                            }
                        }
                        _ => {}
                    }
                    dirty = true;
                } else if v["event"] == "client-message" && v["args"][0] == "lvim" {
                    // `script-message lvim seek 5` comes as the words apart: ["lvim", "seek", "5"]
                    let words: Vec<&str> = v["args"].as_array().map(|a| a.iter().skip(1).filter_map(Value::as_str).collect()).unwrap_or_default();
                    if !words.is_empty() {
                        pending.push_back(words.join(" "));
                    }
                } else if v["event"] == "shutdown" {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // mpv is gone
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        while let Some(w) = pending.pop_front() {
            shown_at = Instant::now();
            dirty = true;
            let mut parts = w.split_whitespace();
            let what = parts.next().unwrap_or("");
            let n: f64 = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0.0);
            match what {
                // down on the line: go there, and it follows the mouse until the button is up; on the picture:
                // play / pause
                "press" => match place_at(&seen, seen.mouse.0, seen.mouse.1).zip(seen.duration) {
                    Some((f, d)) => {
                        // the picture holds still under the mouse while the button is down
                        drag_resume = !seen.paused && !seen.eof;
                        if drag_resume {
                            send(&mut sock, json!(["set_property", "pause", true]));
                        }
                        drag = Some(f * d);
                        seen.pos = f * d;
                        send(&mut sock, json!(["seek", f * d, "absolute+exact"]));
                        drag_sent = Instant::now();
                    }
                    None if seen.eof => {
                        send(&mut sock, json!(["seek", 0, "absolute+exact"]));
                        send(&mut sock, json!(["set_property", "pause", false]));
                    }
                    None => {
                        send(&mut sock, json!(["cycle", "pause"]));
                    }
                },
                "release" => {
                    // the exact place where the button came up
                    if let Some(t) = drag.take() {
                        send(&mut sock, json!(["seek", t, "absolute+exact"]));
                        if std::mem::take(&mut drag_resume) {
                            send(&mut sock, json!(["set_property", "pause", false]));
                        }
                    }
                }
                "toggle" if seen.eof => {
                    send(&mut sock, json!(["seek", 0, "absolute+exact"]));
                    send(&mut sock, json!(["set_property", "pause", false]));
                }
                "toggle" => {
                    send(&mut sock, json!(["cycle", "pause"]));
                }
                "seek" => {
                    send(&mut sock, json!(["seek", n, "relative+exact"]));
                }
                "start" => {
                    send(&mut sock, json!(["seek", 0, "absolute+exact"]));
                }
                "volume" => {
                    send(&mut sock, json!(["add", "volume", n]));
                }
                "stop" | "back" => {
                    stopped = what == "stop";
                    send(&mut sock, json!(["quit"]));
                }
                _ => {}
            }
        }
        // the bar: always while paused, for 2.5 s after anything moved while it plays
        let want = seen.paused || seen.eof || shown_at.elapsed() < Duration::from_millis(2500);
        if want != visible {
            visible = want;
            dirty = true;
        }
        if dirty && last_draw.elapsed() >= Duration::from_millis(33) && seen.osd.1 > 0.0 {
            dirty = false;
            last_draw = Instant::now();
            let data = if visible { overlay(&seen, &colors, keys) } else { String::new() };
            if data != drawn {
                send(&mut sock, overlay_cmd(&data, &seen));
                drawn = data;
            }
        }
    }
    // mpv quits on its own after `quit`; one that hangs is not waited for
    let end = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) if Instant::now() > end => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    Outcome { pos: seen.pos, playing: !seen.paused && !seen.eof, volume: seen.volume, stopped, error: None }
}

/// The command that shows the bar (or hides it, with no data). mpv takes the overlay's size only in whole numbers
/// (`1280.0` is an "invalid parameter" and nothing is drawn).
pub fn overlay_cmd(data: &str, s: &Seen) -> Value {
    if data.is_empty() {
        json!({"name": "osd-overlay", "id": 1, "format": "none", "data": ""})
    } else {
        json!({"name": "osd-overlay", "id": 1, "format": "ass-events", "data": data, "res_x": res_x(s) as i64, "res_y": RES_Y as i64})
    }
}

/// What a test needs to build the command: a paused picture at 30 of 60 s in a 1920×1080 window.
#[doc(hidden)]
pub fn sample_overlay_cmd() -> Value {
    let s = Seen { pos: 30.0, duration: Some(60.0), paused: true, volume: 0.8, eof: false, osd: (1920.0, 1080.0), ..Seen::default() };
    overlay_cmd(&overlay(&s, &Colors::default(), &[("space", "play"), ("f", "back")]), &s)
}

/// The overlay's height in its own units; the width follows the window's shape.
const RES_Y: f64 = 720.0;

fn res_x(s: &Seen) -> f64 {
    if s.osd.1 > 0.0 { (RES_Y * s.osd.0 / s.osd.1).round() } else { 1280.0 }
}

fn ass_color(c: [u8; 3]) -> String {
    format!("&H{:02X}{:02X}{:02X}&", c[2], c[1], c[0])
}

fn clock(s: f64) -> String {
    let s = s.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// A filled rectangle (ASS drawing) at (x, y), w × h.
fn rect(x: f64, y: f64, w: f64, h: f64, c: [u8; 3], alpha: u8) -> String {
    format!("{{\\an7\\pos({x:.1},{y:.1})\\bord0\\shad0\\1c{}\\1a&H{alpha:02X}&\\p1}}m 0 0 l {w:.1} 0 {w:.1} {h:.1} 0 {h:.1}{{\\p0}}", ass_color(c))
}

/// A text at (x, y), anchored by `an` (ASS numpad: 4 left-middle, 6 right-middle, 5 centre).
fn text(x: f64, y: f64, an: u8, size: f64, c: [u8; 3], s: &str) -> String {
    // the text is ours (times, labels): only the braces and backslashes ASS would read are taken out
    let s: String = s.chars().filter(|ch| !matches!(ch, '{' | '}' | '\\')).collect();
    format!("{{\\an{an}\\pos({x:.1},{y:.1})\\fnmonospace\\fs{size:.0}\\bord0\\shad0\\1c{}}}{s}", ass_color(c))
}

/// The time on the bar: where it is, of how long.
fn time_text(s: &Seen) -> String {
    match s.duration {
        Some(d) => format!("{} / {}", clock(s.pos), clock(d)),
        None => clock(s.pos),
    }
}

/// Where the bar's parts are, in the overlay's units: the band from `top` down, its middle row at `mid`, the played
/// line from `x0` to `x1` (a click there goes to that place).
struct Geo {
    w: f64,
    top: f64,
    mid: f64,
    x0: f64,
    x1: f64,
}

fn geo(s: &Seen) -> Geo {
    let w = res_x(s);
    let top = RES_Y - 44.0;
    // the time's letters are about half of its size wide
    let x1 = w - 56.0 - 6.0 * time_text(s).chars().count() as f64 - 14.0;
    Geo { w, top, mid: top + 15.0, x0: 36.0, x1 }
}

/// A click at (x, y) in the window's pixels: on the line, the place there (0 … 1); else nothing.
fn place_at(s: &Seen, x: f64, y: f64) -> Option<f64> {
    if s.osd.0 <= 0.0 || s.osd.1 <= 0.0 {
        return None;
    }
    let g = geo(s);
    let (ux, uy) = (x * g.w / s.osd.0, y * RES_Y / s.osd.1);
    // the line is thin: the whole upper row of the band is its to click
    let near = uy >= g.top && uy <= g.mid + 9.0;
    (near && g.x1 > g.x0 && ux >= g.x0 - 6.0 && ux <= g.x1 + 6.0).then(|| ((ux - g.x0) / (g.x1 - g.x0)).clamp(0.0, 1.0))
}

/// The mouse at x on the window: the place on the line under it (held to the line's ends), for a drag.
fn fraction_x(s: &Seen, x: f64) -> f64 {
    let g = geo(s);
    if s.osd.0 <= 0.0 || g.x1 <= g.x0 {
        return 0.0;
    }
    ((x * g.w / s.osd.0 - g.x0) / (g.x1 - g.x0)).clamp(0.0, 1.0)
}

/// The bar: a band at the bottom in the tool's panel colour — the state, the played line, the time, the volume — and
/// the keys under it, as the tool's button bar shows them.
fn overlay(s: &Seen, c: &Colors, keys: &[(&str, &str)]) -> String {
    let g = geo(s);
    let (w, h, mid) = (g.w, RES_Y, g.mid);
    let mut ev = vec![rect(0.0, g.top, w, h - g.top, c.panel, 0x30)];
    let mark = if s.eof {
        "■"
    } else if s.paused {
        "‖"
    } else {
        "▶"
    };
    ev.push(text(14.0, mid, 4, 16.0, c.text, mark));
    let time = time_text(s);
    let vol = format!("{:>3}%", (s.volume * 100.0).round());
    ev.push(text(w - 14.0, mid, 6, 12.0, c.dim, &vol));
    ev.push(text(w - 56.0, mid, 6, 12.0, c.text, &time));
    let (x0, x1) = (g.x0, g.x1);
    if x1 > x0 {
        let f = s.duration.filter(|d| *d > 0.0).map_or(0.0, |d| (s.pos / d).clamp(0.0, 1.0));
        let played = (x1 - x0) * f;
        ev.push(rect(x0, mid - 0.75, x1 - x0, 1.5, c.rest, 0x00));
        if played > 0.0 {
            ev.push(rect(x0, mid - 2.0, played, 4.0, c.played, 0x00));
        }
    }
    // the keys, centred: each a key on its own ground (its letters in the middle of it), then what it does. A letter
    // of the monospace font is about half its size wide (measured: 0.47); ASS drops leading spaces, so the room is
    // made with positions
    let size = 10.0;
    let cw = size * 0.5;
    let (pad, gap, after) = (5.0, 14.0, 4.0);
    let width = |t: &str| t.chars().count() as f64 * cw;
    let total: f64 = keys.iter().map(|(k, l)| width(k) + 2.0 * pad + after + width(l)).sum::<f64>() + gap * keys.len().saturating_sub(1) as f64;
    let mut x = ((w - total) / 2.0).max(10.0);
    let ky = h - 11.0;
    // space says what it does now
    let toggle = if s.paused || s.eof { "play" } else { "pause" };
    for &(k, l) in keys {
        let l = if k == "space" { toggle } else { l };
        let kw = width(k) + 2.0 * pad;
        ev.push(rect(x, ky - 7.0, kw, 14.0, c.key_bg, 0x00));
        ev.push(text(x + kw / 2.0, ky, 5, size, c.key_fg, k));
        x += kw + after;
        ev.push(text(x, ky, 4, size, c.dim, l));
        x += width(l) + gap;
    }
    ev.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_is_ours() {
        let conf = input_conf();
        for k in ["SPACE", "h", "л", "ESC", "CLOSE_WIN", "f", "x"] {
            assert!(conf.lines().any(|l| l.split_whitespace().next() == Some(k)), "{k}");
        }
        assert!(conf.lines().all(|l| l.contains(" script-message lvim ")));
    }

    #[test]
    fn the_overlay_is_drawn_in_the_tools_colours() {
        let s = Seen { pos: 30.0, duration: Some(60.0), paused: true, volume: 0.8, eof: false, osd: (1920.0, 1080.0), ..Seen::default() };
        let c = Colors::default();
        let o = overlay(&s, &c, &[("space", "play"), ("f", "back")]);
        assert!(o.contains("‖"), "{o}");
        assert!(o.contains("0:30 / 1:00"));
        assert!(o.contains(" 80%"));
        assert!(o.contains(&ass_color(c.played)));
        // space: play while paused, pause while it plays
        assert!(o.contains("play") && !o.contains("pause"));
        let playing = Seen { paused: false, ..s.clone() };
        assert!(overlay(&playing, &c, &[("space", "play")]).contains("pause"));
        // ASS colours are BGR
        assert_eq!(ass_color([0x11, 0x22, 0x33]), "&H332211&");
        assert_eq!(res_x(&s), 1280.0);
    }

    #[test]
    fn a_click_on_the_line_is_a_place() {
        let s = Seen { pos: 30.0, duration: Some(60.0), osd: (1920.0, 1080.0), ..Seen::default() };
        let g = geo(&s);
        let px = |ux: f64| ux * 1920.0 / g.w;
        let py = g.mid * 1080.0 / RES_Y;
        let at = |ux: f64| place_at(&s, px(ux), py).unwrap();
        assert!(at(g.x0).abs() < 1e-9);
        assert!((at(g.x1) - 1.0).abs() < 1e-9);
        assert!((at((g.x0 + g.x1) / 2.0) - 0.5).abs() < 1e-9);
        // on the picture, or on the keys under the line: not a place
        assert_eq!(place_at(&s, px(g.x0 + 10.0), 300.0), None);
        assert_eq!(place_at(&s, px(g.x0 + 10.0), 1075.0), None);
        // a drag goes on past the line's ends, held to them
        assert_eq!(fraction_x(&s, 0.0), 0.0);
        assert_eq!(fraction_x(&s, 1920.0), 1.0);
        assert!((fraction_x(&s, px((g.x0 + g.x1) / 2.0)) - 0.5).abs() < 1e-9);
    }
}
