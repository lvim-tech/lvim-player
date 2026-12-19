//! `lvim-player --serve`: the player for a program that has the terminal and cannot be handed it — Neovim. It
//! plays the sound, and sends the pictures (the video's frames, the played line of the bar) to the terminal's
//! device itself, as lvim-image does from Neovim (`/dev/pts/N`, kitty graphics, placed virtually); the program
//! only lays the placeholder cells where they show, and draws the rest of the bar from the state it is told.
//!
//! In (one JSON object a line, on stdin):
//!
//! - `{"cmd":"open","path":P,"tty":DEV,"cols":C,"rows":R,"cell":[W,H],"image":ID,"bar":ID,"bar_cols":N,
//!   "paused":B,"volume":V,"colors":{…}}` — play P in an area of C × R cells (the picture keeps its shape inside
//!   it), its frames as image ID, the played line (N cells wide) as image `bar`; the colours are `#rrggbb`:
//!   `played`, `rest` (the line), and `text`, `dim`, `panel`, `key_fg`, `key_bg` (the whole-screen bar);
//!   `"output":"silent"` plays no sound (tests), `"frames":false` sends no pictures (a terminal that shows none: the
//!   whole screen still works)
//! - `{"cmd":"resize","cols":C,"rows":R,"bar_cols":N}`
//! - `{"cmd":"act","act":"toggle"|"seek"|"start"|"volume"|"stop"|"fullscreen","n":X}` — seek by X seconds,
//!   the volume by X (of 1)
//! - `{"cmd":"quit"}` (or the end of stdin)
//!
//! Out (on stdout): `{"event":"opened","video":B,"cols":C,"rows":R}` (the picture's cells, centred in the area
//! by the program), `{"event":"state","pos":…,"duration":…,"paused":…,"volume":…,"ended":…,"fullscreen":…}`
//! when it changes (the time by tenths), `{"event":"shown"}` once the first picture is on the terminal (the
//! program can keep what it showed there till then), `{"event":"error","message":…}`, `{"event":"stopped"}`.

use std::fs::File;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use lvim_fuzzy_ui::media;
use serde_json::{Value, json};

use crate::fullscreen::{self, Colors, Fullscreen};
use crate::{Frame, Options, Player, VideoOptions, video};

/// `#rrggbb` (or `rrggbb`), else `or`.
fn hex(v: &Value, or: [u8; 3]) -> [u8; 3] {
    let Some(s) = v.as_str() else { return or };
    let s = s.trim_start_matches('#');
    let p = |i: usize| u8::from_str_radix(s.get(i..i + 2)?, 16).ok();
    match (s.len(), p(0), p(2), p(4)) {
        (6, Some(r), Some(g), Some(b)) => [r, g, b],
        _ => or,
    }
}

fn colors_of(v: &Value) -> Colors {
    let d = Colors::default();
    Colors {
        text: hex(&v["text"], d.text),
        dim: hex(&v["dim"], d.dim),
        played: hex(&v["played"], d.played),
        rest: hex(&v["rest"], d.rest),
        panel: hex(&v["panel"], d.panel),
        key_fg: hex(&v["key_fg"], d.key_fg),
        key_bg: hex(&v["key_bg"], d.key_bg),
    }
}

/// The picture's cells in an area of `cols` × `rows`: the video's shape, as large as it goes.
pub fn picture_cells(video: (u32, u32), cols: u16, rows: u16, cell: (u32, u32)) -> (u16, u16) {
    let (pw, ph) = video::fit(video, (cols as u32 * cell.0, rows as u32 * cell.1));
    (((pw / cell.0.max(1)) as u16).clamp(1, cols.max(1)), ((ph / cell.1.max(1)) as u16).clamp(1, rows.max(1)))
}

/// One file being played for the program.
struct Session {
    player: Player,
    tty: File,
    path: PathBuf,
    cell: (u32, u32),
    area: (u16, u16),
    /// the picture's cells (none: a sound)
    pic: Option<(u16, u16)>,
    /// the frames go to the terminal (false where it shows no pictures: the whole screen only)
    frames: bool,
    image: u32,
    bar: u32,
    bar_cols: u16,
    /// the played pixels and the width the bar's picture was sent with
    bar_sent: Option<(u32, u32)>,
    colors: Colors,
    /// the last frame sent, for a new size of the cells (while paused no new one comes)
    last: Option<Frame>,
    said: Value,
    fs: Option<Fullscreen>,
}

impl Session {
    fn send(&mut self, bytes: &[u8]) {
        // one write a picture: with `t=t` a few dozen bytes, so it does not mix with what Neovim writes
        let _ = self.tty.write_all(bytes);
        let _ = self.tty.flush();
    }

    fn place(&mut self) -> Option<(u16, u16)> {
        let info = self.player.video_info()?;
        let cells = picture_cells((info.width, info.height), self.area.0, self.area.1, self.cell);
        self.player.set_bounds((self.area.0 as u32 * self.cell.0, self.area.1 as u32 * self.cell.1));
        Some(cells)
    }

    fn frame_bytes(&self, f: &Frame, (cols, rows): (u16, u16)) -> Vec<u8> {
        media::transmit_fast(self.image, &f.rgba, f.w, f.h, cols, rows)
    }

    /// The bar's line as a picture, when its played part moved by a pixel.
    fn bar_bytes(&mut self) -> Option<Vec<u8>> {
        let w = self.bar_cols as u32 * self.cell.0;
        if w == 0 {
            return None;
        }
        let s = self.player.state();
        let f = s.duration.filter(|d| *d > 0.0).map_or(0.0, |d| (s.pos / d).clamp(0.0, 1.0));
        let filled = (f * w as f64).round() as u32;
        if self.bar_sent == Some((filled, w)) {
            return None;
        }
        self.bar_sent = Some((filled, w));
        let px = crate::view::bar_image(w, self.cell.1, filled, (self.colors.played, self.colors.rest));
        Some(media::transmit_fast(self.bar, &px, w, self.cell.1, self.bar_cols, 1))
    }

    fn state_json(&self) -> Value {
        let s = self.player.state();
        json!({
            "event": "state",
            "pos": (s.pos * 10.0).round() / 10.0,
            "duration": s.duration,
            "paused": s.paused,
            "volume": (s.volume as f64 * 100.0).round() / 100.0,
            "ended": s.ended,
            "fullscreen": self.fs.is_some(),
            "error": s.error,
        })
    }

    fn fullscreen(&mut self) -> Result<(), String> {
        if self.fs.is_some() || self.pic.is_none() {
            return Ok(());
        }
        let s = self.player.state();
        let keys = vec![("space", "play"), ("h / l", "∓5 s"), ("H / L", "∓30 s"), ("j / k", "volume"), ("0", "start"), ("f", "back"), ("x", "stop")];
        let start = fullscreen::Start {
            program: "mpv",
            path: &self.path,
            pos: s.pos,
            paused: s.paused || s.ended,
            volume: s.volume,
            colors: self.colors,
            keys,
            extra: Vec::new(),
        };
        let fs = Fullscreen::open(start)?;
        self.player.pause();
        self.fs = Some(fs);
        Ok(())
    }

    fn clear(&mut self) {
        let mut b = media::delete(self.image);
        b.extend(media::delete(self.bar));
        self.send(&b);
    }
}

fn out(v: &Value) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{v}");
    let _ = o.flush();
}

fn open(m: &Value) -> Result<Session, String> {
    let path = PathBuf::from(m["path"].as_str().ok_or("open: no path")?);
    let tty_path = m["tty"].as_str().ok_or("open: no tty")?;
    let tty = std::fs::OpenOptions::new().write(true).open(tty_path).map_err(|e| format!("{tty_path}: {e}"))?;
    let n = |k: &str, d: u64| m[k].as_u64().unwrap_or(d);
    let cell = (m["cell"][0].as_u64().unwrap_or(10).max(1) as u32, m["cell"][1].as_u64().unwrap_or(20).max(1) as u32);
    let area = (n("cols", 40).max(1) as u16, n("rows", 10).max(1) as u16);
    let bounds = (area.0 as u32 * cell.0, area.1 as u32 * cell.1);
    let opts = Options {
        volume: m["volume"].as_f64().unwrap_or(0.8) as f32,
        paused: m["paused"].as_bool().unwrap_or(false),
        video: Some(VideoOptions { bounds, fps: 60.0 }),
        // `"output":"silent"`: no sound, in real time (the tests)
        output: if m["output"] == "silent" { crate::Output::Null { rate: 48_000, realtime: true } } else { crate::Output::Device },
        ..Options::default()
    };
    let player = Player::open(&path, opts)?;
    let mut s = Session {
        player,
        tty,
        path,
        cell,
        area,
        pic: None,
        frames: m["frames"].as_bool().unwrap_or(true),
        image: n("image", 0x00A1_C001) as u32,
        bar: n("bar", 0x00A1_C002) as u32,
        bar_cols: n("bar_cols", 0) as u16,
        bar_sent: None,
        colors: colors_of(&m["colors"]),
        last: None,
        said: Value::Null,
        fs: None,
    };
    s.pic = s.place();
    Ok(s)
}

/// Serve until stdin ends or `quit`.
pub fn run() {
    let (tx, rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let v = match serde_json::from_str::<Value>(&line) {
                Ok(v) => v,
                Err(e) => json!({"cmd": "bad", "error": e.to_string()}),
            };
            if tx.send(v).is_err() {
                break;
            }
        }
        let _ = tx.send(json!({"cmd": "quit"}));
    });
    let mut s: Option<Session> = None;
    loop {
        // often while a picture plays, seldom while it waits
        let wait = match &s {
            Some(x) if x.fs.is_some() => Duration::from_millis(100),
            Some(x) if !x.player.state().paused && !x.player.state().ended => Duration::from_millis(if x.pic.is_some() { 8 } else { 50 }),
            Some(_) => Duration::from_millis(60),
            None => Duration::from_secs(3600),
        };
        let msg = match rx.recv_timeout(wait) {
            Ok(m) => Some(m),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if let Some(m) = msg {
            match m["cmd"].as_str().unwrap_or("") {
                "open" => {
                    if let Some(mut old) = s.take() {
                        old.clear();
                    }
                    match open(&m) {
                        Ok(x) => {
                            out(&json!({"event": "opened", "video": x.pic.is_some(), "cols": x.pic.map(|p| p.0), "rows": x.pic.map(|p| p.1)}));
                            s = Some(x);
                        }
                        Err(e) => out(&json!({"event": "error", "message": e})),
                    }
                }
                "resize" => {
                    if let Some(x) = s.as_mut() {
                        let n = |k: &str, d: u16| m[k].as_u64().map_or(d, |v| v as u16);
                        x.area = (n("cols", x.area.0).max(1), n("rows", x.area.1).max(1));
                        x.bar_cols = n("bar_cols", x.bar_cols);
                        x.bar_sent = None;
                        let pic = x.place();
                        if pic != x.pic {
                            x.pic = pic;
                            // the picture kitty has goes to the new cells at once
                            if let (Some(p), Some(f)) = (pic, x.last.clone()) {
                                let b = x.frame_bytes(&f, p);
                                x.send(&b);
                            }
                            out(&json!({"event": "opened", "video": pic.is_some(), "cols": pic.map(|p| p.0), "rows": pic.map(|p| p.1)}));
                        }
                    }
                }
                "act" => {
                    let n = m["n"].as_f64().unwrap_or(0.0);
                    let mut stop = false;
                    if let Some(x) = s.as_mut() {
                        if x.fs.is_some() {
                            // the window has the keys; here only a stop
                            stop = m["act"] == "stop";
                        } else {
                            match m["act"].as_str().unwrap_or("") {
                                "toggle" => x.player.toggle(),
                                "seek" => x.player.seek_by(n),
                                "start" => x.player.seek_to(0.0),
                                "volume" => x.player.volume_by(n as f32),
                                "stop" => stop = true,
                                "fullscreen" => {
                                    if let Err(e) = x.fullscreen() {
                                        out(&json!({"event": "error", "message": e}));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    if stop && let Some(mut x) = s.take() {
                        x.clear();
                        out(&json!({"event": "stopped"}));
                    }
                }
                "quit" => break,
                "bad" => out(&json!({"event": "error", "message": m["error"]})),
                _ => {}
            }
        }
        let Some(x) = s.as_mut() else { continue };
        // the whole-screen window closed: on from where it was
        if let Some(o) = x.fs.as_ref().and_then(|f| f.done()) {
            x.fs = None;
            if let Some(e) = o.error {
                out(&json!({"event": "error", "message": e}));
            } else if o.stopped {
                x.clear();
                s = None;
                out(&json!({"event": "stopped"}));
                continue;
            } else {
                x.player.set_volume(o.volume);
                if o.playing {
                    x.player.play()
                } else {
                    x.player.pause()
                }
                x.player.seek_to(o.pos);
            }
        }
        if x.fs.is_none() {
            if let (Some(f), Some(p), true) = (x.player.frame(), x.pic, x.frames) {
                let b = x.frame_bytes(&f, p);
                x.send(&b);
                // the first picture is on the terminal: the program may show its cells now (it kept its preview till then)
                if x.last.is_none() {
                    out(&json!({"event": "shown"}));
                }
                x.last = Some(f);
            }
            if let Some(b) = x.bar_bytes() {
                x.send(&b);
            }
        }
        let st = x.state_json();
        if st != x.said {
            out(&st);
            x.said = st;
        }
    }
    if let Some(mut x) = s.take() {
        x.clear();
    }
    media::cleanup_files();
}
