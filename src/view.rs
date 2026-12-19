//! The player inside a tool's preview (lvc, lfz): the picture, a status row with its bar, the keys — drawn on the
//! tool's canvas with the tool's look, the same in every tool.
//!
//! A host keeps one [`View`]. It draws the view where its preview is ([`View::draw_picture`] for a video,
//! [`View::draw_status`] for the row under it), calls [`View::tick`] when [`View::wake_in`] says, writes the bytes
//! it returns straight to the terminal (a new frame, a longer bar: the cells showing them do not change, so the
//! canvas is not drawn again for them) and redraws only when the tick says the text changed.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use crossterm::style::Color;
use lvim_fuzzy_ui::canvas::{Canvas, Rect, str_width};
use lvim_fuzzy_ui::lvim::Look;
use lvim_fuzzy_ui::theme::Style;
use lvim_fuzzy_ui::{iconimg, media};

use crate::{Frame, Options, Player, VideoOptions};

/// What a key does to the player.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Act {
    Toggle,
    /// seconds, back when negative
    Seek(f64),
    Start,
    /// by this much of the whole
    Volume(f32),
    Stop,
    /// the video on the whole screen in a window of its own (mpv's engine, our bar)
    Fullscreen,
}

/// The keys of the player, the same in every tool (the letters in the Bulgarian phonetic layout too).
pub fn act_for(k: &KeyEvent) -> Option<Act> {
    if k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
        return None;
    }
    Some(match k.code {
        KeyCode::Char(' ' | 'p' | 'п') => Act::Toggle,
        KeyCode::Left | KeyCode::Char('h' | 'х') => Act::Seek(-5.0),
        KeyCode::Right | KeyCode::Char('l' | 'л') => Act::Seek(5.0),
        KeyCode::Char('H' | 'Х') => Act::Seek(-30.0),
        KeyCode::Char('L' | 'Л') => Act::Seek(30.0),
        KeyCode::Char('0') => Act::Start,
        KeyCode::Up | KeyCode::Char('k' | 'к' | '+' | '=') => Act::Volume(0.05),
        KeyCode::Down | KeyCode::Char('j' | 'й' | '-') => Act::Volume(-0.05),
        KeyCode::Char('x' | 'ь' | 's' | 'с') => Act::Stop,
        KeyCode::Char('f' | 'ф') => Act::Fullscreen,
        _ => return None,
    })
}

/// The keys and what they do, for a tool's footer or help.
pub const KEYS: &[(&str, &str)] =
    &[("space", "pause"), ("h / l", "∓5 s"), ("H / L", "∓30 s"), ("j / k", "volume"), ("0", "start"), ("f", "full screen"), ("x", "stop"), ("Esc", "close")];

/// What a tick asks of the host.
#[derive(Default)]
pub struct Tick {
    /// to write to the terminal as they are, now
    pub raw: Vec<u8>,
    /// the canvas changed (the time, the state, a half-block frame): draw it again
    pub redraw: bool,
}

/// How the view plays.
#[derive(Clone, Debug)]
pub struct Settings {
    pub volume: f32,
    /// at most this many frames a second
    pub fps: f64,
    /// kitty reads each picture from a temporary file (fast) instead of its bytes through the terminal
    pub transfer_file: bool,
    /// the program whose engine shows a video on the whole screen (`f`)
    pub fullscreen: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { volume: 0.8, fps: 60.0, transfer_file: true, fullscreen: "mpv".into() }
    }
}

/// Where the last draw put things, for the ticks between draws.
#[derive(Clone, Copy, PartialEq)]
struct Placed {
    /// the picture's cells
    pic: Option<Rect>,
    /// the bar's cells (one row)
    bar: Option<Rect>,
}

pub struct View {
    player: Option<Player>,
    path: Option<PathBuf>,
    error: Option<String>,
    settings: Settings,
    /// kitty images: the picture and the bar
    img: Option<u32>,
    bar_img: Option<u32>,
    placed: Placed,
    /// the largest picture asked of the player, in its pixels
    bounds: Option<(u32, u32)>,
    /// the last frame, for half blocks (drawn into the canvas)
    half: Option<Frame>,
    /// the picture kitty has, for a new size of the cells it is shown in: sent again at once (while paused no new
    /// frame comes, and kitty would show the old size in the corner of the new place)
    last: Option<Frame>,
    /// the bar's filled pixels sent last (kitty), and its width
    bar_sent: Option<(u32, u32)>,
    /// what the status row said at the last draw: a tick that would say something else asks for a redraw
    said: String,
    /// the bar's colours from the tool's look: (played, the rest)
    colors: ([u8; 3], [u8; 3]),
    /// the whole-screen window, while it is open; the tool's player waits, paused
    fs: Option<crate::fullscreen::Fullscreen>,
    /// the tool's colours for that window's bar
    fs_colors: crate::fullscreen::Colors,
}

impl Default for View {
    fn default() -> Self {
        View::new(Settings::default())
    }
}

/// The cell's pixels, as the tool measured them.
fn cell() -> (u32, u32) {
    match iconimg::cell_size() {
        (0, _) | (_, 0) => (10, 20),
        c => c,
    }
}

/// The picture's largest size in `area`: pixels for kitty, half blocks (a cell is 1 × 2) otherwise.
fn bounds_of(area: Rect) -> (u32, u32) {
    if iconimg::placeholders() {
        let c = cell();
        (area.w as u32 * c.0, area.h as u32 * c.1)
    } else {
        (area.w as u32, area.h as u32 * 2)
    }
}

fn clock(s: f64) -> String {
    let s = s.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

fn rgb(c: Option<Color>, or: [u8; 3]) -> [u8; 3] {
    match c {
        Some(Color::Rgb { r, g, b }) => [r, g, b],
        _ => or,
    }
}

impl View {
    pub fn new(settings: Settings) -> View {
        View {
            player: None,
            path: None,
            error: None,
            settings,
            img: None,
            bar_img: None,
            placed: Placed { pic: None, bar: None },
            bounds: None,
            half: None,
            last: None,
            bar_sent: None,
            said: String::new(),
            colors: ([0x56, 0xb6, 0xc2], [0x5c, 0x63, 0x70]),
            fs: None,
            fs_colors: crate::fullscreen::Colors::default(),
        }
    }

    /// Play `path` (or open it `paused`, on its first picture); `area` is where its picture will be (the preview's
    /// inner part), for the size of the first frames. What it was playing stops. An error is kept and shown in the
    /// status row.
    pub fn start(&mut self, path: &Path, area: Rect, paused: bool) {
        self.stop();
        self.path = Some(path.to_path_buf());
        let bounds = bounds_of(Rect { h: area.h.saturating_sub(1), ..area });
        let opts = Options {
            volume: self.settings.volume,
            paused,
            video: Some(VideoOptions { bounds: (bounds.0.max(1), bounds.1.max(1)), fps: self.settings.fps }),
            ..Options::default()
        };
        match Player::open(path, opts) {
            Ok(p) => {
                self.bounds = Some(bounds);
                self.player = Some(p);
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// Stop, and take the pictures off the terminal.
    pub fn stop(&mut self) {
        if let Some(p) = &self.player {
            self.settings.volume = p.state().volume;
        }
        self.player = None;
        self.path = None;
        self.error = None;
        self.half = None;
        self.last = None;
        self.bounds = None;
        self.bar_sent = None;
        self.placed = Placed { pic: None, bar: None };
        for id in [self.img.take(), self.bar_img.take()].into_iter().flatten() {
            iconimg::push_pending(&media::delete(id));
            iconimg::drop_media_id(id);
        }
    }

    /// The file it plays (or failed to): the host shows the view for it.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The keys for a tool's footer, as [`KEYS`], with Space's label what it does NOW: play when it is paused or at
    /// the end, pause while it plays.
    pub fn keys(&self) -> Vec<(&'static str, &'static str)> {
        let toggle = if self.idle() { "play" } else { "pause" };
        // the whole screen is for a picture
        let picture = self.has_picture();
        KEYS.iter().filter(|(k, _)| picture || *k != "f").map(|&(k, l)| if k == "space" { (k, toggle) } else { (k, l) }).collect()
    }

    /// It is open but not playing (paused, or played to the end).
    pub fn idle(&self) -> bool {
        self.player.as_ref().is_none_or(|p| {
            let s = p.state();
            s.paused || s.ended
        })
    }

    /// It has a picture to show (a video), not only sound.
    pub fn has_picture(&self) -> bool {
        self.player.as_ref().is_some_and(|p| p.video_info().is_some())
    }

    /// Its first picture is here (or it has none to wait for): till then the host keeps what its preview showed, so
    /// the place is never blank while the player starts.
    pub fn ready(&self) -> bool {
        !self.has_picture() || self.last.is_some() || self.half.is_some()
    }

    pub fn act(&mut self, a: Act) {
        // while the window is open its keys are in it; here only a stop
        if self.fs.is_some() && a != Act::Stop {
            return;
        }
        if self.player.is_some() {
            // a note of the last key (full screen could not open) goes with the next one
            self.error = None;
        }
        let Some(p) = &self.player else {
            if a == Act::Stop {
                self.stop();
            }
            return;
        };
        match a {
            Act::Toggle => p.toggle(),
            Act::Seek(s) => p.seek_by(s),
            Act::Start => p.seek_to(0.0),
            Act::Volume(d) => {
                p.volume_by(d);
                self.settings.volume = p.state().volume;
            }
            Act::Stop => self.stop(),
            Act::Fullscreen => self.fullscreen(),
        }
    }

    /// The video on the whole screen: the player here pauses, the window goes on from the same place and comes back
    /// to it.
    fn fullscreen(&mut self) {
        let (Some(p), Some(path)) = (&self.player, &self.path) else { return };
        if p.video_info().is_none() {
            return;
        }
        let s = p.state();
        let keys: Vec<(&'static str, &'static str)> =
            self.keys().into_iter().filter(|(k, _)| *k != "Esc").map(|(k, l)| if k == "f" { (k, "back") } else { (k, l) }).collect();
        let start = crate::fullscreen::Start {
            program: &self.settings.fullscreen,
            path,
            pos: s.pos,
            paused: s.paused || s.ended,
            volume: s.volume,
            colors: self.fs_colors,
            keys,
            extra: Vec::new(),
        };
        match crate::fullscreen::Fullscreen::open(start) {
            Ok(fs) => {
                p.pause();
                self.fs = Some(fs);
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// How soon the next tick is wanted: often while it plays, never while there is nothing to play.
    pub fn wake_in(&self) -> Option<Duration> {
        if self.fs.is_some() {
            return Some(Duration::from_millis(100));
        }
        let p = self.player.as_ref()?;
        let s = p.state();
        if s.ended && !self.has_picture() {
            return None;
        }
        // a paused video still takes the picture of a seek; the bar of a playing one moves by the pixel
        Some(Duration::from_millis(match (self.has_picture(), s.paused) {
            (true, false) => 8,
            (true, true) => 30,
            (false, false) => 16,
            (false, true) => 250,
        }))
    }

    /// What has changed since the last draw: a new frame and a longer bar go out as bytes, a new text asks for a
    /// redraw.
    pub fn tick(&mut self) -> Tick {
        let mut t = Tick::default();
        // the whole-screen window closed: on from where it was
        if let Some(o) = self.fs.as_ref().and_then(|f| f.done()) {
            self.fs = None;
            t.redraw = true;
            if let Some(e) = o.error {
                self.error = Some(e);
            } else if o.stopped {
                self.stop();
                return t;
            } else if let Some(p) = &self.player {
                p.set_volume(o.volume);
                self.settings.volume = o.volume;
                // play (or pause) first: a play at the end would seek to the start, the seek after it wins
                if o.playing {
                    p.play()
                } else {
                    p.pause()
                }
                p.seek_to(o.pos);
            }
        }
        if self.fs.is_some() {
            return t;
        }
        let Some(p) = &self.player else { return t };
        if let Some(f) = p.frame() {
            match (self.placed.pic, iconimg::placeholders()) {
                (Some(r), true) => {
                    let id = *self.img.get_or_insert_with(iconimg::new_media_id);
                    let bytes = if self.settings.transfer_file {
                        media::transmit_fast(id, &f.rgba, f.w, f.h, r.w, r.h)
                    } else {
                        media::transmit(id, &f.rgba, f.w, f.h, r.w, r.h)
                    };
                    t.raw.extend_from_slice(&bytes);
                    self.last = Some(f);
                }
                // the first picture, before the host placed it (it shows the preview till then): kept, the draw sends it
                (None, true) => {
                    self.last = Some(f);
                    t.redraw = true;
                }
                _ => {
                    self.half = Some(f);
                    t.redraw = true;
                }
            }
        }
        if let Some(b) = self.bar_bytes() {
            t.raw.extend_from_slice(&b);
        }
        if self.status_text(self.placed.bar.map_or(0, |r| r.w)).0 != self.said {
            t.redraw = true;
        }
        t
    }

    /// The picture of a video in `area` (centred, its shape kept). The first draw in a new size asks the player for
    /// frames of that size.
    pub fn draw_picture(&mut self, cv: &mut Canvas, l: &Look, area: Rect) {
        let Some(p) = &self.player else { return };
        let Some(info) = p.video_info() else { return };
        if area.w == 0 || area.h == 0 {
            return;
        }
        let bounds = bounds_of(area);
        if self.bounds != Some(bounds) {
            self.bounds = Some(bounds);
            p.set_bounds(bounds);
        }
        let (pw, ph) = crate::video::fit((info.width, info.height), bounds);
        if iconimg::placeholders() {
            let c = cell();
            let (cols, rows) = (((pw / c.0) as u16).clamp(1, area.w), ((ph / c.1) as u16).clamp(1, area.h));
            let r = Rect { x: area.x + (area.w - cols) / 2, y: area.y + (area.h - rows) / 2, w: cols, h: rows };
            // a new size: the picture kitty has goes to the new cells now (the next frame, at the new size, after it)
            let moved = self.placed.pic != Some(r);
            self.placed.pic = Some(r);
            let id = *self.img.get_or_insert_with(iconimg::new_media_id);
            if moved && let Some(f) = &self.last {
                let bytes = if self.settings.transfer_file {
                    media::transmit_fast(id, &f.rgba, f.w, f.h, r.w, r.h)
                } else {
                    media::transmit(id, &f.rgba, f.w, f.h, r.w, r.h)
                };
                iconimg::push_pending(&bytes);
            }
            cv.put_image(r.x, r.y, r.w, r.h, id);
        } else {
            self.placed.pic = None;
            match &self.half {
                Some(f) => {
                    let (cols, rows) = (f.w as u16, f.h.div_ceil(2) as u16);
                    cv.put_halfblocks(area.x + area.w.saturating_sub(cols) / 2, area.y + area.h.saturating_sub(rows) / 2, &f.rgba, f.w, f.h);
                }
                None => {
                    cv.put(area.x + 1, area.y, "…", Style { bg: l.panel.bg, ..l.counter }, area.x + area.w);
                }
            }
        }
    }

    /// The state in one row: ▶ / ‖ / ■, the bar, the time, the volume — or the error.
    pub fn draw_status(&mut self, cv: &mut Canvas, l: &Look, row: Rect) {
        let lim = row.x + row.w;
        if let Some(e) = &self.error {
            let red = lvim_fuzzy_ui::listview::tint(l, "red", l.panel, l.panel.bg);
            cv.put(row.x + 1, row.y, &format!("✗ {e}"), red, lim);
            // what a tick compares with: the text it would draw (else every tick would ask for a redraw)
            self.said = self.status_text(self.placed.bar.map_or(0, |r| r.w)).0;
            return;
        }
        if self.player.is_none() {
            return;
        }
        let colors = (rgb(l.theme.color("cyan"), [0x56, 0xb6, 0xc2]), rgb(l.counter.fg, [0x5c, 0x63, 0x70]));
        let d = crate::fullscreen::Colors::default();
        self.fs_colors = crate::fullscreen::Colors {
            text: rgb(l.panel.fg, d.text),
            dim: rgb(l.counter.fg, d.dim),
            played: colors.0,
            rest: colors.1,
            panel: rgb(l.panel.bg, d.panel),
            key_fg: rgb(l.footer_key.fg, d.key_fg),
            key_bg: rgb(l.footer_key.bg, d.key_bg),
        };
        if colors != self.colors {
            self.colors = colors;
            self.bar_sent = None;
        }
        let (left, right) = self.status_text(0);
        let room = row.w.saturating_sub((str_width(&left) + str_width(&right) + 4) as u16);
        let (said, _) = self.status_text(room);
        self.said = said;
        // the text on the preview's own ground: the look's title and counter colours without their bands
        let on_panel = |st: Style| Style { bg: l.panel.bg, ..st };
        let x = cv.put(row.x + 1, row.y, &left, on_panel(l.title), lim);
        let bar = Rect { x: x + 1, y: row.y, w: room, h: 1 };
        if room > 0 {
            if iconimg::placeholders() {
                let id = *self.bar_img.get_or_insert_with(iconimg::new_media_id);
                cv.put_image(bar.x, bar.y, bar.w, 1, id);
                if self.placed.bar != Some(bar) {
                    // a new place: send it again
                    self.bar_sent = None;
                }
                self.placed.bar = Some(bar);
                if let Some(b) = self.bar_bytes() {
                    iconimg::push_pending(&b);
                }
            } else {
                self.placed.bar = Some(bar);
                let (full, half) = self.half_cells(room);
                let played = Rect { w: full, ..bar };
                let s = "━".repeat(full as usize) + if half { "╸" } else { "" };
                let blue = lvim_fuzzy_ui::listview::tint(l, "cyan", l.title, l.panel.bg);
                let x = cv.put(played.x, bar.y, &s, blue, lim);
                cv.put(x, bar.y, &"─".repeat(room.saturating_sub(full + half as u16) as usize), on_panel(l.counter), lim);
            }
        }
        cv.put(bar.x + room + 1, row.y, &right, on_panel(l.counter), lim);
    }

    /// The text of the status row: (left, right), and with the bar's `room` the whole of what is shown (the bar in
    /// half cells when it is text), to compare with the last draw.
    fn status_text(&self, room: u16) -> (String, String) {
        let Some(p) = &self.player else { return (String::new(), String::new()) };
        let s = p.state();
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
        let right = format!("{time}  {:>3}%", (s.volume * 100.0).round());
        if room == 0 || iconimg::placeholders() {
            return (mark.to_string(), right);
        }
        let (full, half) = self.half_cells(room);
        (format!("{mark}{full}{half}"), right)
    }

    /// The bar's played part in half cells: (whole cells, a half at the head).
    fn half_cells(&self, room: u16) -> (u16, bool) {
        let f = self.fraction();
        let halves = (f * room as f64 * 2.0).round() as u32;
        ((halves / 2) as u16, halves % 2 == 1)
    }

    fn fraction(&self) -> f64 {
        let Some(p) = &self.player else { return 0.0 };
        let s = p.state();
        s.duration.filter(|d| *d > 0.0).map_or(0.0, |d| (s.pos / d).clamp(0.0, 1.0))
    }

    /// The bar's picture, when its played part is longer or shorter by a pixel than what was sent.
    fn bar_bytes(&mut self) -> Option<Vec<u8>> {
        if !iconimg::placeholders() {
            return None;
        }
        let r = self.placed.bar?;
        let id = self.bar_img?;
        let c = cell();
        let w = r.w as u32 * c.0;
        let filled = (self.fraction() * w as f64).round() as u32;
        if self.bar_sent == Some((filled, w)) || w == 0 {
            return None;
        }
        self.bar_sent = Some((filled, w));
        let px = bar_image(w, c.1, filled, self.colors);
        Some(if self.settings.transfer_file { media::transmit_fast(id, &px, w, c.1, r.w, 1) } else { media::transmit(id, &px, w, c.1, r.w, 1) })
    }
}

impl Drop for View {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The bar as a picture, `w` × `h` on a clear ground: the played part a thick line, the rest a thin one, both
/// through the middle of the row.
pub(crate) fn bar_image(w: u32, h: u32, filled: u32, colors: ([u8; 3], [u8; 3])) -> Vec<u8> {
    let mut px = vec![0u8; (w * h * 4) as usize];
    let thick = (h / 8).max(2);
    let thin = (h / 18).max(1);
    let mid = h / 2;
    for y in 0..h {
        for x in 0..w {
            let played = x < filled;
            let band = if played { thick } else { thin };
            if y + band / 2 >= mid && y < mid + band.div_ceil(2) {
                let c = if played { colors.0 } else { colors.1 };
                let i = ((y * w + x) * 4) as usize;
                px[i..i + 4].copy_from_slice(&[c[0], c[1], c[2], 0xff]);
            }
        }
    }
    px
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_keys_in_both_layouts() {
        let k = |c: KeyCode| act_for(&KeyEvent::new(c, KeyModifiers::NONE));
        assert_eq!(k(KeyCode::Char(' ')), Some(Act::Toggle));
        assert_eq!(k(KeyCode::Char('л')), Some(Act::Seek(5.0)));
        assert_eq!(k(KeyCode::Char('H')), Some(Act::Seek(-30.0)));
        assert_eq!(k(KeyCode::Down), Some(Act::Volume(-0.05)));
        assert_eq!(k(KeyCode::Char('x')), Some(Act::Stop));
        assert_eq!(k(KeyCode::Char('w')), None);
        // Ctrl / Alt keys are the tool's
        assert_eq!(act_for(&KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL)), None);
    }

    #[test]
    fn the_bar_picture_is_played_then_the_rest() {
        let px = bar_image(10, 16, 4, ([1, 2, 3], [9, 9, 9]));
        let at = |x: u32, y: u32| &px[((y * 10 + x) * 4) as usize..((y * 10 + x) * 4 + 4) as usize];
        assert_eq!(at(0, 8), [1, 2, 3, 255]);
        assert_eq!(at(3, 8), [1, 2, 3, 255]);
        assert_eq!(at(4, 8), [9, 9, 9, 255]);
        // the ground is clear
        assert_eq!(at(0, 0), [0, 0, 0, 0]);
    }
}
