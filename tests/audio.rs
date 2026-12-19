//! The player end to end, on short files ffmpeg makes for the test, through the silent output — no sound card,
//! no waiting in real time except where the clock itself is what is tested.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use lvim_player::{Options, Output, Player};

/// A 2-second 440 Hz tone in `ext`, made once per test run (in cargo's temp dir for tests, inside the target dir).
fn tone(ext: &str, rate: u32, channels: u32) -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("lvim-player-audio");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("tone-{rate}-{channels}.{ext}"));
    if path.exists() {
        return Some(path);
    }
    let ok = Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!("sine=frequency=440:sample_rate={rate}:duration=2"))
        .args(["-ac", &channels.to_string()])
        .arg(&path)
        .status()
        .ok()?
        .success();
    ok.then_some(path)
}

fn fast() -> Options {
    Options { output: Output::Null { rate: 48_000, realtime: false }, ..Options::default() }
}

fn realtime() -> Options {
    Options { output: Output::Null { rate: 48_000, realtime: true }, ..Options::default() }
}

fn wait(p: &Player, secs: f64, what: &str, done: impl Fn(&lvim_player::State) -> bool) -> lvim_player::State {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    loop {
        let s = p.state();
        if done(&s) {
            return s;
        }
        assert!(Instant::now() < end, "{what}: still {s:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Every format the previews list as audio opens, says how long it is, and plays to its end — Symphonia for the
/// ones it reads, ffmpeg for opus, which it does not.
#[test]
fn every_format_plays_to_the_end() {
    let cases = [("wav", "symphonia"), ("flac", "symphonia"), ("ogg", "symphonia"), ("mp3", "symphonia"), ("m4a", "symphonia"), ("opus", "ffmpeg")];
    for (ext, engine) in cases {
        let Some(f) = tone(ext, 44_100, 2) else {
            eprintln!("skipped {ext}: ffmpeg could not make it");
            continue;
        };
        let p = Player::open(&f, fast()).unwrap_or_else(|e| panic!("{ext}: {e}"));
        let s = p.state();
        assert_eq!(s.engine, engine, "{ext}");
        let d = s.duration.unwrap_or_else(|| panic!("{ext}: no duration"));
        assert!((d - 2.0).abs() < 0.1, "{ext}: {d} s");
        let s = wait(&p, 10.0, ext, |s| s.ended);
        assert!((s.pos - d).abs() < 0.15, "{ext}: ended at {} of {d}", s.pos);
        assert_eq!(s.error, None, "{ext}");
    }
}

/// Mono into a stereo output, and a rate the output does not run at: the length still comes out right, which it
/// would not if frames were lost or doubled on the way.
#[test]
fn another_rate_and_mono_keep_the_length() {
    let Some(f) = tone("wav", 22_050, 1) else { return };
    let p = Player::open(&f, fast()).expect("opens");
    let s = wait(&p, 10.0, "mono 22050", |s| s.ended);
    assert!((s.pos - 2.0).abs() < 0.1, "ended at {}", s.pos);
}

/// The clock is what was HEARD: paused, it stands still; playing, it runs at the speed of time.
#[test]
fn pause_stops_the_clock() {
    let Some(f) = tone("flac", 44_100, 2) else { return };
    let p = Player::open(&f, realtime()).expect("opens");
    std::thread::sleep(Duration::from_millis(400));
    let a = p.state().pos;
    assert!(a > 0.2 && a < 0.7, "after 0.4 s: {a}");
    p.pause();
    std::thread::sleep(Duration::from_millis(50));
    let b = p.state().pos;
    std::thread::sleep(Duration::from_millis(300));
    let c = p.state();
    assert!(c.paused);
    assert!((c.pos - b).abs() < 0.02, "paused, yet moved from {b} to {}", c.pos);
    p.play();
    std::thread::sleep(Duration::from_millis(300));
    assert!(p.state().pos > c.pos + 0.15, "playing again, yet still at {}", p.state().pos);
}

/// A seek lands where it was asked (to within a packet), forward and back, and past the end is the end.
#[test]
fn seeking_lands_where_asked() {
    for ext in ["wav", "mp3", "opus"] {
        let Some(f) = tone(ext, 44_100, 2) else { continue };
        let p = Player::open(&f, Options { paused: true, ..realtime() }).expect("opens");
        p.seek_to(1.2);
        let s = wait(&p, 3.0, ext, |s| (s.pos - 1.2).abs() < 0.06);
        assert!(s.paused, "{ext}");
        p.seek_by(-1.0);
        wait(&p, 3.0, ext, |s| (s.pos - 0.2).abs() < 0.06);
        p.seek_to(99.0);
        let s = wait(&p, 3.0, ext, |s| s.pos > 1.8);
        assert!(s.pos <= 2.0 + 0.01, "{ext}: past the end at {}", s.pos);
    }
}

/// Play after the end starts again from the beginning, as every player does.
#[test]
fn play_after_the_end_starts_again() {
    let Some(f) = tone("wav", 48_000, 2) else { return };
    // in real time, from near the end, so the second play is slow enough to be seen
    let p = Player::open(&f, Options { start: 1.8, ..realtime() }).expect("opens");
    wait(&p, 3.0, "to the end", |s| s.ended);
    p.play();
    let s = wait(&p, 3.0, "again", |s| !s.ended && s.pos < 1.0);
    assert!(!s.paused);
}

#[test]
fn the_volume_stays_between_nothing_and_all() {
    let Some(f) = tone("wav", 48_000, 2) else { return };
    let p = Player::open(&f, Options { paused: true, ..fast() }).expect("opens");
    p.set_volume(2.0);
    assert_eq!(p.state().volume, 1.0);
    p.volume_by(-5.0);
    assert_eq!(p.state().volume, 0.0);
}

/// Not a sound: an error that says so, not a panic and not silence.
#[test]
fn a_file_that_is_not_sound_is_an_error() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("lvim-player-audio");
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("not-sound.txt");
    std::fs::write(&f, "hello, this is text\n").unwrap();
    assert!(Player::open(&f, fast()).is_err());
}

/// Dropping the player stops it: the threads end, nothing hangs.
#[test]
fn dropping_stops_everything() {
    let Some(f) = tone("opus", 44_100, 2) else { return };
    let t = Instant::now();
    for _ in 0..5 {
        let p = Player::open(&f, realtime()).expect("opens");
        std::thread::sleep(Duration::from_millis(30));
        drop(p);
    }
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
}
