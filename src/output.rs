//! Where the samples go: the sound device (cpal), or nowhere at the pace of one (tests, a machine without sound).
//!
//! Between the decoder and the output is one queue of interleaved samples at the OUTPUT's rate and channels. The
//! output takes from it and counts what it took; that count is the player's clock, so the position shown is what
//! was heard, not what was decoded half a second ahead of it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SizedSample};

pub(crate) struct Queue {
    pub buf: VecDeque<f32>,
    /// frames taken by the output since `base`
    pub played: u64,
    /// the source position (seconds) the queue starts from
    pub base: f64,
}

pub(crate) struct Shared {
    pub q: Mutex<Queue>,
    pub paused: AtomicBool,
    /// the volume, an f32 in its bits
    pub volume: AtomicU32,
    /// the decoder has nothing more to give (until a seek)
    pub done: AtomicBool,
    pub error: Mutex<Option<String>>,
    /// what the sound device complained of while playing (it goes on), and how many times
    pub device_error: Mutex<Option<String>>,
    pub device_errors: std::sync::atomic::AtomicU64,
    pub rate: u32,
    pub channels: usize,
}

impl Shared {
    pub fn new(rate: u32, channels: usize, volume: f32) -> Self {
        Shared {
            q: Mutex::new(Queue { buf: VecDeque::new(), played: 0, base: 0.0 }),
            paused: AtomicBool::new(false),
            volume: AtomicU32::new(volume.to_bits()),
            done: AtomicBool::new(false),
            error: Mutex::new(None),
            device_error: Mutex::new(None),
            device_errors: std::sync::atomic::AtomicU64::new(0),
            rate,
            channels,
        }
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }

    /// Fill `data` (interleaved, the output's channels) from the queue: silence while paused or when the queue
    /// runs short, and only WHOLE frames are taken, so the channels never slip.
    pub fn pull<T: SizedSample + FromSample<f32>>(&self, data: &mut [T]) {
        let ch = self.channels.max(1);
        let silence = T::from_sample(0.0f32);
        if self.paused.load(Ordering::Relaxed) {
            data.fill(silence);
            return;
        }
        let vol = self.volume();
        let Ok(mut q) = self.q.lock() else {
            data.fill(silence);
            return;
        };
        let frames = (data.len() / ch).min(q.buf.len() / ch);
        for s in data[..frames * ch].iter_mut() {
            *s = T::from_sample(q.buf.pop_front().unwrap_or(0.0) * vol);
        }
        q.played += frames as u64;
        data[frames * ch..].fill(silence);
    }
}

/// Which output a player gets.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Output {
    /// the default sound device
    Device,
    /// no sound: the queue is taken at the given rate — in real time, or as fast as it fills (tests)
    Null { rate: u32, realtime: bool },
}

/// A running output; stopped when dropped.
pub(crate) struct Running {
    stop: Option<mpsc::Sender<()>>,
    flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.flag.store(true, Ordering::Relaxed);
        self.stop.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The rate and channels an output wants, before the queue exists (the decoder converts to them).
pub(crate) fn format_of(out: Output) -> Result<(u32, usize), String> {
    match out {
        Output::Null { rate, .. } => Ok((rate, 2)),
        Output::Device => {
            let device = cpal::default_host().default_output_device().ok_or("no sound output device")?;
            let cfg = device.default_output_config().map_err(|e| format!("the sound device: {e}"))?;
            Ok((cfg.sample_rate(), cfg.channels() as usize))
        }
    }
}

/// Start taking from `shared`.
pub(crate) fn start(out: Output, shared: Arc<Shared>) -> Result<Running, String> {
    let flag = Arc::new(AtomicBool::new(false));
    match out {
        Output::Null { rate, realtime } => {
            let f = flag.clone();
            let thread = std::thread::Builder::new()
                .name("lvim-player-null".into())
                .spawn(move || {
                    // 10 ms of frames a turn
                    let mut buf = vec![0.0f32; (rate as usize / 100).max(1) * shared.channels];
                    while !f.load(Ordering::Relaxed) {
                        shared.pull(&mut buf);
                        if realtime {
                            std::thread::sleep(Duration::from_millis(10));
                        } else {
                            std::thread::yield_now();
                        }
                    }
                })
                .map_err(|e| e.to_string())?;
            Ok(Running { stop: None, flag, thread: Some(thread) })
        }
        Output::Device => {
            // the stream lives on a thread of its own: it is not Send, and the player must be
            let (tx_ready, rx_ready) = mpsc::channel::<Result<(), String>>();
            let (tx_stop, rx_stop) = mpsc::channel::<()>();
            let thread = std::thread::Builder::new()
                .name("lvim-player-out".into())
                .spawn(move || {
                    let stream = match build_stream(shared) {
                        Ok(s) => s,
                        Err(e) => {
                            let _ = tx_ready.send(Err(e));
                            return;
                        }
                    };
                    if let Err(e) = stream.play() {
                        let _ = tx_ready.send(Err(format!("the sound device: {e}")));
                        return;
                    }
                    let _ = tx_ready.send(Ok(()));
                    // until the player is dropped (the sender goes, recv fails)
                    let _ = rx_stop.recv();
                    drop(stream);
                })
                .map_err(|e| e.to_string())?;
            match rx_ready.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(())) => Ok(Running { stop: Some(tx_stop), flag, thread: Some(thread) }),
                Ok(Err(e)) => {
                    let _ = thread.join();
                    Err(e)
                }
                Err(_) => Err("the sound device did not start in 5 s".into()),
            }
        }
    }
}

fn build_stream(shared: Arc<Shared>) -> Result<cpal::Stream, String> {
    let device = cpal::default_host().default_output_device().ok_or("no sound output device")?;
    let cfg = device.default_output_config().map_err(|e| format!("the sound device: {e}"))?;
    let format = cfg.sample_format();
    let config: cpal::StreamConfig = cfg.into();
    // never printed: the player runs inside another program's screen. The device's complaints are counted and the
    // last one kept, for the state.
    let errs = shared.clone();
    let err = move |e: cpal::Error| {
        errs.device_errors.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut l) = errs.device_error.lock() {
            *l = Some(e.to_string());
        }
    };
    macro_rules! build {
        ($t:ty) => {
            device.build_output_stream(config, move |data: &mut [$t], _: &cpal::OutputCallbackInfo| shared.pull(data), err, None)
        };
    }
    let stream = match format {
        cpal::SampleFormat::F32 => build!(f32),
        cpal::SampleFormat::I16 => build!(i16),
        cpal::SampleFormat::I32 => build!(i32),
        cpal::SampleFormat::U16 => build!(u16),
        cpal::SampleFormat::F64 => build!(f64),
        other => return Err(format!("the sound device wants {other} samples, which this player does not make")),
    };
    stream.map_err(|e| format!("the sound device: {e}"))
}
