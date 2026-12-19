//! The player: a decoder thread filling the queue, an output taking from it, and the controls.
//!
//! Nothing here blocks the caller: `open` starts the threads and returns, every control is a message or an atomic,
//! and `state` reads a snapshot. Dropping the player stops both threads and the sound — a preview that moves on to
//! the next file must not leave the last one playing.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::output::{self, Output, Running, Shared};
use crate::resample::{Linear, remap};
use crate::source::{self, Source};
use crate::video::{self, Frame, Video};

/// How a player starts.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub output: Output,
    /// 0.0 – 1.0
    pub volume: f32,
    pub paused: bool,
    /// where to start, in seconds
    pub start: f64,
    /// the picture too, when the file has one (sound only when `None`)
    pub video: Option<VideoOptions>,
}

impl Default for Options {
    fn default() -> Self {
        Options { output: Output::Device, volume: 0.8, paused: false, start: 0.0, video: None }
    }
}

/// How the picture is made.
#[derive(Clone, Copy, Debug)]
pub struct VideoOptions {
    /// the largest picture, in pixels, it is shown in: it gets the video's shape inside it
    pub bounds: (u32, u32),
    /// at most this many frames a second
    pub fps: f64,
}

/// What the player is doing, for a status line.
#[derive(Clone, Debug, PartialEq)]
pub struct State {
    /// seconds heard so far
    pub pos: f64,
    pub duration: Option<f64>,
    pub paused: bool,
    pub volume: f32,
    /// played to the end
    pub ended: bool,
    pub error: Option<String>,
    /// "symphonia", "ffmpeg", or "none" (a video without sound)
    pub engine: &'static str,
    /// the source's own rate and channels
    pub rate: u32,
    pub channels: usize,
    /// what the sound device complained of last while playing (it went on), and how many times
    pub device_error: Option<String>,
    pub device_errors: u64,
}

enum Cmd {
    Seek(f64),
}

pub struct Player {
    shared: Arc<Shared>,
    cmd: Option<mpsc::Sender<Cmd>>,
    decoder: Option<JoinHandle<()>>,
    output: Option<Running>,
    spec: source::Spec,
    engine: &'static str,
    video: Option<(Video, video::Info)>,
    path: std::path::PathBuf,
}

/// How much decoded sound is kept ahead of the output.
const AHEAD_SECS: f64 = 0.5;

impl Player {
    pub fn open(path: &Path, opts: Options) -> Result<Player, String> {
        let info = match opts.video {
            Some(_) => video::probe(path)?,
            None => None,
        };
        let mut src = match (source::open(path), info) {
            (Ok(s), _) => s,
            // a picture without sound plays to a silent clock
            (Err(_), Some(i)) => Box::new(source::Silence::new(i.duration)),
            (Err(e), None) => return Err(e),
        };
        let mut spec = src.spec();
        if spec.duration.is_none() {
            spec.duration = info.and_then(|i| i.duration);
        }
        let engine = src.engine();
        let (rate, channels) = output::format_of(opts.output)?;
        let shared = Arc::new(Shared::new(rate, channels, opts.volume.clamp(0.0, 1.0)));
        shared.paused.store(opts.paused, Ordering::Relaxed);
        if opts.start > 0.0 {
            let at = src.seek(clamp(opts.start, spec.duration))?;
            shared.q.lock().map_err(|_| "poisoned")?.base = at;
        }
        let (tx, rx) = mpsc::channel();
        let decoder = {
            let shared = shared.clone();
            std::thread::Builder::new().name("lvim-player-decode".into()).spawn(move || decode(src, shared, rx)).map_err(|e| e.to_string())?
        };
        let output = output::start(opts.output, shared.clone())?;
        let video = match (opts.video, info) {
            (Some(v), Some(i)) => {
                let size = video::frame_size(&i, video::fit((i.width, i.height), v.bounds));
                Some((Video::open(path, &i, size, v.fps, clamp(opts.start, spec.duration)), i))
            }
            _ => None,
        };
        Ok(Player { shared, cmd: Some(tx), decoder: Some(decoder), output: Some(output), spec, engine, video, path: path.to_path_buf() })
    }

    pub fn state(&self) -> State {
        let (pos, empty) = match self.shared.q.lock() {
            Ok(q) => (q.base + q.played as f64 / self.shared.rate.max(1) as f64, q.buf.is_empty()),
            Err(_) => (0.0, true),
        };
        let ended = self.shared.done.load(Ordering::Relaxed) && empty;
        // played out is at the end, whatever a few frames lost to the decoder's edges say
        let pos = match self.spec.duration {
            Some(d) if ended => d,
            Some(d) => pos.min(d),
            None => pos,
        };
        State {
            pos,
            duration: self.spec.duration,
            paused: self.shared.paused.load(Ordering::Relaxed),
            volume: self.shared.volume(),
            ended,
            error: self.shared.error.lock().ok().and_then(|e| e.clone()).or_else(|| self.video.as_ref().and_then(|(v, _)| v.error())),
            engine: self.engine,
            rate: self.spec.rate,
            channels: self.spec.channels,
            device_error: self.shared.device_error.lock().ok().and_then(|e| e.clone()),
            device_errors: self.shared.device_errors.load(Ordering::Relaxed),
        }
    }

    pub fn pause(&self) {
        self.shared.paused.store(true, Ordering::Relaxed);
    }

    /// Play; from the start again when it had played to the end.
    pub fn play(&self) {
        if self.state().ended {
            self.seek_to(0.0);
        }
        self.shared.paused.store(false, Ordering::Relaxed);
    }

    pub fn toggle(&self) {
        if self.shared.paused.load(Ordering::Relaxed) || self.state().ended {
            self.play();
        } else {
            self.pause();
        }
    }

    pub fn seek_to(&self, secs: f64) {
        let t = clamp(secs, self.spec.duration);
        if let Some(tx) = &self.cmd {
            let _ = tx.send(Cmd::Seek(t));
        }
        if let Some((v, _)) = &self.video {
            v.seek(t);
        }
    }

    /// The video stream (shown size, own rate), when there is a picture.
    pub fn video_info(&self) -> Option<video::Info> {
        self.video.as_ref().map(|(_, i)| *i)
    }

    /// The frames' rate, when there is a picture.
    pub fn video_fps(&self) -> Option<f64> {
        self.video.as_ref().map(|(v, _)| v.fps())
    }

    /// The picture due now, when it is a new one: what to show and how big it is to be shown is the caller's.
    pub fn frame(&self) -> Option<Frame> {
        let (v, _) = self.video.as_ref()?;
        v.frame_at(self.state().pos)
    }

    /// A new largest picture (a resized terminal or preview).
    pub fn set_bounds(&self, bounds: (u32, u32)) {
        if let Some((v, i)) = &self.video {
            v.resize(video::frame_size(i, video::fit((i.width, i.height), bounds)));
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn seek_by(&self, delta: f64) {
        self.seek_to(self.state().pos + delta);
    }

    pub fn set_volume(&self, v: f32) {
        self.shared.volume.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn volume_by(&self, d: f32) {
        self.set_volume(self.shared.volume() + d);
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // the output first, so the sound stops at once; then the picture and the decoder
        self.output.take();
        self.video.take();
        self.cmd.take();
        if let Some(t) = self.decoder.take() {
            let _ = t.join();
        }
    }
}

fn clamp(secs: f64, duration: Option<f64>) -> f64 {
    let s = secs.max(0.0);
    duration.map_or(s, |d| s.min((d - 0.05).max(0.0)))
}

/// The decoder thread: keep the queue about `AHEAD_SECS` full, answer seeks, stop when the player goes.
fn decode(mut src: Box<dyn Source>, shared: Arc<Shared>, rx: mpsc::Receiver<Cmd>) {
    let spec = src.spec();
    let (rate, ch) = (shared.rate, shared.channels);
    let mut rs = Linear::new(spec.rate, rate, ch);
    let ahead = (rate as f64 * AHEAD_SECS) as usize * ch;
    let mut raw = Vec::new();
    let mut out = Vec::new();
    loop {
        let full = shared.q.lock().map(|q| q.buf.len() >= ahead).unwrap_or(true);
        let idle = full || shared.done.load(Ordering::Relaxed);
        // waiting is where a command is heard; filling, only a look
        let cmd = if idle {
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(c) => Some(c),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.try_recv() {
                Ok(c) => Some(c),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        };
        if let Some(Cmd::Seek(t)) = cmd {
            // only the newest of several seeks queued while one was slow
            let mut t = t;
            while let Ok(Cmd::Seek(n)) = rx.try_recv() {
                t = n;
            }
            match src.seek(t) {
                Ok(at) => {
                    rs.reset();
                    if let Ok(mut q) = shared.q.lock() {
                        q.buf.clear();
                        q.played = 0;
                        q.base = at;
                    }
                    shared.done.store(false, Ordering::Relaxed);
                }
                Err(e) => set_error(&shared, e),
            }
            continue;
        }
        if idle {
            continue;
        }
        raw.clear();
        match src.read(&mut raw) {
            Ok(more) => {
                if !raw.is_empty() {
                    let fit;
                    let frames: &[f32] = if spec.channels == ch {
                        &raw
                    } else {
                        fit = remap(&raw, spec.channels, ch);
                        &fit
                    };
                    out.clear();
                    rs.process(frames, &mut out);
                    if let Ok(mut q) = shared.q.lock() {
                        q.buf.extend(out.iter().copied());
                    }
                }
                if !more {
                    shared.done.store(true, Ordering::Relaxed);
                }
            }
            Err(e) => {
                set_error(&shared, e);
                shared.done.store(true, Ordering::Relaxed);
            }
        }
    }
}

fn set_error(shared: &Shared, e: String) {
    if let Ok(mut slot) = shared.error.lock() {
        *slot = Some(e);
    }
}
