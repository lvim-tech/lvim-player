//! `lvim-player FILE`: play a sound or a video in the terminal, the keys of the preview.
//!
//! space / p   pause, play          ← / h  back 5 s     → / l  on 5 s
//! ↓ / j / -   quieter              H  back 30 s        L  on 30 s
//! ↑ / k / +   louder               0  from the start   q / Esc  quit
//!
//! The letters work in the Bulgarian phonetic layout too (х л й к п щ). A video is shown through the kitty
//! graphics protocol where the terminal has it (kitty, Ghostty, WezTerm; through Zellij too), in half blocks
//! where it does not or with `--half`. `--fps N` caps the picture's frames a second (60; the video's own rate
//! is the cap below that, and a terminal that is slower gets fewer, never a backlog);
//! `--no-video` plays only the sound. `--serve` is the player for Neovim (src/serve.rs): JSON commands on stdin.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use lvim_fuzzy_ui::{iconimg, media};
use lvim_player::{Frame, Options, Player, State, VideoOptions};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Key {
    Quit,
    Toggle,
    Back(f64),
    On(f64),
    Start,
    Louder,
    Quieter,
}

enum Input {
    Key(Key),
    /// the terminal's answer to the cursor question asked after a frame: it has drawn the frame
    Drawn,
}

#[derive(Clone, Copy, PartialEq)]
enum Picture {
    Kitty,
    Half,
}

/// The kitty image id of the picture (any number not used by the icons of the lvim tools).
const IMAGE: u32 = 0x00A1_B301;
/// The kitty image id of the progress bar: a picture too, so it moves by the pixel, not by the cell.
const BAR: u32 = 0x00A1_B302;

fn main() {
    let mut path = None;
    let mut fps = None;
    let mut half = false;
    let mut want_video = true;
    let mut args = std::env::args_os().skip(1);
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("--fps") => fps = args.next().and_then(|v| v.to_str()?.parse::<f64>().ok()).filter(|f| *f >= 1.0),
            Some("--half") => half = true,
            Some("--no-video") => want_video = false,
            // for Neovim: JSON commands on stdin, the pictures straight to the terminal's device (see `serve`)
            Some("--serve") => {
                lvim_player::serve::run();
                return;
            }
            Some("-h" | "--help") => {
                println!("lvim-player FILE [--fps N] [--half] [--no-video]\nlvim-player --serve   (for Neovim: JSON lines on stdin)");
                return;
            }
            _ => path = Some(PathBuf::from(a)),
        }
    }
    let Some(path) = path else {
        eprintln!("lvim-player FILE [--fps N] [--half] [--no-video]");
        std::process::exit(2);
    };
    let mut tty = match std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty") {
        Ok(t) => t,
        Err(e) => {
            eprintln!("lvim-player: no terminal ({e})");
            std::process::exit(2);
        }
    };
    // the same in Zellij: it keeps up (the speed probe), and a frame is sent only when the one before is drawn
    let fps = fps.unwrap_or(60.0);
    let picture = if half || !kitty_graphics() { Picture::Half } else { Picture::Kitty };
    let has_video = want_video && lvim_player::video::probe(&path).ok().flatten().is_some();

    let _ = crossterm::terminal::enable_raw_mode();
    let cell = if has_video || picture == Picture::Kitty { cell_size(&mut tty) } else { (9, 18) };
    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let mut layout = Layout::new(cols, rows, cell, picture);
    let opts = Options { video: has_video.then_some(VideoOptions { bounds: layout.bounds, fps }), ..Options::default() };
    let player = match Player::open(&path, opts) {
        Ok(p) => p,
        Err(e) => {
            let _ = crossterm::terminal::disable_raw_mode();
            eprintln!("lvim-player: {e}");
            std::process::exit(1);
        }
    };
    let video = player.video_info();
    if let Some(v) = video {
        layout.place(v.width, v.height);
        let _ = tty.write_all(b"\x1b[?1049h\x1b[2J");
        let _ = tty.write_all(layout.placeholders().as_bytes());
    }
    let _ = tty.write_all(b"\x1b[?25l");
    let _ = tty.flush();

    let rx = read_keys(&tty);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut waiting: Option<Instant> = None;
    let mut shown: Vec<Instant> = Vec::new();
    let mut drawn_status = Instant::now() - Duration::from_secs(1);
    let mut last_status = String::new();
    let mut last_bar = (0usize, usize::MAX);
    let mut size_checked = Instant::now();
    'play: loop {
        // keys (and the terminal's answers), a few ms at most: the picture is the clock here
        while let Ok(i) = rx.recv_timeout(Duration::from_millis(if video.is_some() { 3 } else { 15 })) {
            match i {
                Input::Drawn => waiting = None,
                Input::Key(Key::Quit) => break 'play,
                Input::Key(k) => act(&player, k),
            }
        }
        // a terminal that never answers is not waited for more than a second
        if waiting.is_some_and(|t| t.elapsed() > Duration::from_secs(1)) {
            waiting = None;
        }
        if video.is_some() {
            if size_checked.elapsed() > Duration::from_millis(250) {
                size_checked = Instant::now();
                let (c, r) = crossterm::terminal::size().unwrap_or((cols, rows));
                if (c, r) != (layout.cols, layout.rows) {
                    layout = Layout::new(c, r, cell, picture);
                    if let Some(v) = video {
                        layout.place(v.width, v.height);
                    }
                    let _ = tty.write_all(b"\x1b[2J");
                    let _ = tty.write_all(layout.placeholders().as_bytes());
                    player.set_bounds(layout.bounds);
                }
            }
            // one frame at a time in the terminal: the next only when it has drawn this one, the ones due meanwhile
            // skipped
            if waiting.is_none()
                && let Some(f) = player.frame()
            {
                let _ = tty.write_all(&layout.frame(&f));
                let _ = tty.write_all(b"\x1b[6n");
                let _ = tty.flush();
                waiting = Some(Instant::now());
                shown.push(Instant::now());
            }
        }
        // the line looked at about 60 times a second, written only when it changed: the bar moves smoothly and an
        // idle player sends nothing
        if drawn_status.elapsed() > Duration::from_millis(16) {
            drawn_status = Instant::now();
            shown.retain(|t| t.elapsed() < Duration::from_secs(1));
            let s = player.state();
            let pic = player.video_fps().map(|f| format!("  {}/{} fps", shown.len(), f.round()));
            let at = if video.is_some() { format!("\x1b[{};1H", layout.rows) } else { "\r".into() };
            let pixels = picture == Picture::Kitty;
            let (text, room) = status(&name, &s, pic.as_deref().unwrap_or(""), layout.cols as usize, pixels);
            let line = format!("{at}{text}");
            if line != last_status {
                let _ = tty.write_all(line.as_bytes());
                last_status = line;
            }
            if pixels {
                // the bar's picture again only when its filled part grew (or shrank) by a pixel
                let w = room as u32 * cell.0;
                let filled = s.duration.filter(|d| *d > 0.0).map_or(0, |d| ((s.pos / d).clamp(0.0, 1.0) * w as f64).round() as usize);
                if (room, filled) != last_bar && room > 0 {
                    let _ = tty.write_all(&media::transmit_fast(BAR, &bar_image(w, cell.1, filled as u32), w, cell.1, room as u16, 1));
                    last_bar = (room, filled);
                }
            }
            let _ = tty.flush();
            if s.error.is_some() {
                break;
            }
        }
    }
    let s = player.state();
    drop(player);
    let _ = tty.write_all(&media::delete(BAR));
    if video.is_some() {
        let _ = tty.write_all(&media::delete(IMAGE));
        let _ = tty.write_all(b"\x1b[2J\x1b[?1049l");
    } else {
        let _ = tty.write_all(b"\r\x1b[2K");
    }
    let _ = tty.write_all(b"\x1b[0m\x1b[?25h");
    let _ = tty.flush();
    let _ = crossterm::terminal::disable_raw_mode();
    media::cleanup_files();
    if let Some(e) = s.error {
        eprintln!("lvim-player: {e}");
        std::process::exit(1);
    }
}

fn act(p: &Player, k: Key) {
    match k {
        Key::Toggle => p.toggle(),
        Key::Back(s) => p.seek_by(-s),
        Key::On(s) => p.seek_by(s),
        Key::Start => p.seek_to(0.0),
        Key::Louder => p.volume_by(0.05),
        Key::Quieter => p.volume_by(-0.05),
        Key::Quit => {}
    }
}

/// Does the terminal show kitty graphics? By what it says it is: kitty, Ghostty, WezTerm (inside Zellij the
/// variables of the terminal outside are still there).
fn kitty_graphics() -> bool {
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    std::env::var_os("KITTY_WINDOW_ID").is_some()
        || env("TERM").contains("kitty")
        || env("TERM").contains("ghostty")
        || matches!(env("TERM_PROGRAM").as_str(), "ghostty" | "WezTerm")
}

/// Where the picture goes: all the rows but the last (the status), the picture centred in them.
struct Layout {
    cols: u16,
    rows: u16,
    cell: (u32, u32),
    picture: Picture,
    /// the largest picture, in pixels (half blocks: a pixel is half a cell)
    bounds: (u32, u32),
    /// the picture's cells and where they start (0-based)
    size: (u16, u16),
    at: (u16, u16),
}

impl Layout {
    fn new(cols: u16, rows: u16, cell: (u32, u32), picture: Picture) -> Layout {
        let area = (cols.max(1), rows.saturating_sub(1).max(1));
        let bounds = match picture {
            Picture::Kitty => (area.0 as u32 * cell.0, area.1 as u32 * cell.1),
            Picture::Half => (area.0 as u32, area.1 as u32 * 2),
        };
        Layout { cols, rows, cell, picture, bounds, size: area, at: (0, 0) }
    }

    /// The picture of a `w` × `h` video: its cells, centred.
    fn place(&mut self, w: u32, h: u32) {
        let (pw, ph) = lvim_player::video::fit((w, h), self.bounds);
        self.size = match self.picture {
            Picture::Kitty => (((pw / self.cell.0.max(1)) as u16).max(1), ((ph / self.cell.1.max(1)) as u16).max(1)),
            Picture::Half => (pw as u16, (ph / 2) as u16),
        };
        let area = (self.cols, self.rows.saturating_sub(1).max(1));
        self.at = ((area.0.saturating_sub(self.size.0)) / 2, (area.1.saturating_sub(self.size.1)) / 2);
    }

    /// The cells the kitty picture shows through (Unicode placeholders in the image's colour), once per layout.
    fn placeholders(&self) -> String {
        if self.picture != Picture::Kitty {
            return String::new();
        }
        let crossterm::style::Color::Rgb { r, g, b } = iconimg::id_color(IMAGE) else { return String::new() };
        let mut s = String::new();
        let mark = |i: u16| char::from_u32(iconimg::DIACRITICS.get(i as usize).copied().unwrap_or(0x305)).unwrap_or('\u{305}');
        for y in 0..self.size.1 {
            s.push_str(&format!("\x1b[{};{}H\x1b[38;2;{r};{g};{b}m", self.at.1 + y + 1, self.at.0 + 1));
            for x in 0..self.size.0 {
                s.push('\u{10EEEE}');
                s.push(mark(y));
                s.push(mark(x));
            }
        }
        s.push_str("\x1b[0m");
        s
    }

    fn frame(&self, f: &Frame) -> Vec<u8> {
        match self.picture {
            Picture::Kitty => media::transmit_fast(IMAGE, &f.rgba, f.w, f.h, self.size.0, self.size.1),
            Picture::Half => halfblocks(f, self.at),
        }
    }
}

/// Two pixels a cell: the upper the foreground of ▀, the lower its background.
fn halfblocks(f: &Frame, at: (u16, u16)) -> Vec<u8> {
    let px = |x: u32, y: u32| {
        let i = ((y.min(f.h - 1) * f.w + x) * 4) as usize;
        (f.rgba[i], f.rgba[i + 1], f.rgba[i + 2])
    };
    let mut s = String::with_capacity((f.w * f.h / 2 * 40) as usize);
    for row in 0..f.h.div_ceil(2) {
        s.push_str(&format!("\x1b[{};{}H", at.1 as u32 + row + 1, at.0 + 1));
        for x in 0..f.w {
            let (a, b) = (px(x, row * 2), px(x, row * 2 + 1));
            s.push_str(&format!("\x1b[38;2;{};{};{};48;2;{};{};{}m▀", a.0, a.1, a.2, b.0, b.1, b.2));
        }
        s.push_str("\x1b[0m");
    }
    s.into_bytes()
}

/// The keys, on a thread of their own: the bytes of the terminal read as they come, the answers to the cursor
/// question told apart from keys.
fn read_keys(tty: &std::fs::File) -> mpsc::Receiver<Input> {
    let (tx, rx) = mpsc::channel();
    let mut tty = tty.try_clone().expect("the terminal");
    std::thread::spawn(move || {
        let mut buf = [0u8; 256];
        loop {
            let Ok(n) = tty.read(&mut buf) else { return };
            if n == 0 {
                return;
            }
            for i in parse(&buf[..n]) {
                if tx.send(i).is_err() {
                    return;
                }
            }
        }
    });
    rx
}

/// What a read of the terminal holds: keys, and the answers `ESC [ row ; col R`. Escape sequences that are
/// neither (a kitty answer, a key not used) are skipped whole; a lone ESC is the Esc key.
fn parse(bytes: &[u8]) -> Vec<Input> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            match bytes.get(i + 1) {
                None => {
                    out.push(Input::Key(Key::Quit));
                    i += 1;
                }
                Some(b'[') => {
                    let mut j = i + 2;
                    while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                        j += 1;
                    }
                    let fin = bytes.get(j).copied();
                    let params = &bytes[i + 2..j.min(bytes.len())];
                    match fin {
                        Some(b'R') => out.push(Input::Drawn),
                        Some(b'A') if params.is_empty() => out.push(Input::Key(Key::Louder)),
                        Some(b'B') if params.is_empty() => out.push(Input::Key(Key::Quieter)),
                        Some(b'C') if params.is_empty() => out.push(Input::Key(Key::On(5.0))),
                        Some(b'D') if params.is_empty() => out.push(Input::Key(Key::Back(5.0))),
                        _ => {}
                    }
                    i = j + 1;
                }
                Some(b'_') => {
                    // an APC (a kitty graphics answer), to its ESC \
                    let mut j = i + 2;
                    while j + 1 < bytes.len() && !(bytes[j] == 0x1b && bytes[j + 1] == b'\\') {
                        j += 1;
                    }
                    i = j + 2;
                }
                Some(_) => i += 2,
            }
            continue;
        }
        // one character (UTF-8)
        let len = match b {
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            _ => 1,
        };
        let ch = std::str::from_utf8(&bytes[i..(i + len).min(bytes.len())]).ok().and_then(|s| s.chars().next());
        i += len;
        let key = match ch {
            Some('q' | 'Q' | 'щ' | 'Щ' | '\u{3}') => Key::Quit,
            Some(' ' | 'p' | 'п') => Key::Toggle,
            Some('h' | 'х') => Key::Back(5.0),
            Some('l' | 'л') => Key::On(5.0),
            Some('H' | 'Х') => Key::Back(30.0),
            Some('L' | 'Л') => Key::On(30.0),
            Some('0') => Key::Start,
            Some('k' | 'к' | '+' | '=') => Key::Louder,
            Some('j' | 'й' | '-') => Key::Quieter,
            _ => continue,
        };
        out.push(Input::Key(key));
    }
    out
}

/// The pixels of a cell: from the terminal's size in pixels, or by asking it (Zellij gives no pixels).
fn cell_size(tty: &mut std::fs::File) -> (u32, u32) {
    // SAFETY: a zeroed winsize is a valid value for the ioctl to fill in
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: TIOCGWINSZ writes one winsize into `ws`
    let ok = unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) } == 0;
    if ok && ws.ws_xpixel > 0 && ws.ws_ypixel > 0 && ws.ws_col > 0 && ws.ws_row > 0 {
        return ((ws.ws_xpixel / ws.ws_col) as u32, (ws.ws_ypixel / ws.ws_row) as u32);
    }
    let _ = tty.write_all(b"\x1b[16t");
    let _ = tty.flush();
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut got = Vec::new();
    let mut b = [0u8; 64];
    while Instant::now() < deadline && !got.contains(&b't') {
        let mut pfd = libc::pollfd { fd: tty.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd
        if unsafe { libc::poll(&mut pfd, 1, 50) } > 0
            && let Ok(k) = tty.read(&mut b)
        {
            got.extend_from_slice(&b[..k]);
        }
    }
    let s = String::from_utf8_lossy(&got);
    let nums: Vec<u32> = s.trim_start_matches(|c: char| !c.is_ascii_digit()).trim_end_matches('t').split(';').filter_map(|n| n.parse().ok()).collect();
    if nums.len() == 3 && nums[0] == 6 && nums[1] > 0 && nums[2] > 0 { (nums[2], nums[1]) } else { (9, 18) }
}

fn clock(s: f64) -> String {
    let s = s.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// The status line, and how many cells its bar takes. With `pixels` the bar is the cells the bar's picture shows
/// through ([`bar_image`]); without, a line of half cells.
fn status(name: &str, s: &State, pic: &str, cols: usize, pixels: bool) -> (String, usize) {
    let mark = if s.ended {
        "■"
    } else if s.paused {
        "‖"
    } else {
        "▶"
    };
    let time = match s.duration {
        Some(d) => format!("{} / {}", clock(s.pos), clock(d)),
        None => clock(s.pos),
    };
    let sound = if s.engine == "none" { "no sound".to_string() } else { format!("{} {} Hz {}ch", s.engine, s.rate, s.channels) };
    let right = format!("  {time}  vol {:>3}%  {sound}{pic}", (s.volume * 100.0).round());
    // the name first (up to 40 columns), the bar takes what the name and the numbers leave
    let free = cols.saturating_sub(right.chars().count() + 4);
    let name: String = name.chars().take(40.min(free.saturating_sub(10))).collect();
    let room = free.saturating_sub(name.chars().count());
    if pixels {
        let crossterm::style::Color::Rgb { r, g, b } = iconimg::id_color(BAR) else { unreachable!("an id colour is RGB") };
        let dia = |i: usize| char::from_u32(iconimg::DIACRITICS.get(i).copied().unwrap_or(0x305)).unwrap_or('\u{305}');
        let mut bar = format!("\x1b[38;2;{r};{g};{b}m");
        for x in 0..room {
            bar.push('\u{10EEEE}');
            bar.push(dia(0));
            bar.push(dia(x));
        }
        bar.push_str("\x1b[0m");
        return (format!("\x1b[2K{mark} {name} {bar}{right}"), room);
    }
    // in half cells: a whole cell is ━, the half at the head ╸
    let halves = s.duration.filter(|d| *d > 0.0).map_or(0, |d| ((s.pos / d).clamp(0.0, 1.0) * room as f64 * 2.0).round() as usize);
    let (full, half) = (halves / 2, halves % 2);
    let head = if half == 1 { "\x1b[36m╸\x1b[90m" } else { "" };
    let rest = room.saturating_sub(full + half);
    let bar = format!("\x1b[36m{}{head}\x1b[90m{}\x1b[0m", "━".repeat(full), "─".repeat(rest));
    (format!("\x1b[2K{mark} {name} {bar}{right}"), room)
}

/// The progress bar as a picture, `w` × `h` on a clear ground: the played part a thick cyan line, the rest a thin
/// grey one, both through the middle of the row.
fn bar_image(w: u32, h: u32, filled: u32) -> Vec<u8> {
    let mut px = vec![0u8; (w * h * 4) as usize];
    let thick = (h / 8).max(2);
    let thin = (h / 18).max(1);
    let mid = h / 2;
    for y in 0..h {
        for x in 0..w {
            let played = x < filled;
            let half = if played { thick } else { thin };
            // the band, centred on the middle row
            if y + half / 2 >= mid && y < mid + half.div_ceil(2) {
                let c: [u8; 4] = if played { [0x56, 0xb6, 0xc2, 0xff] } else { [0x5c, 0x63, 0x70, 0xff] };
                let i = ((y * w + x) * 4) as usize;
                px[i..i + 4].copy_from_slice(&c);
            }
        }
    }
    px
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(b: &[u8]) -> Vec<Key> {
        parse(b).into_iter().filter_map(|i| if let Input::Key(k) = i { Some(k) } else { None }).collect()
    }

    #[test]
    fn keys_in_both_layouts_and_answers_apart() {
        assert_eq!(
            keys(b" hlHL0jk+-q"),
            [
                Key::Toggle,
                Key::Back(5.0),
                Key::On(5.0),
                Key::Back(30.0),
                Key::On(30.0),
                Key::Start,
                Key::Quieter,
                Key::Louder,
                Key::Louder,
                Key::Quieter,
                Key::Quit
            ]
        );
        assert_eq!(keys("хлпщ".as_bytes()), [Key::Back(5.0), Key::On(5.0), Key::Toggle, Key::Quit]);
        assert_eq!(keys(b"\x1b[A\x1b[B\x1b[C\x1b[D"), [Key::Louder, Key::Quieter, Key::On(5.0), Key::Back(5.0)]);
        // the cursor answers are not keys, a kitty answer and other keys are nothing
        let all = parse(b"\x1b[14;41R\x1b_Gi=1;OK\x1b\\\x1b[1;5C,");
        assert_eq!(all.len(), 1);
        assert!(matches!(all[0], Input::Drawn));
        // a lone ESC is Esc
        assert_eq!(keys(b"\x1b"), [Key::Quit]);
    }
}
