//! The speed probe: how many video frames a second reach the terminal, by each way of sending them.
//!
//! ffmpeg decodes a video (a generated test pattern when no file is given) at real time into raw RGBA at the size
//! of a preview, and every frame is sent the way the previews send a picture — the same image id each time, so
//! the placeholder cells stay put and only the picture under them changes. After each frame the probe asks the
//! terminal where its cursor is (`CSI 6n`) and waits for the answer: a terminal answers in order, so the answer
//! says the frame before it has been taken, and the rate measured is what the terminal KEPT UP WITH, not what was
//! written into a pipe. Under Zellij the answer comes from Zellij, so there it measures Zellij's side.
//!
//! The ways:
//! * `fast`   — `t=t`: the pixels in a temporary file the terminal reads itself (`media::transmit_fast`);
//! * `direct` — `t=d`: the pixels zlib-packed and base64'd through the terminal (`media::transmit`), what ssh needs;
//! * `half`   — no graphics at all: `▀` cells in truecolor, two pixels a cell (the fallback everywhere).
//!
//! `probe` runs all of them at three sizes and prints a table; `probe FILE` uses that video instead of the
//! pattern; `--secs N` sets the length of each run. The table is also appended to `probe-results.log` beside
//! Cargo.toml.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lvim_fuzzy_ui::{iconimg, media};

/// The newest decoded frame and its number: the sender takes whatever is newest, so a slow terminal skips frames
/// instead of falling behind the clock.
type Latest = Arc<Mutex<Option<(u64, Vec<u8>)>>>;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Fast,
    Direct,
    Half,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Fast => "fast (t=t)",
            Mode::Direct => "direct (t=d)",
            Mode::Half => "half blocks",
        }
    }
}

struct Run {
    mode: Mode,
    cols: u16,
    rows: u16,
    px: (u32, u32),
    shown: u64,
    decoded: u64,
    secs: f64,
    bytes: u64,
    rtt: Vec<f64>,
    cpu: f64,
    error: Option<String>,
    /// bytes from the terminal that were neither a cursor answer nor a stopping key
    stray: Vec<u8>,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut file: Option<String> = None;
    let mut secs = 6u64;
    let mut fps = 30u32;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--secs" => {
                i += 1;
                secs = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(secs);
            }
            "--fps" => {
                i += 1;
                fps = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(fps);
            }
            "--test-keys" => {
                // the key parsing, without a terminal
                assert!(keys_in(b"\x1b[14;41R").is_empty());
                assert!(keys_in(b"\x1b[1;1R\x1b[2;2R").is_empty());
                assert!(stops(&keys_in(b"\x1b[14;41Rq")));
                assert!(stops(&keys_in("щ".as_bytes())));
                assert!(!stops(&keys_in(b"\x1b_Gi=1;OK\x1b\\,")));
                assert!(!stops(&keys_in(b"\x1b[3;4R")));
                println!("keys ok");
                return;
            }
            "-h" | "--help" => {
                println!("probe [VIDEO] [--secs N] [--fps N]   (run it in the terminal to measure: kitty, then kitty in Zellij)");
                return;
            }
            f => file = Some(f.to_string()),
        }
        i += 1;
    }
    if Command::new("ffmpeg").arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_err() {
        eprintln!("probe: ffmpeg is needed");
        std::process::exit(2);
    }
    let mut tty = match std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty") {
        Ok(t) => t,
        Err(e) => {
            eprintln!("probe: no terminal to measure ({e}): run it in kitty, not through a pipe");
            std::process::exit(2);
        }
    };
    let _ = crossterm::terminal::enable_raw_mode();
    let _ = tty.write_all(b"\x1b[?1049h\x1b[?25l\x1b[2J");
    let cell = cell_size(&mut tty);

    let sizes = [(40u16, 12u16), (60, 20), (100, 30)];
    let modes = [Mode::Fast, Mode::Direct, Mode::Half];
    let mut runs = Vec::new();
    let mut id = 0x00A1_B200u32 & 0x00FF_FFFF;
    'all: for &(cols, rows) in &sizes {
        for &mode in &modes {
            id += 1;
            let r = run(&mut tty, file.as_deref(), mode, cols, rows, cell, fps, secs, id);
            let stop = r.error.as_deref().is_some_and(|e| e.starts_with("stopped"));
            runs.push(r);
            if stop {
                break 'all;
            }
        }
    }
    let _ = tty.write_all(b"\x1b[2J\x1b[?25h\x1b[?1049l");
    let _ = tty.flush();
    let _ = crossterm::terminal::disable_raw_mode();
    media::cleanup_files();

    let report = report(&runs, file.as_deref(), cell, fps, secs);
    println!("{report}");
    let log = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("probe-results.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
        let _ = writeln!(f, "{report}");
        println!("(also appended to {})", log.display());
    }
}

/// The pixel size of a cell: the window's pixels over its cells, else the terminal's own answer to `CSI 16t`,
/// else a guess.
fn cell_size(tty: &mut std::fs::File) -> (u32, u32) {
    // SAFETY: a zeroed winsize is a valid value for the ioctl to fill in
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: TIOCGWINSZ writes one winsize into `ws`, which lives for the call
    let ok = unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) } == 0;
    if ok && ws.ws_xpixel > 0 && ws.ws_ypixel > 0 && ws.ws_col > 0 && ws.ws_row > 0 {
        return ((ws.ws_xpixel / ws.ws_col) as u32, (ws.ws_ypixel / ws.ws_row) as u32);
    }
    let _ = tty.write_all(b"\x1b[16t");
    let _ = tty.flush();
    if let Some(ans) = read_until(tty, b't', Duration::from_millis(500)) {
        // ESC [ 6 ; H ; W t
        let s = String::from_utf8_lossy(&ans);
        let nums: Vec<u32> = s.trim_start_matches(|c: char| !c.is_ascii_digit()).trim_end_matches('t').split(';').filter_map(|n| n.parse().ok()).collect();
        if nums.len() == 3 && nums[0] == 6 && nums[1] > 0 && nums[2] > 0 {
            return (nums[2], nums[1]);
        }
    }
    (9, 18)
}

/// Read from the terminal until `end` arrives (or the time is up).
fn read_until(tty: &mut std::fs::File, end: u8, wait: Duration) -> Option<Vec<u8>> {
    let deadline = Instant::now() + wait;
    let mut got = Vec::new();
    let mut b = [0u8; 64];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        let mut pfd = libc::pollfd { fd: tty.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd for the length of the call
        let n = unsafe { libc::poll(&mut pfd, 1, left.as_millis().min(i32::MAX as u128) as i32) };
        if n <= 0 {
            continue;
        }
        let k = tty.read(&mut b).ok()?;
        got.extend_from_slice(&b[..k]);
        if got.contains(&end) {
            return Some(got);
        }
    }
}

/// What is left of the terminal's bytes once every cursor answer (`ESC [ digits ; digits R`) is taken out: a key
/// somebody pressed, or nothing.
fn keys_in(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
            let mut j = i + 2;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'R' {
                i = j + 1;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Does a key stop the probe: q (also `щ`, the same key on the Bulgarian layout) or Ctrl-c? Not Esc: the terminal
/// sends answers of its own that start with one, and a run was stopped by those.
fn stops(keys: &[u8]) -> bool {
    keys.iter().any(|b| matches!(*b, b'q' | b'Q' | 3)) || keys.windows(2).any(|w| w == "щ".as_bytes() || w == "Щ".as_bytes())
}

#[allow(clippy::too_many_arguments)]
fn run(tty: &mut std::fs::File, file: Option<&str>, mode: Mode, cols: u16, rows: u16, cell: (u32, u32), fps: u32, secs: u64, id: u32) -> Run {
    // the picture's pixels: the cells it covers, or two pixels a cell for half blocks
    let (w, h) = match mode {
        Mode::Half => (cols as u32, rows as u32 * 2),
        _ => (cols as u32 * cell.0, rows as u32 * cell.1),
    };
    let (w, h) = (w & !1, h & !1);
    let mut r = Run { mode, cols, rows, px: (w, h), shown: 0, decoded: 0, secs: 0.0, bytes: 0, rtt: Vec::new(), cpu: 0.0, error: None, stray: Vec::new() };

    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-re"]);
    match file {
        Some(f) => {
            cmd.args(["-i", f]);
        }
        None => {
            cmd.args(["-f", "lavfi", "-i", &format!("testsrc2=size=1280x720:rate={fps}")]);
        }
    }
    cmd.args(["-t", &secs.to_string(), "-an"])
        .args(["-vf", &format!("scale={w}:{h},fps={fps}")])
        .args(["-f", "rawvideo", "-pix_fmt", "rgba", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            r.error = Some(format!("ffmpeg: {e}"));
            return r;
        }
    };
    let latest: Latest = Arc::new(Mutex::new(None));
    let done = Arc::new(AtomicBool::new(false));
    let decoded = Arc::new(AtomicU64::new(0));
    let reader = {
        let (latest, done, decoded) = (latest.clone(), done.clone(), decoded.clone());
        let mut out = child.stdout.take().expect("piped");
        let size = (w * h * 4) as usize;
        std::thread::spawn(move || {
            let mut seq = 0u64;
            loop {
                let mut buf = vec![0u8; size];
                if out.read_exact(&mut buf).is_err() {
                    break;
                }
                seq += 1;
                decoded.store(seq, Ordering::Relaxed);
                *latest.lock().unwrap() = Some((seq, buf));
            }
            done.store(true, Ordering::Relaxed);
        })
    };

    // the frame: a header line, and for graphics the placeholder cells, once
    let top = 3u16;
    let mut head = format!("\x1b[2J\x1b[1;1H\x1b[0mprobe  {}  {cols}x{rows} cells  {w}x{h} px  q stops\r\n", mode.name());
    if mode != Mode::Half {
        let c = iconimg::id_color(id);
        let crossterm::style::Color::Rgb { r: cr, g: cg, b: cb } = c else { unreachable!() };
        for y in 0..rows {
            head.push_str(&format!("\x1b[{};1H\x1b[38;2;{cr};{cg};{cb}m", top + y));
            for x in 0..cols {
                head.push('\u{10EEEE}');
                head.push(char::from_u32(iconimg::DIACRITICS[y as usize]).unwrap_or('\u{305}'));
                head.push(char::from_u32(iconimg::DIACRITICS[x as usize]).unwrap_or('\u{305}'));
            }
        }
        head.push_str("\x1b[0m");
    }
    let _ = tty.write_all(head.as_bytes());
    let _ = tty.flush();

    let start = Instant::now();
    let usage0 = cpu_self();
    let frame_gap = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
    let mut last_seq = 0u64;
    let mut next = Instant::now();
    loop {
        if done.load(Ordering::Relaxed) && latest.lock().unwrap().as_ref().is_none_or(|(s, _)| *s == last_seq) {
            break;
        }
        let frame = latest.lock().unwrap().take();
        let Some((seq, rgba)) = frame else {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        };
        last_seq = seq;
        let bytes = match mode {
            Mode::Fast => media::transmit_fast(id, &rgba, w, h, cols, rows),
            Mode::Direct => media::transmit(id, &rgba, w, h, cols, rows),
            Mode::Half => halfblocks(&rgba, w, h, top),
        };
        let t0 = Instant::now();
        let _ = tty.write_all(&bytes);
        let _ = tty.write_all(b"\x1b[6n");
        let _ = tty.flush();
        r.bytes += bytes.len() as u64;
        match read_until(tty, b'R', Duration::from_secs(3)) {
            Some(ans) => {
                r.rtt.push(t0.elapsed().as_secs_f64() * 1000.0);
                r.shown += 1;
                let keys = keys_in(&ans);
                if stops(&keys) {
                    // the bytes themselves: a key, or a terminal answer that only looked like one
                    r.error = Some(format!("stopped by {:?}", String::from_utf8_lossy(&ans)));
                    break;
                }
                // anything else the terminal sent is kept for the note: it says what really came back
                if !keys.is_empty() && r.stray.len() < 64 {
                    r.stray.extend_from_slice(&keys);
                }
            }
            None => {
                r.error = Some("the terminal did not answer in 3 s".into());
                break;
            }
        }
        next += frame_gap;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
    r.secs = start.elapsed().as_secs_f64();
    r.cpu = cpu_self() - usage0;
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    r.decoded = decoded.load(Ordering::Relaxed);
    if mode != Mode::Half {
        let _ = tty.write_all(&media::delete(id));
    }
    r
}

/// Half blocks: `▀` with the upper pixel as foreground and the lower as background.
fn halfblocks(rgba: &[u8], w: u32, h: u32, top: u16) -> Vec<u8> {
    let mut s = String::with_capacity((w * h / 2 * 40) as usize);
    let px = |x: u32, y: u32| {
        let i = ((y * w + x) * 4) as usize;
        (rgba[i], rgba[i + 1], rgba[i + 2])
    };
    for row in 0..h / 2 {
        s.push_str(&format!("\x1b[{};1H", top + row as u16));
        for x in 0..w {
            let (a, b) = (px(x, row * 2), px(x, row * 2 + 1));
            s.push_str(&format!("\x1b[38;2;{};{};{};48;2;{};{};{}m▀", a.0, a.1, a.2, b.0, b.1, b.2));
        }
        s.push_str("\x1b[0m");
    }
    s.into_bytes()
}

/// This process's CPU seconds so far (user + system).
fn cpu_self() -> f64 {
    // SAFETY: a zeroed rusage is a valid value for getrusage to fill in
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: getrusage writes one rusage into `u`
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
    let t = |v: libc::timeval| v.tv_sec as f64 + v.tv_usec as f64 / 1e6;
    t(u.ru_utime) + t(u.ru_stime)
}

fn report(runs: &[Run], file: Option<&str>, cell: (u32, u32), fps: u32, secs: u64) -> String {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let mut out = String::new();
    out.push_str(&format!(
        "== lvim-player probe  {}\nTERM={}  zellij={}  kitty={}  ssh={}  cell={}x{} px  target {fps} fps  {secs} s a run  source: {}\n",
        iso_now(),
        env("TERM").unwrap_or_default(),
        env("ZELLIJ").map_or("no", |_| "yes"),
        env("KITTY_WINDOW_ID").map_or("no", |_| "yes"),
        env("SSH_CONNECTION").map_or("no", |_| "yes"),
        cell.0,
        cell.1,
        file.map_or_else(|| format!("testsrc2 1280x720@{fps}"), str::to_string),
    ));
    out.push_str("mode           cells    pixels      fps   p50 ms  p95 ms  KB/frame  cpu %  note\n");
    for r in runs {
        let mut v = r.rtt.clone();
        v.sort_by(f64::total_cmp);
        let q = |p: f64| if v.is_empty() { 0.0 } else { v[((v.len() - 1) as f64 * p) as usize] };
        let fps = if r.secs > 0.0 { r.shown as f64 / r.secs } else { 0.0 };
        let kb = if r.shown > 0 { r.bytes as f64 / r.shown as f64 / 1024.0 } else { 0.0 };
        let cpu = if r.secs > 0.0 { r.cpu / r.secs * 100.0 } else { 0.0 };
        let mut note = match &r.error {
            Some(e) => e.clone(),
            None if r.decoded > r.shown => format!("{} of {} frames shown", r.shown, r.decoded),
            None => String::new(),
        };
        if !r.stray.is_empty() {
            note.push_str(&format!("  extra: {:?}", String::from_utf8_lossy(&r.stray)));
        }
        out.push_str(&format!(
            "{:<14} {:>3}x{:<3}  {:>4}x{:<5} {:>5.1}  {:>6.1}  {:>6.1}  {:>8.1}  {:>5.0}  {note}\n",
            r.mode.name(),
            r.cols,
            r.rows,
            r.px.0,
            r.px.1,
            fps,
            q(0.5),
            q(0.95),
            kb,
            cpu
        ));
    }
    out
}

fn iso_now() -> String {
    Command::new("date").arg("+%F %T").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}
