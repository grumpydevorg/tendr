//! A PTY run and its recording have separate lifecycles: the run is final at
//! its terminal record, the recording at `Complete` or `Stopped`, which its
//! sidecar writes after closing it, holding the session lock. `kill`, `wait`
//! and `start --replace` do not wait for the close; `export` does; a sidecar
//! that dies mid-close leaves the next reader to stop the recording.
//!
//! A test holds the close open with `TENDR_TEST_RECORDING_SYNC_GATE`: the
//! recording's last sync waits for the gate file, so the close lasts exactly
//! as long as the test says, whatever the load.

#![cfg(unix)]

mod harness;
use harness::Home;

use harness::{HANG, Observation, OpenGate, poll_until, read_events, tendr, wait_log_tail};
use harness::{recorded_output, wait_run_ended, wait_running, wait_terminal_quiescent};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

static SERIAL: Mutex<()> = Mutex::new(());

fn session_dir(root: &Home, name: &str) -> std::path::PathBuf {
    root.path().join(format!(".tendr/sessions/default/{name}"))
}

fn read_meta_json(root: &Home, name: &str) -> serde_json::Value {
    let path = session_dir(root, name).join("meta.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// `start --pty` of `sh -c script`, its recording's close held at `gate`
/// until the file exists. The recorder waits for the sync, and the gate holds,
/// longer than any wait a test makes (`3 × HANG`, `4 × HANG`), so only what
/// the test does ends the close.
fn start_held(root: &Home, name: &str, gate: &Path, script: &str) {
    tendr(root)
        .env("TENDR_TEST_RECORDING_SYNC_GATE", gate)
        .env(
            "TENDR_TEST_RECORDING_CLOSE_TIMEOUT_MS",
            (3 * HANG).as_millis().to_string(),
        )
        .env(
            "TENDR_TEST_GATE_BOUND_MS",
            (4 * HANG).as_millis().to_string(),
        )
        .args(["start", name, "--pty", "--", "sh", "-c", script])
        .assert()
        .success();
}

/// `kill`, waiting up to the hang deadline for the sidecar to record it.
fn kill(root: &Home, name: &str) -> serde_json::Value {
    let out = tendr(root)
        .env("TENDR_TEST_KILL_WAIT_MS", HANG.as_millis().to_string())
        .args(["kill", name])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("kill prints meta")
}

fn recording_state(meta: &serde_json::Value) -> &str {
    meta["pty"]["recording"]["state"]
        .as_str()
        .expect("a recording state")
}

/// Wait for the recording to leave `Recording`, which its sidecar writes
/// once the close ends.
fn wait_closed(root: &Home, name: &str) -> serde_json::Value {
    poll_until(HANG, Duration::from_millis(20), || {
        let meta = read_meta_json(root, name);
        if recording_state(&meta) == "Recording" {
            Observation::Pending("still Recording".to_owned())
        } else {
            Observation::Ready(meta)
        }
    })
    .unwrap_or_else(|e| panic!("waiting for {name}'s recording to close: {e}"))
}

fn event_kinds(root: &Home, name: &str) -> Vec<String> {
    read_events(root, name)
        .iter()
        .map(|e| e["kind"].as_str().unwrap().to_owned())
        .collect()
}

/// `kill` returns on the run's end, not the recording's: with the close held
/// open it prints a terminal run whose recording is still `Recording` and
/// whose session its sidecar still holds. The recording then ends `Complete`
/// with its sequences, and no event follows the run's terminal event.
#[test]
fn kill_returns_while_the_recording_is_still_closing() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let gate = root.path().join("sync-gate");
    let _open = OpenGate(gate.clone());

    start_held(&root, "k1", &gate, "echo hi; sleep 3600");
    wait_running(&root, "k1");
    wait_log_tail(&root, "k1", "hi");

    let killed = kill(&root, "k1");
    assert_eq!(killed["status"], "Exited", "{killed}");
    assert_eq!(killed["reason"], "Killed", "{killed}");
    assert_eq!(recording_state(&killed), "Recording", "{killed}");

    // The same on disk, with the sidecar holding the session for the close.
    let meta = wait_run_ended(&root, "k1");
    assert_eq!(recording_state(&meta), "Recording", "{meta}");
    let dir = tendr::session::open_raw(
        &tendr::session::SessionRoot::new(root.path().join(".tendr/sessions")),
        &tendr::model::ids::Namespace::new("default").unwrap(),
        &tendr::model::ids::SessionName::new("k1").unwrap(),
    )
    .unwrap();
    assert!(tendr::session::is_locked(&dir).unwrap());

    std::fs::write(&gate, b"").unwrap();
    let closed = wait_closed(&root, "k1");
    assert_eq!(recording_state(&closed), "Complete", "{closed}");
    let recording = &closed["pty"]["recording"];
    assert!(recording["last_recorded_sequence"].is_u64(), "{recording}");
    assert!(recording["last_synced_sequence"].is_u64(), "{recording}");
    assert_eq!(closed["status"], "Exited", "the run's end is unchanged");
    assert!(closed.get("warnings").is_none(), "{closed}");
    drop(wait_terminal_quiescent(&root, "k1"));
    assert!(String::from_utf8_lossy(&recorded_output(&root, "k1")).contains("hi"));

    let kinds = event_kinds(&root, "k1");
    assert_eq!(
        kinds.last().map(String::as_str),
        Some("run.killed"),
        "{kinds:?}"
    );
    assert!(!kinds.iter().any(|k| k == "recording.stopped"), "{kinds:?}");
}

/// `wait` is likewise done at the run's end, and says so with the
/// recording still `Recording`.
#[test]
fn wait_returns_while_the_recording_is_still_closing() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let gate = root.path().join("sync-gate");
    let _open = OpenGate(gate.clone());

    start_held(&root, "w1", &gate, "echo hi");
    let out = tendr(&root)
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
    assert_eq!(recording_state(&metas[0]), "Recording", "{metas}");
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("still holds the session lock"),
        "a close is not a late release: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    std::fs::write(&gate, b"").unwrap();
    assert_eq!(recording_state(&wait_closed(&root, "w1")), "Complete");
}

/// `export` of a recording its sidecar is still closing waits for the close,
/// then exports it whole.
#[test]
fn export_waits_for_the_close_then_succeeds() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let gate = root.path().join("sync-gate");
    let _open = OpenGate(gate.clone());

    start_held(&root, "e1", &gate, "echo exported-text");
    let meta = wait_run_ended(&root, "e1");
    assert_eq!(recording_state(&meta), "Recording", "{meta}");

    let mut export = Command::new(assert_cmd::cargo::cargo_bin("tendr"))
        .env("HOME", root.path())
        .arg("export")
        .arg(session_dir(&root, "e1"))
        .args(["--format", "asciicast"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The recording is held open, so the export cannot be done: it says it is
    // waiting, and does not finish.
    let mut stderr = std::io::BufReader::new(export.stderr.take().unwrap());
    let mut line = String::new();
    std::io::BufRead::read_line(&mut stderr, &mut line).unwrap();
    assert!(line.contains("waiting for the run's sidecar"), "{line:?}");
    assert!(
        export.try_wait().unwrap().is_none(),
        "export finished while the recording was still closing"
    );

    std::fs::write(&gate, b"").unwrap();
    let status = export.wait().unwrap();
    let mut cast = String::new();
    std::io::Read::read_to_string(export.stdout.as_mut().unwrap(), &mut cast).unwrap();
    assert!(status.success(), "export failed");
    assert!(cast.contains("exported-text"), "{cast}");
    assert_eq!(recording_state(&read_meta_json(&root, "e1")), "Complete");
}

/// An export that the close outlasts says so, and fails.
#[test]
fn export_fails_when_the_recording_stays_open() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let gate = root.path().join("sync-gate");
    let _open = OpenGate(gate.clone());

    start_held(&root, "e2", &gate, "echo hi");
    wait_run_ended(&root, "e2");

    let out = tendr(&root)
        .env("TENDR_TEST_CLOSE_WAIT_MS", "300")
        .arg("export")
        .arg(session_dir(&root, "e2"))
        .args(["--format", "asciicast"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty(), "no partial export");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("still closing"), "{stderr}");
}

/// Crash a PTY sidecar after it has written the run's terminal record, before
/// it closes the recording; leave its residue to the test.
fn crash_mid_close(root: &Home, name: &str) {
    tendr(root)
        .env("TENDR_TEST_ABORT", "before_recording_close")
        .args(["start", name, "--pty", "--", "sh", "-c", "echo hi"])
        .assert()
        .success();
    // Holding the lock proves the sidecar is gone; release it for the reader.
    drop(wait_terminal_quiescent(root, name));
    let meta = read_meta_json(root, name);
    assert_eq!(meta["status"], "Exited", "{meta}");
    assert_eq!(
        recording_state(&meta),
        "Recording",
        "the crash leaves the run final and the recording open: {meta}"
    );
}

fn assert_stopped_as_lost(root: &Home, name: &str) {
    let meta = read_meta_json(root, name);
    let recording = &meta["pty"]["recording"];
    assert_eq!(recording["state"], "Stopped", "{recording}");
    assert_eq!(recording["reason"], "sidecar_lost", "{recording}");
    assert_eq!(meta["status"], "Exited", "the run's end is untouched");
    let kinds = event_kinds(root, name);
    assert_eq!(
        kinds.last().map(String::as_str),
        Some("run.exited"),
        "{kinds:?}"
    );
    assert!(!kinds.iter().any(|k| k == "recording.stopped"), "{kinds:?}");
}

/// The first reader of a run whose sidecar died closing its recording stops
/// the recording as `sidecar_lost`, in `meta.json`, and the run stays as it
/// ended.
#[test]
fn status_stops_a_recording_whose_sidecar_died_closing_it() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    crash_mid_close(&root, "c1");

    let out = tendr(&root).args(["status", "c1"]).output().unwrap();
    assert!(out.status.success());
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["status"], "Exited", "{status}");
    assert_eq!(status["pty"]["recording"]["state"], "Stopped", "{status}");
    assert_stopped_as_lost(&root, "c1");
}

/// `export` is such a reader too: it stops the recording, then exports what
/// the sidecar left.
#[test]
fn export_stops_a_recording_whose_sidecar_died_closing_it_and_exports_it() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    crash_mid_close(&root, "c2");

    let out = tendr(&root)
        .arg("export")
        .arg(session_dir(&root, "c2"))
        .args(["--format", "asciicast"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with("{\"version\": 2"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_stopped_as_lost(&root, "c2");
}

/// `start --replace` does not wait out a close: the old sidecar is stopped
/// and the session replaced, while the close is still held open.
#[test]
fn replace_cuts_a_recording_close_short() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let gate = root.path().join("sync-gate");
    let _open = OpenGate(gate.clone());

    start_held(&root, "r1", &gate, "echo hi; sleep 3600");
    wait_running(&root, "r1");
    wait_log_tail(&root, "r1", "hi");
    let old = kill(&root, "r1");
    assert_eq!(recording_state(&old), "Recording", "{old}");
    let old_sidecar = old["sidecar"]["pid"].as_i64().unwrap() as i32;
    assert!(harness::process_running(old_sidecar), "it is closing");

    // The gate stays closed: only the replacement's stop of the old sidecar
    // can end the close, within `REPLACE_WAIT` (here the hang deadline).
    let out = tendr(&root)
        .env("TENDR_TEST_REPLACE_WAIT_MS", HANG.as_millis().to_string())
        .env("TENDR_TEST_RELEASE_GRACE_MS", "200")
        .args(["start", "--replace", "r1", "--", "sleep", "3600"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let new: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_ne!(new["run_id"], old["run_id"], "a new run");
    assert_eq!(new["status"], "Running", "{new}");
    harness::wait_pid_dead(old_sidecar);
}

/// A recording that stalls in the close stops after the run's end: the run's
/// terminal record is already written, and the stop reaches `meta.json` with
/// its warning, as the recording's end. No `recording.stopped` event follows
/// the run's terminal event.
#[test]
fn a_recording_that_stalls_in_the_close_is_stopped_after_the_run_ended() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let gate = root.path().join("sync-gate");
    let _open = OpenGate(gate.clone());

    tendr(&root)
        .env("TENDR_TEST_RECORDING_SYNC_GATE", &gate)
        .env("TENDR_TEST_RECORDING_CLOSE_TIMEOUT_MS", "300")
        .env(
            "TENDR_TEST_GATE_BOUND_MS",
            (2 * HANG).as_millis().to_string(),
        )
        .args(["start", "s1", "--pty", "--", "sh", "-c", "echo hi"])
        .assert()
        .success();

    let closed = wait_closed(&root, "s1");
    let recording = &closed["pty"]["recording"];
    assert_eq!(recording["state"], "Stopped", "{recording}");
    assert_eq!(recording["reason"], "stalled", "{recording}");
    assert_eq!(closed["status"], "Exited", "{closed}");
    let warnings = closed["warnings"].to_string();
    assert!(warnings.contains("recording stopped"), "{warnings}");

    let kinds = event_kinds(&root, "s1");
    assert_eq!(
        kinds.last().map(String::as_str),
        Some("run.exited"),
        "{kinds:?}"
    );
    assert!(!kinds.iter().any(|k| k == "recording.stopped"), "{kinds:?}");
}

/// `prune` never deletes a recording its sidecar is still closing: the locked
/// session counts as live, and the recording is kept.
#[test]
fn prune_keeps_a_recording_that_is_still_closing() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let gate = root.path().join("sync-gate");
    let _open = OpenGate(gate.clone());

    start_held(&root, "p1", &gate, "echo hi");
    wait_run_ended(&root, "p1");

    let out = tendr(&root)
        .args(["prune", "--recordings-max", "0"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"action\":\"skip\""), "{stdout}");
    assert!(!stdout.contains("\"action\":\"delete\""), "{stdout}");
    let meta = read_meta_json(&root, "p1");
    assert!(
        meta["pty"]["recording"].get("deleted_at").is_none(),
        "{meta}"
    );
}

/// `prune` of a recording whose sidecar died closing it first stops it as
/// `sidecar_lost`, so the entry it marks deleted is not left `Recording`.
#[test]
fn prune_stops_a_lost_recording_before_it_deletes_it() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    crash_mid_close(&root, "p2");

    let out = tendr(&root)
        .args(["prune", "--recordings-max", "0"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"action\":\"delete\""), "{stdout}");
    let meta = read_meta_json(&root, "p2");
    let recording = &meta["pty"]["recording"];
    assert_eq!(recording["state"], "Stopped", "{recording}");
    assert_eq!(recording["reason"], "sidecar_lost", "{recording}");
    assert!(recording.get("deleted_at").is_some(), "{recording}");
    let dir = session_dir(&root, "p2").join(recording["dir"].as_str().unwrap());
    assert!(!dir.exists(), "the segments are deleted");
}

/// `kill` of a session that has already ended settles a recording its sidecar
/// died closing, as `status` does.
#[test]
fn kill_of_an_ended_run_stops_a_recording_its_sidecar_died_closing() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    crash_mid_close(&root, "c3");

    let out = tendr(&root).args(["kill", "c3"]).output().unwrap();
    assert!(out.status.success());
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(meta["pty"]["recording"]["state"], "Stopped", "{meta}");
    assert_stopped_as_lost(&root, "c3");
}

/// So does `wait`.
#[test]
fn wait_stops_a_recording_whose_sidecar_died_closing_it() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    crash_mid_close(&root, "c4");

    let out = tendr(&root).args(["wait", "c4"]).output().unwrap();
    assert!(out.status.success());
    let metas: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(metas[0]["pty"]["recording"]["state"], "Stopped", "{metas}");
    assert_stopped_as_lost(&root, "c4");
}

/// A sidecar whose write of the recording's end fails leaves the run ended
/// and the recording `Recording` with no lock held: the next reader stops it
/// as `sidecar_lost`.
#[test]
fn a_recording_end_that_cannot_be_written_is_stopped_by_the_next_reader() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    tendr(&root)
        .env("TENDR_TEST_FAIL", "recording_meta")
        .args(["start", "f1", "--pty", "--", "sh", "-c", "echo hi"])
        .assert()
        .success();
    drop(wait_terminal_quiescent(&root, "f1"));
    assert_eq!(recording_state(&read_meta_json(&root, "f1")), "Recording");

    let out = tendr(&root).args(["status", "f1"]).output().unwrap();
    assert!(out.status.success());
    assert_stopped_as_lost(&root, "f1");
}

/// Foreground `run` waits for the close of a PTY run's recording, as its
/// sidecar may live only as long as the caller: it says so, then exits 0
/// once the recording is `Complete`.
#[test]
fn foreground_run_waits_for_the_close_then_exits_0() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let gate = root.path().join("sync-gate");
    let _open = OpenGate(gate.clone());

    let mut run = Command::new(assert_cmd::cargo::cargo_bin("tendr"))
        .env("HOME", root.path())
        .env("TENDR_TEST_RECORDING_SYNC_GATE", &gate)
        .env(
            "TENDR_TEST_RECORDING_CLOSE_TIMEOUT_MS",
            (3 * HANG).as_millis().to_string(),
        )
        .env(
            "TENDR_TEST_GATE_BOUND_MS",
            (4 * HANG).as_millis().to_string(),
        )
        .args(["run", "fr1", "--pty", "--", "sh", "-c", "echo hi"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = std::io::BufReader::new(run.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("waiting for the run's sidecar") {
        line.clear();
        let n = std::io::BufRead::read_line(&mut stderr, &mut line).unwrap();
        assert!(n > 0, "run ended without waiting for the close");
    }
    assert!(
        run.try_wait().unwrap().is_none(),
        "run returned while the recording was still closing"
    );

    std::fs::write(&gate, b"").unwrap();
    assert!(run.wait().unwrap().success());
    assert_eq!(recording_state(&read_meta_json(&root, "fr1")), "Complete");
}

/// A PTY run whose terminal meta write fails still ends with the terminal
/// record: the close's write carries it, so nothing has to heal it from the
/// event log.
#[test]
fn a_terminal_write_that_fails_is_carried_by_the_closes_write() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    tendr(&root)
        .env("TENDR_TEST_FAIL", "terminal_meta")
        .args(["start", "t1", "--pty", "--", "sh", "-c", "echo hi"])
        .assert()
        .success();
    let meta = harness::wait_terminal(&root, "t1");
    assert_eq!(meta["status"], "Exited", "{meta}");
    assert_eq!(recording_state(&meta), "Complete", "{meta}");
    assert_eq!(
        meta["transition_provenance"]["evidence"][0], "sidecar_write",
        "written by the sidecar, not healed from the event log: {meta}"
    );
}
