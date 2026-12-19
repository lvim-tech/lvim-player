//! `lvim-player --serve`: the protocol Neovim speaks, with a file standing for the terminal's device and no sound.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

fn video() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("lvim-player-serve");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("wide.mp4");
    if !path.exists() {
        let ok = Command::new("ffmpeg")
            .args(["-nostdin", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=320x180:r=25:d=4"])
            .args(["-f", "lavfi", "-i", "sine=duration=4", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest"])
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

struct Served {
    child: std::process::Child,
    events: mpsc::Receiver<Value>,
}

impl Served {
    fn start() -> Served {
        let mut child =
            Command::new(env!("CARGO_BIN_EXE_lvim-player")).arg("--serve").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, events) = mpsc::channel();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&l) {
                    let _ = tx.send(v);
                }
            }
        });
        Served { child, events }
    }

    fn send(&mut self, v: Value) {
        let i = self.child.stdin.as_mut().unwrap();
        writeln!(i, "{v}").unwrap();
        i.flush().unwrap();
    }

    /// The next event that `want` takes, within 10 s.
    fn wait(&self, want: impl Fn(&Value) -> bool) -> Value {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(left) {
                Ok(v) if want(&v) => return v,
                Ok(_) => {}
                Err(_) => panic!("no such event"),
            }
        }
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn it_plays_for_neovim_and_sends_the_pictures_to_the_terminal() {
    let Some(v) = video() else { return };
    let tty = Path::new(env!("CARGO_TARGET_TMPDIR")).join("lvim-player-serve").join("tty");
    std::fs::write(&tty, b"").unwrap();
    let mut s = Served::start();
    s.send(json!({"cmd": "open", "path": v, "tty": tty, "cols": 40, "rows": 10, "cell": [10, 20],
        "image": 4242, "bar": 4243, "bar_cols": 30, "paused": false, "volume": 0.5, "output": "silent"}));
    // a 16:9 picture in 400 × 200 px: as wide as it goes (40 cells), 225 px high → 11 rows, held to the 10 there are
    let o = s.wait(|e| e["event"] == "opened");
    assert_eq!(o["video"], true);
    assert_eq!((o["cols"].as_u64(), o["rows"].as_u64()), (Some(35), Some(10)), "{o}");
    // it plays: the time goes on
    let st = s.wait(|e| e["event"] == "state" && e["pos"].as_f64().unwrap_or(0.0) >= 0.5);
    assert_eq!(st["paused"], false);
    // the frames and the bar went to the terminal, as kitty pictures placed virtually under their ids
    let sent = String::from_utf8_lossy(&std::fs::read(&tty).unwrap()).to_string();
    assert!(sent.contains("i=4242,c=35,r=10"), "{}", &sent[..sent.len().min(300)]);
    assert!(sent.contains("i=4243,c=30,r=1"));
    // pause, seek, louder: the state says so
    s.send(json!({"cmd": "act", "act": "toggle"}));
    s.wait(|e| e["event"] == "state" && e["paused"] == true);
    s.send(json!({"cmd": "act", "act": "start"}));
    s.wait(|e| e["event"] == "state" && e["pos"].as_f64() == Some(0.0));
    s.send(json!({"cmd": "act", "act": "volume", "n": 0.1}));
    s.wait(|e| e["event"] == "state" && e["volume"].as_f64() == Some(0.6));
    // a narrower area: the new cells, and the picture sent for them at once (it is paused)
    s.send(json!({"cmd": "resize", "cols": 20, "rows": 10, "bar_cols": 15}));
    let o = s.wait(|e| e["event"] == "opened");
    assert_eq!((o["cols"].as_u64(), o["rows"].as_u64()), (Some(20), Some(5)), "{o}");
    std::thread::sleep(Duration::from_millis(200));
    let sent = String::from_utf8_lossy(&std::fs::read(&tty).unwrap()).to_string();
    assert!(sent.contains("i=4242,c=20,r=5"));
    // stop: the pictures are taken off
    s.send(json!({"cmd": "act", "act": "stop"}));
    s.wait(|e| e["event"] == "stopped");
    let sent = String::from_utf8_lossy(&std::fs::read(&tty).unwrap()).to_string();
    assert!(sent.contains("a=d,d=I,i=4242") && sent.contains("a=d,d=I,i=4243"));
}

#[test]
fn a_bad_file_is_an_error_not_an_end() {
    let tty = Path::new(env!("CARGO_TARGET_TMPDIR")).join("lvim-player-serve-tty2");
    std::fs::write(&tty, b"").unwrap();
    let mut s = Served::start();
    s.send(json!({"cmd": "open", "path": "/nonexistent/x.mp3", "tty": tty, "output": "silent"}));
    s.wait(|e| e["event"] == "error");
    s.send(json!("not a command"));
    s.send(json!({"cmd": "quit"}));
    let end = Instant::now() + Duration::from_secs(5);
    while s.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "it did not quit");
        std::thread::sleep(Duration::from_millis(20));
    }
}
