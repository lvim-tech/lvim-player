//! The whole-screen window's protocol with the real mpv, but no window and no sound (`--vo=null --ao=null`): our
//! keys go through mpv's input to us, we drive it, and it comes back with where it was.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use lvim_player::fullscreen::{Colors, Fullscreen, Outcome, Start};

fn have_mpv() -> bool {
    Command::new("mpv").arg("--version").output().is_ok_and(|o| o.status.success())
}

fn video() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("lvim-player-fullscreen");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("ten-seconds.mp4");
    if !path.exists() {
        let ok = Command::new("ffmpeg")
            .args(["-nostdin", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=320x240:r=25:d=10"])
            .args(["-f", "lavfi", "-i", "sine=duration=10", "-c:v", "libx264", "-g", "25", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest"])
            .arg(&path)
            .status()
            .ok()?
            .success();
        if !ok {
            return None;
        }
    }
    Some(path)
}

fn open(path: &Path, pos: f64, paused: bool) -> Fullscreen {
    Fullscreen::open(Start {
        program: "mpv",
        path,
        pos,
        paused,
        volume: 0.5,
        colors: Colors::default(),
        keys: vec![("space", "play"), ("f", "back")],
        extra: vec!["--vo=null".into(), "--ao=null".into(), "--force-window=no".into(), "--no-fs".into()],
    })
    .expect("mpv starts")
}

fn wait(f: &Fullscreen) -> Outcome {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(o) = f.done() {
            return o;
        }
        assert!(Instant::now() < end, "the window never came back");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn it_goes_on_from_the_place_and_comes_back_with_where_it_was() {
    if !have_mpv() {
        return;
    }
    let Some(v) = video() else { return };
    // paused at 4 s, then: 5 s on, louder, back
    let f = open(&v, 4.0, true);
    std::thread::sleep(Duration::from_millis(800));
    f.press("l");
    f.press("k");
    std::thread::sleep(Duration::from_millis(800));
    f.press("ESC");
    let o = wait(&f);
    assert_eq!(o.error, None);
    assert!((o.pos - 9.0).abs() < 0.3, "{o:?}");
    assert!(!o.playing && !o.stopped, "{o:?}");
    assert!((o.volume - 0.55).abs() < 0.01, "{o:?}");
}

#[test]
fn space_plays_and_x_stops() {
    if !have_mpv() {
        return;
    }
    let Some(v) = video() else { return };
    let f = open(&v, 1.0, true);
    std::thread::sleep(Duration::from_millis(800));
    f.press("SPACE");
    std::thread::sleep(Duration::from_millis(1200));
    f.press("x");
    let o = wait(&f);
    assert!(o.stopped, "{o:?}");
    assert!(o.pos > 1.5, "it played: {o:?}");
    // the Bulgarian letter comes back too
    let f = open(&v, 2.0, true);
    std::thread::sleep(Duration::from_millis(800));
    f.press("ф");
    let o = wait(&f);
    assert!(!o.stopped && (o.pos - 2.0).abs() < 0.3, "{o:?}");
}

#[test]
fn dropping_it_closes_the_window() {
    if !have_mpv() {
        return;
    }
    let Some(v) = video() else { return };
    let t = Instant::now();
    let f = open(&v, 0.0, false);
    std::thread::sleep(Duration::from_millis(500));
    drop(f);
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[test]
fn no_such_program_is_an_error() {
    let r = Fullscreen::open(Start {
        program: "lvim-no-such-mpv",
        path: Path::new("x.mp4"),
        pos: 0.0,
        paused: true,
        volume: 0.5,
        colors: Colors::default(),
        keys: Vec::new(),
        extra: Vec::new(),
    });
    assert!(r.is_err());
}

#[test]
fn mpv_takes_our_bar() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    if !have_mpv() {
        return;
    }
    let Some(v) = video() else { return };
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("lvim-player-fullscreen");
    let sock = dir.join("bar.sock");
    let _ = std::fs::remove_file(&sock);
    let mut child = Command::new("mpv")
        .args(["--no-config", "--vo=null", "--ao=null", "--pause", "--no-terminal"])
        .arg(format!("--input-ipc-server={}", sock.display()))
        .arg(&v)
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    let mut s = loop {
        if let Ok(s) = UnixStream::connect(&sock) {
            break s;
        }
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(20));
    };
    let cmd = lvim_player::fullscreen::sample_overlay_cmd();
    writeln!(s, "{}", serde_json::json!({"command": cmd, "request_id": 7})).unwrap();
    let mut answer = String::new();
    for line in BufReader::new(s.try_clone().unwrap()).lines() {
        let line = line.unwrap();
        if line.contains("\"request_id\":7") {
            answer = line;
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&sock);
    assert!(answer.contains("\"error\":\"success\""), "{answer}");
}

#[test]
fn a_click_on_the_picture_plays() {
    if !have_mpv() {
        return;
    }
    let Some(v) = video() else { return };
    // our mouse script runs (mpv runs no other): down and up on the picture plays
    let f = open(&v, 1.0, true);
    std::thread::sleep(Duration::from_millis(800));
    f.key("MBTN_LEFT", true);
    f.key("MBTN_LEFT", false);
    std::thread::sleep(Duration::from_millis(1200));
    f.press("ESC");
    let o = wait(&f);
    assert!(o.pos > 1.5, "it played: {o:?}");
}
