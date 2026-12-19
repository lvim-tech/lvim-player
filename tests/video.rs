//! The picture end to end, on videos ffmpeg makes for the test: one second red, one green, one blue, so a
//! frame's colour says where in the video it really is — not only what its time stamp claims.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use lvim_player::video::{self, Video};
use lvim_player::{Frame, Options, Output, Player, VideoOptions};

/// 3 s, 160 x 120 at 25 fps, red / green / blue a second each; with a tone when `sound`.
fn rgb_video(sound: bool) -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("lvim-player-video");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(if sound { "rgb-sound.mp4" } else { "rgb.mp4" });
    if path.exists() {
        return Some(path);
    }
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"]);
    for c in ["red", "lime", "blue"] {
        cmd.args(["-f", "lavfi", "-i", &format!("color=c={c}:s=160x120:r=25:d=1")]);
    }
    if sound {
        cmd.args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100:duration=3"]);
    }
    cmd.args(["-filter_complex", "[0:v][1:v][2:v]concat=n=3:v=1:a=0[v]", "-map", "[v]"]);
    if sound {
        cmd.args(["-map", "3:a", "-c:a", "aac"]);
    }
    // a key frame every 10 frames, so a seek has some way to decode to its time
    cmd.args(["-c:v", "libx264", "-g", "10", "-pix_fmt", "yuv420p"]).arg(&path);
    cmd.status().ok()?.success().then_some(path)
}

/// Which of red, green, blue the middle of a frame is.
fn colour(f: &Frame) -> char {
    let i = ((f.h / 2 * f.w + f.w / 2) * 4) as usize;
    let (r, g, b) = (f.rgba[i], f.rgba[i + 1], f.rgba[i + 2]);
    if r > 180 && g < 80 && b < 80 {
        'r'
    } else if g > 180 && r < 80 && b < 80 {
        'g'
    } else if b > 180 && r < 80 && g < 80 {
        'b'
    } else {
        '?'
    }
}

/// The first frame due at `clock` (waiting for the decoder up to 5 s).
fn frame_at(v: &Video, clock: f64) -> Frame {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(f) = v.frame_at(clock) {
            return f;
        }
        assert!(Instant::now() < end, "no frame due at {clock}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn the_probe_sees_the_video() {
    let Some(f) = rgb_video(false) else { return };
    let i = video::probe(&f).unwrap().expect("a video stream");
    assert_eq!((i.width, i.height), (160, 120));
    assert_eq!(i.fps, Some(25.0));
    assert!((i.duration.unwrap() - 3.0).abs() < 0.1);
    // a sound file has no picture
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("lvim-player-video");
    let wav = dir.join("tone.wav");
    let made = Command::new("ffmpeg")
        .args(["-nostdin", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "sine=duration=1"])
        .arg(&wav)
        .status()
        .is_ok_and(|s| s.success());
    if made {
        assert_eq!(video::probe(&wav).unwrap(), None);
    }
}

/// With a clock that moves by hand: the frames come in order, at the size asked, each at its time; a clock that
/// jumps ahead gets the frame of the time it is at, the ones between skipped.
#[test]
fn frames_follow_the_clock_and_late_ones_are_skipped() {
    let Some(f) = rgb_video(false) else { return };
    let info = video::probe(&f).unwrap().unwrap();
    let v = Video::open(&f, &info, (80, 60), 60.0, 0.0);
    // the video's own 25 fps, not the 60 asked as the most
    assert_eq!(v.fps(), 25.0);
    let a = frame_at(&v, 0.0);
    assert_eq!((a.w, a.h, a.rgba.len()), (80, 60, 80 * 60 * 4));
    assert_eq!(a.pts, 0.0);
    assert_eq!(colour(&a), 'r');
    // not due yet: nothing
    assert!(v.frame_at(0.0).is_none());
    let b = frame_at(&v, 0.04);
    assert!((b.pts - 0.04).abs() < 1e-9, "{b:?}");
    // the clock jumps to 1.5 s: what comes is ever newer, and soon the green of 1.5 s
    let mut last = b.pts;
    let end = Instant::now() + Duration::from_secs(5);
    let at = loop {
        if let Some(fr) = v.frame_at(1.5) {
            assert!(fr.pts > last, "{fr:?} after {last}");
            last = fr.pts;
            if fr.pts >= 1.45 {
                break fr;
            }
        }
        assert!(Instant::now() < end, "stuck at {last}");
        std::thread::sleep(Duration::from_millis(1));
    };
    assert!((at.pts - 1.5).abs() < 0.03, "{at:?}");
    assert_eq!(colour(&at), 'g');
}

/// A seek forward and back: the next frame is from where it was asked, by its colour as well as its stamp.
#[test]
fn a_seek_shows_the_picture_of_that_time() {
    let Some(f) = rgb_video(false) else { return };
    let info = video::probe(&f).unwrap().unwrap();
    let v = Video::open(&f, &info, (80, 60), 25.0, 0.0);
    frame_at(&v, 0.0);
    v.seek(2.5);
    let s = frame_at(&v, 2.5);
    assert!((s.pts - 2.5).abs() < 0.001, "{s:?}");
    assert_eq!(colour(&s), 'b');
    v.seek(1.2);
    let s = frame_at(&v, 1.2);
    assert!((s.pts - 1.2).abs() < 0.001, "{s:?}");
    assert_eq!(colour(&s), 'g');
    // started part way
    let w = Video::open(&f, &info, (80, 60), 25.0, 0.4);
    let s = frame_at(&w, 0.4);
    assert!((s.pts - 0.4).abs() < 0.001 && colour(&s) == 'r', "{s:?}");
}

/// A new size goes on from where the picture was, at that size.
#[test]
fn a_new_size_goes_on_from_the_same_place() {
    let Some(f) = rgb_video(false) else { return };
    let info = video::probe(&f).unwrap().unwrap();
    let v = Video::open(&f, &info, (80, 60), 25.0, 0.0);
    // shown up to 1 s
    while frame_at(&v, 1.0).pts < 0.99 {}
    v.resize((40, 30));
    let s = frame_at(&v, 1.2);
    assert_eq!((s.w, s.h), (40, 30));
    assert!(s.pts >= 1.0 && s.pts <= 1.25, "{s:?}");
}

#[test]
fn the_end_is_the_end() {
    let Some(f) = rgb_video(false) else { return };
    let info = video::probe(&f).unwrap().unwrap();
    let v = Video::open(&f, &info, (40, 30), 25.0, 2.8);
    let mut n = 0;
    let end = Instant::now() + Duration::from_secs(5);
    while !v.ended() {
        if v.frame_at(10.0).is_some() {
            n += 1;
        }
        assert!(Instant::now() < end, "never ended");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(n >= 1);
}

fn with_video(o: Output) -> Options {
    Options { output: o, video: Some(VideoOptions { bounds: (320, 320), fps: 30.0 }), ..Options::default() }
}

/// In the player the clock is the sound's: what `frame` gives is the picture of the time heard, and a video
/// without sound plays to a silent clock of its length.
#[test]
fn the_player_shows_the_picture_of_the_time_heard() {
    for sound in [true, false] {
        let Some(f) = rgb_video(sound) else { continue };
        let p = Player::open(&f, with_video(Output::Null { rate: 48_000, realtime: true })).unwrap();
        let s = p.state();
        assert_eq!(s.engine == "none", !sound, "{s:?}");
        assert!((s.duration.unwrap() - 3.0).abs() < 0.1);
        let i = p.video_info().unwrap();
        assert_eq!((i.width, i.height), (160, 120));
        let t = Instant::now();
        let mut shown = 0;
        let mut worst = 0.0f64;
        while t.elapsed() < Duration::from_millis(1500) {
            if let Some(fr) = p.frame() {
                // made at the video's own size, not the 320 x 240 it is shown at
                assert_eq!((fr.w, fr.h), (160, 120));
                worst = worst.max((fr.pts - p.state().pos).abs());
                shown += 1;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(shown >= 25, "sound {sound}: {shown} frames in 1.5 s");
        assert!(worst < 0.1, "sound {sound}: a frame {worst} s off the clock");
        // paused: no new picture
        p.pause();
        std::thread::sleep(Duration::from_millis(100));
        while p.frame().is_some() {}
        std::thread::sleep(Duration::from_millis(200));
        assert!(p.frame().is_none(), "sound {sound}: a new picture while paused");
        // a seek while paused shows the picture there
        p.seek_to(2.5);
        let end = Instant::now() + Duration::from_secs(5);
        let fr = loop {
            if let Some(fr) = p.frame().filter(|fr| fr.pts >= 2.4) {
                break fr;
            }
            assert!(Instant::now() < end, "sound {sound}: no picture after the seek");
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(colour(&fr), 'b');
    }
}

#[test]
fn a_video_without_sound_still_ends() {
    let Some(f) = rgb_video(false) else { return };
    let p = Player::open(&f, Options { start: 2.5, ..with_video(Output::Null { rate: 48_000, realtime: true }) }).unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while !p.state().ended {
        let _ = p.frame();
        assert!(Instant::now() < end, "{:?}", p.state());
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Without `video` in the options the player is sound only, even for a video file.
#[test]
fn sound_only_when_not_asked_for_the_picture() {
    let Some(f) = rgb_video(true) else { return };
    let p = Player::open(&f, Options { output: Output::Null { rate: 48_000, realtime: false }, ..Options::default() }).unwrap();
    assert!(p.video_info().is_none() && p.frame().is_none());
    let Some(f) = rgb_video(false) else { return };
    assert!(Player::open(&f, Options { output: Output::Null { rate: 48_000, realtime: false }, ..Options::default() }).is_err());
}

#[test]
fn dropping_a_video_player_stops_ffmpeg() {
    let Some(f) = rgb_video(true) else { return };
    let t = Instant::now();
    for _ in 0..5 {
        let p = Player::open(&f, with_video(Output::Null { rate: 48_000, realtime: true })).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        drop(p);
    }
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
}
