#![cfg(windows)]

//! A PTY run and its recording end separately on Windows too: the sidecar
//! closes the recording after the run's terminal record, holding the session
//! lock. `kill`, `wait` and `start --replace` do not wait for the close;
//! `export` does. The Unix counterparts are in tests/cli_recording_close.rs.
//!
//! A test holds the close open with `TENDR_TEST_RECORDING_SYNC_GATE`: the
//! recording's last sync waits for the gate file, so the close lasts as long
//! as the test says, whatever the load.

mod harness;

use harness::{HANG, Home, Observation, OpenGate, poll_until, tendr, wait_running};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;
use tendr::model::ids::{Namespace, ProcessIdentity, SessionName};
use tendr::platform::{Current, Platform, ProcessStatus};
use tendr::session::{self, SessionRoot};

static SERIAL: Mutex<()> = Mutex::new(());

fn session_dir(home: &Home, name: &str) -> std::path::PathBuf {
    home.path().join(format!(".tendr/sessions/default/{name}"))
}

fn read_meta(home: &Home, name: &str) -> serde_json::Value {
    let text = std::fs::read_to_string(session_dir(home, name).join("meta.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn locked(home: &Home, name: &str) -> bool {
    let dir = session::open(
        &SessionRoot::new(home.path().join(".tendr/sessions")),
        &Namespace::new("default").unwrap(),
        &SessionName::new(name).unwrap(),
    )
    .unwrap()
    .expect("session exists");
    session::is_locked(&dir).unwrap()
}

fn recording_state(meta: &serde_json::Value) -> String {
    meta["pty"]["recording"]["state"]
        .as_str()
        .unwrap_or_else(|| panic!("no recording state: {meta}"))
        .to_owned()
}

/// `start --pty` of `argv` with the recording's close held at `gate`: the
/// recorder waits for the sync `3 × HANG` and the gate holds `4 × HANG`, so
/// only what the test does ends the close.
fn start_held(home: &Home, name: &str, gate: &Path, argv: &[&str]) {
    let out = tendr(home)
        .env("TENDR_TEST_RECORDING_SYNC_GATE", gate)
        .env(
            "TENDR_TEST_RECORDING_CLOSE_TIMEOUT_MS",
            (3 * HANG).as_millis().to_string(),
        )
        .env(
            "TENDR_TEST_GATE_BOUND_MS",
            (4 * HANG).as_millis().to_string(),
        )
        .args(["start", name, "--pty", "--"])
        .args(argv)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "start {name}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Wait until the run has ended (terminal meta), whatever its recording.
fn wait_run_ended(home: &Home, name: &str) -> serde_json::Value {
    poll_until(HANG, Duration::from_millis(50), || {
        let meta = std::fs::read_to_string(session_dir(home, name).join("meta.json"))
            .ok()
            .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok());
        match meta {
            Some(m) if m["status"] != "Starting" && m["status"] != "Running" => {
                Observation::Ready(m)
            }
            _ => Observation::Pending("not ended".to_owned()),
        }
    })
    .unwrap_or_else(|e| panic!("waiting for {name}'s run to end: {e}"))
}

/// Wait for the recording to leave `Recording`.
fn wait_closed(home: &Home, name: &str) -> serde_json::Value {
    poll_until(HANG, Duration::from_millis(50), || {
        let meta = read_meta(home, name);
        if recording_state(&meta) == "Recording" {
            Observation::Pending("still Recording".to_owned())
        } else {
            Observation::Ready(meta)
        }
    })
    .unwrap_or_else(|e| panic!("waiting for {name}'s recording to close: {e}"))
}

/// The run has ended, its recording is still `Recording`, and the sidecar
/// still holds the session: the close is under way.
fn assert_closing(home: &Home, name: &str) -> serde_json::Value {
    let meta = wait_run_ended(home, name);
    assert_eq!(recording_state(&meta), "Recording", "{meta}");
    assert!(locked(home, name), "the sidecar holds the session");
    meta
}

/// A run whose child exits by itself is replaced during the close: `--replace`
/// stops the old sidecar (`kill_orphan` of its identity) without waiting for
/// the close, which nothing else would end for `3 × HANG`.
#[test]
fn replace_cuts_a_recording_close_short() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = Home::new();
    let gate = home.path().join("sync-gate");
    let _open = OpenGate(gate.clone());

    start_held(&home, "r1", &gate, &["cmd.exe", "/c", "echo pty-hello"]);
    let old = assert_closing(&home, "r1");
    let sidecar: ProcessIdentity = serde_json::from_value(old["sidecar"].clone()).unwrap();
    assert_eq!(
        Current::process_status(&sidecar),
        ProcessStatus::AliveVerified,
        "the old sidecar is closing the recording"
    );

    let out = tendr(&home)
        .env("TENDR_TEST_REPLACE_WAIT_MS", HANG.as_millis().to_string())
        .env("TENDR_TEST_RELEASE_GRACE_MS", "200")
        .args([
            "start",
            "--replace",
            "r1",
            "--",
            "ping",
            "-n",
            "3600",
            "127.0.0.1",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let new: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_ne!(new["run_id"], old["run_id"], "a new run");
    wait_running(&home, "r1");

    poll_until(
        HANG,
        Duration::from_millis(50),
        || match Current::process_status(&sidecar) {
            ProcessStatus::Missing | ProcessStatus::IdentityMismatch => Observation::Ready(()),
            other => Observation::Pending(format!("old sidecar {other:?}")),
        },
    )
    .unwrap_or_else(|e| panic!("the old sidecar outlived --replace: {e}"));
}

/// `kill` and `wait` return at the run's end, with the recording still
/// closing; the recording then ends `Complete`.
#[test]
fn kill_and_wait_return_while_the_recording_is_closing() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = Home::new();
    let gate = home.path().join("sync-gate");
    let _open = OpenGate(gate.clone());

    // A run `kill` ends, then one that ends by itself for `wait`.
    start_held(&home, "k1", &gate, &["cmd.exe", "/q", "/k"]);
    wait_running(&home, "k1");
    harness::wait_log_tail(&home, "k1", ">");
    let out = tendr(&home)
        .env("TENDR_TEST_KILL_WAIT_MS", HANG.as_millis().to_string())
        .args(["kill", "k1"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let killed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(killed["status"], "Exited", "{killed}");
    assert_closing(&home, "k1");

    start_held(&home, "w1", &gate, &["cmd.exe", "/c", "echo pty-hello"]);
    let out = tendr(&home)
        .args(["wait", "--timeout", &HANG.as_secs().to_string(), "w1"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let metas: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(metas[0]["status"], "Exited", "{metas}");
    assert_closing(&home, "w1");

    std::fs::write(&gate, b"").unwrap();
    for name in ["k1", "w1"] {
        let closed = wait_closed(&home, name);
        assert_eq!(recording_state(&closed), "Complete", "{closed}");
    }
}

/// `export` of a recording its sidecar is still closing says it is waiting,
/// then exports the closed recording.
#[test]
fn export_waits_for_the_close_then_succeeds() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = Home::new();
    let gate = home.path().join("sync-gate");
    let _open = OpenGate(gate.clone());

    start_held(&home, "e1", &gate, &["cmd.exe", "/c", "echo exported-text"]);
    assert_closing(&home, "e1");

    let mut export = Command::new(env!("CARGO_BIN_EXE_tendr"))
        .env("HOME", home.path())
        .arg("export")
        .arg(session_dir(&home, "e1"))
        .args(["--format", "asciicast"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(export.stderr.take().unwrap());
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    assert!(line.contains("waiting for the run's sidecar"), "{line:?}");
    assert!(
        export.try_wait().unwrap().is_none(),
        "export finished while the recording was still closing"
    );

    std::fs::write(&gate, b"").unwrap();
    let status = export.wait().unwrap();
    let mut cast = String::new();
    export
        .stdout
        .as_mut()
        .unwrap()
        .read_to_string(&mut cast)
        .unwrap();
    assert!(status.success(), "export failed");
    assert!(cast.contains("exported-text"), "{cast}");
    assert_eq!(recording_state(&read_meta(&home, "e1")), "Complete");
}
