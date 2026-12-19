//! Where the samples come from: Symphonia for what it decodes, ffmpeg (a process) for the rest.
//!
//! A source hands out interleaved `f32` frames at ITS OWN rate and channel count; making them fit the output is
//! the player's business (`resample`). Seeking returns where the source really landed, because a container can
//! only seek to a packet: the player counts the position from that, not from what was asked.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Time, TimeBase, Timestamp};

/// What a source is: its rate, its channels, how long it lasts when that is known.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spec {
    pub rate: u32,
    pub channels: usize,
    pub duration: Option<f64>,
}

pub trait Source: Send {
    fn spec(&self) -> Spec;
    /// The next frames, appended to `out` (interleaved); `false` at the end.
    fn read(&mut self, out: &mut Vec<f32>) -> Result<bool, String>;
    /// Go to `secs`; returns where the next frame really is.
    fn seek(&mut self, secs: f64) -> Result<f64, String>;
    /// Which decoder this is, for the state line ("symphonia", "ffmpeg").
    fn engine(&self) -> &'static str;
}

/// Symphonia first, ffmpeg when Symphonia cannot read the file (opus, wma, ape, …) or is not given the chance.
pub fn open(path: &Path) -> Result<Box<dyn Source>, String> {
    match SymSource::open(path) {
        Ok(s) => Ok(Box::new(s)),
        Err(sym) => FfmpegSource::open(path, 0.0).map(|s| Box::new(s) as Box<dyn Source>).map_err(|ff| format!("{sym}; {ff}")),
    }
}

pub struct SymSource {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track: u32,
    time_base: Option<TimeBase>,
    spec: Spec,
    /// frames still to drop after a seek: an accurate seek lands at or before the time asked for
    skip: u64,
    scratch: Vec<f32>,
}

impl SymSource {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let format =
            symphonia::default::get_probe().probe(&hint, mss, FormatOptions::default(), MetadataOptions::default()).map_err(|e| format!("symphonia: {e}"))?;
        let track = format.default_track(TrackType::Audio).ok_or("symphonia: no audio track")?;
        let params = track.codec_params.as_ref().and_then(|p| p.audio()).ok_or("symphonia: no audio parameters")?;
        let decoder = symphonia::default::get_codecs().make_audio_decoder(params, &AudioDecoderOptions::default()).map_err(|e| format!("symphonia: {e}"))?;
        let rate = params.sample_rate.ok_or("symphonia: no sample rate")?;
        let channels = params.channels.as_ref().map(|c| c.count()).filter(|c| *c > 0).ok_or("symphonia: no channel layout")?;
        let time_base = track.time_base;
        let duration = match (time_base, track.duration) {
            (Some(tb), Some(d)) => tb.calc_duration(d).map(|t| t.as_secs_f64()),
            _ => track.num_frames.map(|n| n as f64 / rate as f64),
        };
        let id = track.id;
        Ok(SymSource { format, decoder, track: id, time_base, spec: Spec { rate, channels, duration }, skip: 0, scratch: Vec::new() })
    }

    fn secs_of(&self, ts: Timestamp) -> Option<f64> {
        self.time_base.and_then(|tb| tb.calc_time(ts)).map(|t| t.as_secs_f64())
    }
}

impl Source for SymSource {
    fn spec(&self) -> Spec {
        self.spec
    }

    fn engine(&self) -> &'static str {
        "symphonia"
    }

    fn read(&mut self, out: &mut Vec<f32>) -> Result<bool, String> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(false),
                // a chained stream changed its tracks: treated as the end, which is what it is for a preview
                Err(SymError::ResetRequired) => return Ok(false),
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
                Err(e) => return Err(format!("symphonia: {e}")),
            };
            if packet.track_id != self.track {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(buf) => {
                    // the buffer's own layout, which can differ from the container's (a mono MP3 frame in a stereo file)
                    let ch = buf.spec().channels().count().max(1);
                    self.scratch.clear();
                    buf.copy_to_vec_interleaved(&mut self.scratch);
                    let mut frames = &self.scratch[..];
                    if self.skip > 0 {
                        let n = (self.skip as usize).min(frames.len() / ch);
                        frames = &frames[n * ch..];
                        self.skip -= n as u64;
                    }
                    if ch == self.spec.channels {
                        out.extend_from_slice(frames);
                    } else {
                        out.extend(crate::resample::remap(frames, ch, self.spec.channels));
                    }
                    return Ok(true);
                }
                // a damaged packet is skipped, as every player does
                Err(SymError::DecodeError(_)) | Err(SymError::IoError(_)) => continue,
                Err(e) => return Err(format!("symphonia: {e}")),
            }
        }
    }

    fn seek(&mut self, secs: f64) -> Result<f64, String> {
        let secs = secs.max(0.0);
        let time = Time::try_from_secs_f64(secs).ok_or("seek: a time out of range")?;
        let to = self.format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(self.track) }).map_err(|e| format!("seek: {e}"))?;
        self.decoder.reset();
        let actual = self.secs_of(to.actual_ts).unwrap_or(secs);
        let required = self.secs_of(to.required_ts).unwrap_or(secs);
        self.skip = ((required - actual).max(0.0) * self.spec.rate as f64).round() as u64;
        Ok(required.max(actual))
    }
}

/// ffmpeg decoding to raw `f32le` on its stdout; a seek starts it again at the new place.
pub struct FfmpegSource {
    path: PathBuf,
    child: Child,
    spec: Spec,
    eof: bool,
}

impl FfmpegSource {
    pub fn open(path: &Path, at: f64) -> Result<Self, String> {
        let spec = probe(path)?;
        let child = spawn(path, at, spec)?;
        Ok(FfmpegSource { path: path.to_path_buf(), child, spec, eof: false })
    }
}

/// The audio stream's rate and channels and the file's length, from ffprobe.
fn probe(path: &Path) -> Result<Spec, String> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "a:0", "-show_entries", "stream=sample_rate,channels:format=duration", "-of", "default=nw=1"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("ffprobe is needed for this file ({e})"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let field = |k: &str| text.lines().find_map(|l| l.strip_prefix(&format!("{k}="))).map(str::trim);
    let rate = field("sample_rate").and_then(|v| v.parse().ok()).ok_or_else(|| format!("{}: no audio stream", path.display()))?;
    let channels = field("channels").and_then(|v| v.parse::<usize>().ok()).filter(|c| *c > 0).unwrap_or(2);
    let duration = field("duration").and_then(|v| v.parse().ok());
    // more than two channels come down to two: ffmpeg mixes them properly, which a preview needs more than 5.1
    Ok(Spec { rate, channels: channels.min(2), duration })
}

fn spawn(path: &Path, at: f64, spec: Spec) -> Result<Child, String> {
    Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-ss", &format!("{at:.3}"), "-i"])
        .arg(path)
        .args(["-vn", "-f", "f32le", "-ac", &spec.channels.to_string(), "-ar", &spec.rate.to_string(), "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("ffmpeg is needed for this file ({e})"))
}

impl Source for FfmpegSource {
    fn spec(&self) -> Spec {
        self.spec
    }

    fn engine(&self) -> &'static str {
        "ffmpeg"
    }

    fn read(&mut self, out: &mut Vec<f32>) -> Result<bool, String> {
        if self.eof {
            return Ok(false);
        }
        let Some(stdout) = self.child.stdout.as_mut() else { return Ok(false) };
        // about 20 ms of audio a read, whole frames only
        let frame = 4 * self.spec.channels;
        let mut buf = vec![0u8; frame * (self.spec.rate as usize / 50).max(64)];
        let mut got = 0;
        while got < buf.len() {
            match stdout.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("ffmpeg: {e}")),
            }
        }
        let whole = got - got % frame;
        out.extend(buf[..whole].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
        if got < buf.len() {
            self.eof = true;
        }
        Ok(whole > 0 || !self.eof)
    }

    fn seek(&mut self, secs: f64) -> Result<f64, String> {
        let secs = secs.max(0.0);
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.child = spawn(&self.path, secs, self.spec)?;
        self.eof = false;
        Ok(secs)
    }
}

impl Drop for FfmpegSource {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// No sound, for as long as a video without any lasts: its clock is the player's clock, so pause, seek and the
/// end work for the picture as they do with sound.
pub struct Silence {
    spec: Spec,
    at: u64,
    /// frames in all, when the length is known
    total: Option<u64>,
}

impl Silence {
    pub fn new(duration: Option<f64>) -> Self {
        let rate = 48_000;
        Silence { spec: Spec { rate, channels: 1, duration }, at: 0, total: duration.map(|d| (d * rate as f64) as u64) }
    }
}

impl Source for Silence {
    fn spec(&self) -> Spec {
        self.spec
    }

    fn read(&mut self, out: &mut Vec<f32>) -> Result<bool, String> {
        // 20 ms a turn, the last one up to the end
        let mut n = self.spec.rate as u64 / 50;
        if let Some(t) = self.total {
            n = n.min(t.saturating_sub(self.at));
        }
        out.resize(out.len() + n as usize, 0.0);
        self.at += n;
        Ok(self.total.is_none_or(|t| self.at < t))
    }

    fn seek(&mut self, secs: f64) -> Result<f64, String> {
        let f = (secs.max(0.0) * self.spec.rate as f64) as u64;
        self.at = self.total.map_or(f, |t| f.min(t));
        Ok(self.at as f64 / self.spec.rate as f64)
    }

    fn engine(&self) -> &'static str {
        "none"
    }
}
