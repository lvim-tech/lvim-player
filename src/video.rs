//! The picture: ffmpeg (a process) turns the video into raw RGBA frames of the size asked for, a thread reads
//! them into a short queue, and the caller takes the frame that is due by the player's clock.
//!
//! The queue holds a few frames ahead and no more: ffmpeg waits on the pipe when it is full (a paused player
//! decodes nothing), and a terminal that falls behind does not make the picture fall behind the sound — the frames
//! it had no time for are skipped, only the newest one due is shown. A seek kills ffmpeg and starts it again at the
//! new time; frames of the old run never come out after it.

use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

/// What the video stream is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Info {
    /// as it is shown: rotation and non-square pixels already taken into account
    pub width: u32,
    pub height: u32,
    pub fps: Option<f64>,
    pub duration: Option<f64>,
}

/// The first video stream of `path`, or `None` when it has none (a cover in a music file is not a video).
pub fn probe(path: &Path) -> Result<Option<Info>, String> {
    let out = Command::new("ffprobe")
        // the whole stream sections, not -show_entries: the rotation is a tag in ffmpeg 4 and side data in later
        // ones, and asking for a section a version does not know fails the whole probe
        .args(["-v", "error", "-select_streams", "v", "-show_streams", "-show_format", "-of", "default=nw=1"])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("ffprobe is needed for video ({e})"))?;
    Ok(parse_probe(&String::from_utf8_lossy(&out.stdout)))
}

/// The lines of `ffprobe -show_streams -show_format -of default=nw=1`: one block of fields per video stream
/// (each from its `index`), then the format's.
fn parse_probe(text: &str) -> Option<Info> {
    let duration = text.lines().filter_map(|l| l.strip_prefix("duration=")).filter_map(|v| v.trim().parse::<f64>().ok()).find(|d| *d > 0.0);
    let mut streams: Vec<Vec<(&str, &str)>> = Vec::new();
    for l in text.lines() {
        let Some((k, v)) = l.split_once('=') else { continue };
        let k = k.trim_start_matches("DISPOSITION:").trim_start_matches("TAG:");
        // the format's fields come after the streams and are not one of them
        if k == "filename" {
            break;
        }
        if k == "index" {
            streams.push(Vec::new());
        }
        if let Some(s) = streams.last_mut() {
            s.push((k, v.trim()));
        }
    }
    streams.into_iter().find_map(|s| {
        let get = |k: &str| s.iter().find(|(n, _)| *n == k).map(|(_, v)| *v);
        if get("attached_pic") == Some("1") {
            return None;
        }
        let (mut w, mut h) = (get("width")?.parse::<u32>().ok()?, get("height")?.parse::<u32>().ok()?);
        if w == 0 || h == 0 {
            return None;
        }
        // non-square pixels: the width is what it is shown as
        if let Some((a, b)) = get("sample_aspect_ratio").and_then(ratio)
            && a > 0.0
            && b > 0.0
            && (a - b).abs() > f64::EPSILON
        {
            w = ((w as f64 * a / b).round() as u32).max(1);
        }
        // ffmpeg turns a rotated video upright itself; the frames are then the other way round
        let rot = get("rotation").or(get("rotate")).and_then(|r| r.parse::<f64>().ok()).unwrap_or(0.0);
        if (rot.abs() - 90.0).abs() < 1.0 || (rot.abs() - 270.0).abs() < 1.0 {
            std::mem::swap(&mut w, &mut h);
        }
        let fps = [get("avg_frame_rate"), get("r_frame_rate")]
            .into_iter()
            .flatten()
            .filter_map(ratio)
            .map(|(a, b)| if b > 0.0 { a / b } else { 0.0 })
            .find(|f| f.is_finite() && *f > 0.0 && *f < 1000.0);
        Some(Info { width: w, height: h, fps, duration })
    })
}

fn ratio(s: &str) -> Option<(f64, f64)> {
    let (a, b) = s.split_once([':', '/'])?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// The largest size of `src`'s shape inside `bounds`.
pub fn fit(src: (u32, u32), bounds: (u32, u32)) -> (u32, u32) {
    let (sw, sh) = (src.0.max(1) as f64, src.1.max(1) as f64);
    let k = (bounds.0 as f64 / sw).min(bounds.1 as f64 / sh);
    (((sw * k).floor() as u32).max(1), ((sh * k).floor() as u32).max(1))
}

/// The size the frames are made at for a picture shown at `shown`: never larger than the video itself — the
/// terminal scales a small picture up, which costs nothing, where sending it scaled costs every byte.
pub fn frame_size(info: &Info, shown: (u32, u32)) -> (u32, u32) {
    // `shown` has the video's shape: larger in one side is larger in both
    if shown.0 <= info.width && shown.1 <= info.height { shown } else { (info.width, info.height) }
}

/// One picture: RGBA, `w` × `h`, to be shown at `pts` seconds.
#[derive(Clone)]
pub struct Frame {
    pub rgba: Vec<u8>,
    pub w: u32,
    pub h: u32,
    pub pts: f64,
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Frame({}x{} at {:.3})", self.w, self.h, self.pts)
    }
}

/// How many frames are decoded ahead of the clock.
const AHEAD: usize = 3;

struct Q {
    frames: VecDeque<Frame>,
    /// ffmpeg has no more frames for this run
    done: bool,
    error: Option<String>,
    /// the run the queue is for: each seek or new size is a new one, and frames of an older run are not let in
    run: u64,
    /// the time of the frame given out last
    shown: Option<f64>,
}

/// Where the next run starts and at what size.
struct Cmd {
    at: f64,
    size: Option<(u32, u32)>,
    run: u64,
}

/// A running video stream; ffmpeg is stopped when it is dropped.
pub struct Video {
    q: Arc<(Mutex<Q>, Condvar)>,
    cmd: Option<mpsc::Sender<Cmd>>,
    thread: Option<JoinHandle<()>>,
    fps: f64,
}

impl Video {
    /// Frames of `size` pixels at (at most) `fps`, from `start` seconds.
    pub fn open(path: &Path, info: &Info, size: (u32, u32), fps: f64, start: f64) -> Video {
        let fps = info.fps.map_or(fps, |f| f.min(fps)).max(1.0);
        let q = Arc::new((Mutex::new(Q { frames: VecDeque::new(), done: false, error: None, run: 0, shown: None }), Condvar::new()));
        let (tx, rx) = mpsc::channel();
        let thread = {
            let (q, path) = (q.clone(), path.to_path_buf());
            std::thread::Builder::new().name("lvim-player-video".into()).spawn(move || run(path, size, fps, start, q, rx)).ok()
        };
        Video { q, cmd: Some(tx), thread, fps }
    }

    /// The frame rate the frames come at.
    pub fn fps(&self) -> f64 {
        self.fps
    }

    pub fn seek(&self, t: f64) {
        self.restart(|_| t.max(0.0), None);
    }

    /// Make the frames another size, going on from the frame after the one shown last (a resized terminal).
    pub fn resize(&self, size: (u32, u32)) {
        let gap = 1.0 / self.fps;
        self.restart(|q| q.frames.front().map(|f| f.pts).or(q.shown.map(|s| s + gap)).unwrap_or(0.0), Some((size.0.max(1), size.1.max(1))));
    }

    /// A new run: the queue is emptied HERE, before this returns, so not one frame of the old run is given out
    /// after it, however late the reader hears of it.
    fn restart(&self, at: impl FnOnce(&Q) -> f64, size: Option<(u32, u32)>) {
        let (m, cv) = &*self.q;
        if let Ok(mut q) = m.lock() {
            let at = at(&q);
            q.run += 1;
            q.frames.clear();
            q.done = false;
            if let Some(tx) = &self.cmd {
                let _ = tx.send(Cmd { at, size, run: q.run });
            }
        }
        // a reader waiting for room hears it at once
        cv.notify_all();
    }

    /// The newest frame due at `clock`, the older due ones dropped; `None` while the next one is still ahead.
    pub fn frame_at(&self, clock: f64) -> Option<Frame> {
        let (m, cv) = &*self.q;
        let mut q = m.lock().ok()?;
        // due a little early rather than late: half a frame
        let due = clock + 0.5 / self.fps;
        let mut last = None;
        while q.frames.front().is_some_and(|f| f.pts <= due) {
            last = q.frames.pop_front();
        }
        if let Some(f) = &last {
            q.shown = Some(f.pts);
            cv.notify_all();
        }
        last
    }

    /// No more frames will come (until a seek).
    pub fn ended(&self) -> bool {
        self.q.0.lock().map(|q| q.done && q.frames.is_empty()).unwrap_or(true)
    }

    pub fn error(&self) -> Option<String> {
        self.q.0.lock().ok().and_then(|q| q.error.clone())
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        self.cmd.take();
        self.q.1.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn spawn(path: &Path, size: (u32, u32), fps: f64, at: f64) -> std::io::Result<Child> {
    Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-ss", &format!("{at:.3}"), "-i"])
        .arg(path)
        .args(["-an", "-sn", "-dn", "-vf", &format!("fps={fps:.3},scale={}:{}:flags=bilinear", size.0, size.1)])
        .args(["-f", "rawvideo", "-pix_fmt", "rgba", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The reader thread: one ffmpeg run after another (a seek or a new size starts the next), each frame into the
/// queue when there is room; ends when the `Video` is dropped.
fn run(path: PathBuf, mut size: (u32, u32), fps: f64, mut at: f64, q: Arc<(Mutex<Q>, Condvar)>, rx: mpsc::Receiver<Cmd>) {
    let (m, cv) = &*q;
    let mut run_no = 0u64;
    'runs: loop {
        let mut child = match spawn(&path, size, fps, at) {
            Ok(c) => Kill(c),
            Err(e) => {
                if let Ok(mut g) = m.lock() {
                    g.error = Some(format!("ffmpeg is needed for video ({e})"));
                    g.done = true;
                }
                return;
            }
        };
        let Some(mut out) = child.0.stdout.take() else { return };
        let bytes = (size.0 * size.1 * 4) as usize;
        let mut n = 0u64;
        loop {
            // a command first: it may make this run pointless
            match rx.try_recv() {
                Ok(c) => {
                    apply(c, &mut at, &mut size, &mut run_no, &rx);
                    continue 'runs;
                }
                Err(mpsc::TryRecvError::Disconnected) => return,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            let mut buf = vec![0u8; bytes];
            if out.read_exact(&mut buf).is_err() {
                break;
            }
            let frame = Frame { rgba: buf, w: size.0, h: size.1, pts: at + n as f64 / fps };
            n += 1;
            // wait for room, listening for commands
            let Ok(mut g) = m.lock() else { return };
            while g.run == run_no && g.frames.len() >= AHEAD {
                g = match cv.wait_timeout(g, Duration::from_millis(20)) {
                    Ok((g, _)) => g,
                    Err(_) => return,
                };
                match rx.try_recv() {
                    Ok(c) => {
                        drop(g);
                        apply(c, &mut at, &mut size, &mut run_no, &rx);
                        continue 'runs;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => return,
                    Err(mpsc::TryRecvError::Empty) => {}
                }
            }
            // a frame of an older run is dropped; the command for the new one is next in the channel
            if g.run == run_no {
                g.frames.push_back(frame);
            }
        }
        // the end of this run: wait for a seek or the end of the Video
        if let Ok(mut g) = m.lock()
            && g.run == run_no
        {
            g.done = true;
        }
        drop(child);
        match rx.recv() {
            Ok(c) => apply(c, &mut at, &mut size, &mut run_no, &rx),
            Err(_) => return,
        }
    }
}

/// A command, and the newest of those queued behind it: where the next run starts, at what size, and which run
/// it is (the queue was emptied when it was sent).
fn apply(c: Cmd, at: &mut f64, size: &mut (u32, u32), run_no: &mut u64, rx: &mpsc::Receiver<Cmd>) {
    let mut c = c;
    while let Ok(n) = rx.try_recv() {
        // a seek after a new size keeps the size
        let size = n.size.or(c.size);
        c = Cmd { size, ..n };
    }
    *at = c.at;
    if let Some(s) = c.size {
        *size = s;
    }
    *run_no = c.run;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_probe_lines_become_the_video() {
        let text = "index=0\nwidth=640\nheight=360\nsample_aspect_ratio=1:1\nr_frame_rate=30/1\navg_frame_rate=30/1\nDISPOSITION:attached_pic=0\nfilename=x.mp4\nduration=10.000000\n";
        assert_eq!(parse_probe(text), Some(Info { width: 640, height: 360, fps: Some(30.0), duration: Some(10.0) }));
        // a cover in a music file is not a video
        let cover = "index=1\nwidth=500\nheight=500\nr_frame_rate=90000/1\navg_frame_rate=0/0\nDISPOSITION:attached_pic=1\nduration=180.0\n";
        assert_eq!(parse_probe(cover), None);
        assert_eq!(parse_probe("duration=1.5\n"), None);
        // a phone video held upright, and non-square pixels
        let upright = "index=0\nwidth=1920\nheight=1080\navg_frame_rate=30000/1001\nDISPOSITION:attached_pic=0\nrotation=-90\nduration=3\n";
        let i = parse_probe(upright).unwrap();
        assert_eq!((i.width, i.height), (1080, 1920));
        assert!((i.fps.unwrap() - 29.97).abs() < 0.01);
        let dvd = "index=0\nwidth=720\nheight=576\nsample_aspect_ratio=16:15\navg_frame_rate=25/1\nDISPOSITION:attached_pic=0\n";
        assert_eq!(parse_probe(dvd).unwrap().width, 768);
        // ffmpeg 4 keeps the rotation in a tag
        let tagged = "index=0\nwidth=1280\nheight=720\navg_frame_rate=30/1\nDISPOSITION:attached_pic=0\nTAG:rotate=90\n";
        assert_eq!(parse_probe(tagged).unwrap().height, 1280);
    }

    #[test]
    fn the_picture_keeps_its_shape_and_is_never_made_larger() {
        assert_eq!(fit((640, 360), (900, 750)), (900, 506));
        assert_eq!(fit((640, 360), (300, 600)), (300, 168));
        let info = Info { width: 320, height: 176, fps: Some(25.0), duration: None };
        // shown at 900 x 495: made at the video's own size, the terminal scales it
        assert_eq!(frame_size(&info, (900, 495)), (320, 176));
        assert_eq!(frame_size(&info, (160, 88)), (160, 88));
    }
}
