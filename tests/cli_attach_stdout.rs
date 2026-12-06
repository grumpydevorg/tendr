//! `attach --read-only` with no terminal, against a real sidecar: stdout
//! carries the run's output and nothing else, stdin is never read, and the
//! exit code says how the attach ended.
#![cfg(unix)]

mod harness;
use harness::Home;

use harness::{BURST, HANG, Observation, assert_prefix_of_the_burst, poll_until, tendr};
use std::io::{Read, Seek, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tendr::attach_proto::{Frame, Mode, Version, read_frame, write_frame};

static SERIAL: Mutex<()> = Mutex::new(());

/// The sidecar's environment that makes the run's end wait for its viewers
/// to be sent the last of its output for as long as load can delay them,
/// in place of the 2 s after which it cuts a viewer off (exit 84). For
/// tests whose viewers read all along and must get every byte; the wait
/// ends as soon as they have. Tests of that cut-off keep the default.
fn run_end_flush_outlasting_load() -> (&'static str, String) {
    ("TENDR_TEST_RUN_END_FLUSH_MS", HANG.as_millis().to_string())
}

/// [`start`] with [`run_end_flush_outlasting_load`].
fn start_flushing_all(root: &Home, session: &str, script: &str) {
    let (key, value) = run_end_flush_outlasting_load();
    start(root, session, script, &[(key, &value)]);
}

fn session_dir(root: &Home, session: &str) -> PathBuf {
    root.path()
        .join(format!(".tendr/sessions/default/{session}"))
}

/// Start a PTY session running `script` under `sh -c`, with `env` set for
/// the sidecar, and wait for its attach socket.
fn start(root: &Home, session: &str, script: &str, env: &[(&str, &str)]) {
    let mut start = tendr(root);
    for (key, value) in env {
        start.env(key, value);
    }
    let output = start
        .args(["start", session, "--pty", "--", "sh", "-c", script])
        .output()
        .unwrap();
    assert!(output.status.success(), "start {session}: {output:?}");
    harness::wait_running(root, session);
    socket(root, session);
}

fn socket(root: &Home, session: &str) -> PathBuf {
    let dir = session_dir(root, session);
    poll_until(
        HANG,
        Duration::from_millis(50),
        || match tendr::attach_proto::read_sock_path(&dir) {
            Some(path) => Observation::Ready(path),
            None => Observation::Pending("no attach socket yet".to_owned()),
        },
    )
    .unwrap()
}

fn touch(path: &Path) {
    std::fs::write(path, b"").unwrap();
}

/// `tendr attach --read-only <session>` with `stdin`, stdout and stderr
/// piped, and `env` set.
fn attach(root: &Home, session: &str, stdin: Stdio, env: &[(&str, &str)]) -> Child {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin("tendr"));
    cmd.env("HOME", root.path())
        .env_remove("TENDR_TEST_ATTACH_TERMINAL")
        .args(["attach", "--read-only", session])
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.spawn().unwrap()
}

/// Read `stdout` until what was read contains `marker`.
fn read_until(stdout: &mut ChildStdout, marker: &str) -> Vec<u8> {
    let mut read = Vec::new();
    let mut buf = [0u8; 4096];
    while !String::from_utf8_lossy(&read).contains(marker) {
        let n = stdout.read(&mut buf).unwrap();
        assert!(n > 0, "stdout ended before {marker:?}: {read:?}");
        read.extend_from_slice(&buf[..n]);
    }
    read
}

/// Wait for `child` to exit, killing it at [`HANG`], and return its code
/// and stderr.
fn finish(mut child: Child) -> (Option<i32>, String) {
    let status = poll_until(HANG, Duration::from_millis(20), || {
        match child.try_wait().unwrap() {
            Some(status) => Observation::Ready(status),
            None => Observation::Pending("attach still running".to_owned()),
        }
    })
    .unwrap_or_else(|e| {
        let _ = child.kill();
        panic!("attach did not exit: {e}");
    });
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    (status.code(), stderr)
}

/// A child that turns no terminal modes on: ticks until `go` exists, then
/// prints a payload and ends.
fn ticking_then(go: &Path, then: &str) -> String {
    format!(
        "while [ ! -f '{go}' ]; do echo tick; sleep 0.05; done; {then}",
        go = go.display()
    )
}

#[test]
fn stdout_is_exactly_the_runs_output_and_stdin_is_never_read() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let go = root.path().join("go");
    start_flushing_all(
        &root,
        "ro-out",
        &ticking_then(
            &go,
            "i=0; while [ $i -lt 200 ]; do echo line-$i; i=$((i+1)); done; echo ALL-DONE",
        ),
    );
    // Typed-ahead data a reader of stdin would consume: its shared file
    // offset shows whether anything read it.
    let mut stdin = tempfile::tempfile().unwrap();
    stdin.write_all(b"would be typed\x1c\x64").unwrap();
    stdin.rewind().unwrap();

    let mut child = attach(
        &root,
        "ro-out",
        Stdio::from(stdin.try_clone().unwrap()),
        &[],
    );
    let mut stdout = child.stdout.take().unwrap();
    let mut out = read_until(&mut stdout, "tick");
    touch(&go);
    stdout.read_to_end(&mut out).unwrap();
    let (code, stderr) = finish(child);

    assert_eq!(code, Some(0), "the run ended; stderr: {stderr}");
    let recording = harness::recorded_output(&root, "ro-out");
    assert!(
        recording.ends_with(&out),
        "stdout is not the recording from the attach on:\n{}",
        String::from_utf8_lossy(&out)
    );
    assert!(String::from_utf8_lossy(&out).contains("line-199\r\nALL-DONE\r\n"));
    assert_eq!(stdin.stream_position().unwrap(), 0, "stdin was read");
}

#[test]
fn stdout_gets_the_mode_replay_but_no_resets_when_leaving() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let go = root.path().join("go");
    // Bracketed paste on, then ticks, then the end.
    let script = format!(
        "printf '\\033[?2004h'; {}",
        ticking_then(&go, "echo ALL-DONE")
    );
    start_flushing_all(&root, "ro-modes", &script);

    let mut child = attach(&root, "ro-modes", Stdio::null(), &[]);
    let mut stdout = child.stdout.take().unwrap();
    let mut out = read_until(&mut stdout, "tick");
    touch(&go);
    stdout.read_to_end(&mut out).unwrap();
    let (code, stderr) = finish(child);

    assert_eq!(code, Some(0), "the run ended; stderr: {stderr}");
    assert!(
        out.starts_with(b"\x1b[?2004h"),
        "no mode replay first: {:?}",
        String::from_utf8_lossy(&out)
    );
    assert!(
        out.ends_with(b"ALL-DONE\r\n"),
        "stdout does not end with the run's last output: {:?}",
        String::from_utf8_lossy(&out)
    );
}

#[test]
fn a_watcher_cut_off_while_its_consumer_stalls_exits_84() {
    // Far smaller than the flood, so the stalled attach falls behind it.
    const RING: &str = "1048576";
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let (go, end) = (root.path().join("go"), root.path().join("end"));
    let line = "0123456789abcdef".repeat(62);
    let flood = format!(
        "i=0; while [ $i -lt 300 ]; do yes {line} | head -n 10; i=$((i+1)); done; \
         echo ALL-DONE; while [ ! -f '{end}' ]; do sleep 0.05; done",
        end = end.display()
    );
    start(
        &root,
        "ro-cut",
        &ticking_then(&go, &flood),
        &[("TENDR_TEST_OUTPUT_RING_BYTES", RING)],
    );

    let mut child = attach(&root, "ro-cut", Stdio::null(), &[]);
    let mut stdout = child.stdout.take().unwrap();
    read_until(&mut stdout, "tick");
    // Stall: read nothing while the run floods past the ring.
    touch(&go);
    poll_until(HANG, Duration::from_millis(100), || {
        if harness::logged_output(&root, "ro-cut").contains("ALL-DONE") {
            Observation::Ready(())
        } else {
            Observation::Pending("no ALL-DONE yet".to_owned())
        }
    })
    .unwrap();
    let mut out = Vec::new();
    stdout.read_to_end(&mut out).unwrap();
    let (code, stderr) = finish(child);
    touch(&end);
    harness::wait_terminal(&root, "ro-cut");

    assert_eq!(
        code,
        Some(84),
        "cut off while the run went on; stderr: {stderr}"
    );
    assert!(!stderr.is_empty(), "the cut-off is reported on stderr");
    assert!(
        !String::from_utf8_lossy(&out).contains("tendr:"),
        "a notice reached stdout"
    );
}

/// Connect a raw watcher: the connection, if the sidecar admitted it.
fn watcher_admitted(root: &Home, session: &str) -> Option<UnixStream> {
    let mut stream = UnixStream::connect(socket(root, session)).unwrap();
    write_frame(
        &mut stream,
        &Frame::Hello {
            version: Version::V2,
            mode: Mode::Watch,
        },
    )
    .unwrap();
    match read_frame(&mut stream).unwrap() {
        Frame::Watching(_) => Some(stream),
        _ => None,
    }
}

#[test]
fn a_consumer_that_closes_early_detaches_the_watcher_and_exits_1() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let end = root.path().join("end");
    start(&root, "ro-pipe", &ticking_then(&end, "true"), &[]);

    // Seven watchers and the attach fill the run's watcher pool.
    let others: Vec<UnixStream> = (0..7)
        .map(|i| watcher_admitted(&root, "ro-pipe").unwrap_or_else(|| panic!("watcher {i}")))
        .collect();
    let mut child = attach(&root, "ro-pipe", Stdio::null(), &[]);
    let mut stdout = child.stdout.take().unwrap();
    read_until(&mut stdout, "tick");
    assert!(
        watcher_admitted(&root, "ro-pipe").is_none(),
        "the pool is full"
    );
    drop(stdout);
    let (code, stderr) = finish(child);

    assert_eq!(code, Some(1), "stderr: {stderr}");
    // The sidecar let the attach go: its slot takes a new watcher.
    let freed = poll_until(HANG, Duration::from_millis(50), || {
        match watcher_admitted(&root, "ro-pipe") {
            Some(stream) => Observation::Ready(stream),
            None => Observation::Pending("the attach's slot is still held".to_owned()),
        }
    });
    touch(&end);
    harness::wait_terminal(&root, "ro-pipe");
    drop(others);
    freed.unwrap();
}

#[test]
fn sigterm_ends_the_attach_with_1_while_stdin_would_block() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let end = root.path().join("end");
    start(&root, "ro-term", &ticking_then(&end, "true"), &[]);

    // A stdin that blocks any read, held open for the whole attach.
    let (stdin_read, stdin_write) = rustix::pipe::pipe().unwrap();
    let mut child = attach(&root, "ro-term", Stdio::from(stdin_read), &[]);
    let mut stdout = child.stdout.take().unwrap();
    read_until(&mut stdout, "tick");
    // SAFETY: kill(2) on the child's pid, which has not been reaped.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let reading = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        out
    });
    let (code, stderr) = finish(child);
    let out = reading.join().unwrap();
    drop(stdin_write);
    touch(&end);
    harness::wait_terminal(&root, "ro-term");

    assert_eq!(code, Some(1), "stderr: {stderr}");
    assert!(stderr.contains("SIGTERM"), "stderr: {stderr}");
    assert!(
        !String::from_utf8_lossy(&out).contains("SIGTERM"),
        "the notice reached stdout"
    );
}

/// Every viewer that is behind when the run ends gets the run's last bytes:
/// the session sends each, the controller and the watchers, everything up to
/// the run's final offset before it closes their connections, waiting a
/// moment for one slow to read.
#[test]
fn every_viewer_behind_at_the_runs_end_gets_its_last_bytes() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let go = root.path().join("go");
    start_flushing_all(
        &root,
        "ro-flush",
        &ticking_then(
            &go,
            &format!("yes {} | head -n 40000; printf LAST-BYTES", "y".repeat(62)),
        ),
    );
    // A version 2 controller that reads nothing until the run has ended.
    let mut controller = UnixStream::connect(socket(&root, "ro-flush")).unwrap();
    write_frame(
        &mut controller,
        &Frame::Hello {
            version: Version::V2,
            mode: Mode::Attach,
        },
    )
    .unwrap();
    assert!(matches!(
        read_frame(&mut controller),
        Ok(Frame::AcceptedV2(_))
    ));

    let mut child = attach(&root, "ro-flush", Stdio::null(), &[]);
    let mut stdout = child.stdout.take().unwrap();
    let mut out = read_until(&mut stdout, "tick");
    // Behind at the end: nothing read until the run has written its last
    // bytes and ended, well within the session's wait for its viewers
    // (stretched past anything load can do). The sleep waits out the run's
    // end after its last bytes; under load reading may start before it,
    // which only lets the test pass without the viewers being behind at
    // the end, never fail.
    touch(&go);
    harness::wait_log_tail(&root, "ro-flush", "LAST-BYTES");
    std::thread::sleep(Duration::from_millis(500));
    // Both read at once, as two clients would.
    let controller = std::thread::spawn(move || {
        let mut controlled = Vec::new();
        while let Ok(frame) = read_frame(&mut controller) {
            if let Frame::Output { bytes, .. } = frame {
                controlled.extend(bytes);
            }
        }
        controlled
    });
    stdout.read_to_end(&mut out).unwrap();
    let (code, stderr) = finish(child);
    let controlled = controller.join().unwrap();

    assert_eq!(code, Some(0), "the run ended; stderr: {stderr}");
    let recording = harness::recorded_output(&root, "ro-flush");
    for (who, got) in [("the watcher", &out), ("the controller", &controlled)] {
        assert!(
            got.ends_with(b"LAST-BYTES"),
            "{who} ends short of the run's last bytes: {:?}",
            String::from_utf8_lossy(&got[got.len().saturating_sub(80)..])
        );
        assert!(
            recording.ends_with(got),
            "{who} did not get the recording's end"
        );
    }
}

/// A child that writes a burst and exits at once: a piped watcher reading
/// all along gets the whole burst, through the marker that ends it, and
/// exits 0, told by the session where the run's output ended.
#[test]
fn a_burst_as_the_run_ends_reaches_a_piped_watcher_through_its_marker() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let go = root.path().join("go");
    start_flushing_all(&root, "ro-burst", &ticking_then(&go, BURST));

    let mut child = attach(&root, "ro-burst", Stdio::null(), &[]);
    let mut stdout = child.stdout.take().unwrap();
    let mut out = read_until(&mut stdout, "tick");
    touch(&go);
    stdout.read_to_end(&mut out).unwrap();
    let (code, stderr) = finish(child);

    assert_eq!(code, Some(0), "the run ended; stderr: {stderr}");
    assert!(
        out.ends_with(b"burst-0199999\r\nBURST-END"),
        "stdout ends short of the marker: {:?}",
        String::from_utf8_lossy(&out[out.len().saturating_sub(80)..])
    );
    let recording = harness::recorded_output(&root, "ro-burst");
    assert!(
        recording.ends_with(&out),
        "stdout is not the recording's end"
    );
}

/// A watcher whose consumer reads nothing from the burst at the run's end
/// until well past the session's wait for its viewers is cut off then: it
/// exits 84, saying how much of the output it had, and stdout is the
/// recording up to where it stopped. Without the session's end of output it
/// read the run's end in `meta.json` and exited 0, short.
#[test]
fn a_watcher_stalled_past_the_run_end_flush_exits_84() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let go = root.path().join("go");
    start(&root, "ro-stall", &ticking_then(&go, BURST), &[]);

    let mut child = attach(&root, "ro-stall", Stdio::null(), &[]);
    let mut stdout = child.stdout.take().unwrap();
    let mut out = read_until(&mut stdout, "tick");
    touch(&go);
    // The run's end is recorded only once the session has waited for its
    // viewers and shut their connections.
    harness::wait_terminal(&root, "ro-stall");
    stdout.read_to_end(&mut out).unwrap();
    let (code, stderr) = finish(child);

    assert_eq!(code, Some(84), "cut off at the run's end; stderr: {stderr}");
    assert!(stderr.contains("cut this read-only attach off"), "{stderr}");
    assert!(stderr.contains("bytes of the run's output"), "{stderr}");
    assert!(
        !String::from_utf8_lossy(&out).contains("tendr:"),
        "a notice reached stdout"
    );
    assert_prefix_of_the_burst(&harness::recorded_output(&root, "ro-stall"), &out);
}

/// A sidecar started by a tendr from before the end of output, emulated at
/// the frame level in front of `session`'s real one: a hello of version 3
/// is refused with the protocol class, as that decoder refuses it, and any
/// other first frame is passed through to the real sidecar, which serves
/// it as the old one would. Returns the hellos it was sent.
fn sidecar_before_output_end(root: &Home, session: &str) -> Arc<Mutex<Vec<Vec<u8>>>> {
    use tendr::attach_proto::{MSG_HELLO, RejectClass, read_msg, write_msg};
    let real = socket(root, session);
    let sock = root.path().join("old.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hellos = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut client in listener.incoming().map_while(Result::ok) {
            let Ok((msg_type, payload)) = read_msg(&mut client) else {
                continue;
            };
            hellos.lock().unwrap().push(payload.clone());
            if msg_type == MSG_HELLO && payload.first() == Some(&3) {
                let refusal = Frame::Rejected {
                    class: RejectClass::Protocol,
                    reason: "unsupported attach protocol version or mode".to_owned(),
                };
                let _ = write_frame(&mut client, &refusal);
                let _ = client.shutdown(std::net::Shutdown::Both);
                continue;
            }
            let mut sidecar = UnixStream::connect(&real).unwrap();
            write_msg(&mut sidecar, msg_type, &payload).unwrap();
            let (mut from_client, mut to_sidecar) =
                (client.try_clone().unwrap(), sidecar.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut from_client, &mut to_sidecar);
                let _ = to_sidecar.shutdown(std::net::Shutdown::Both);
            });
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut sidecar, &mut client);
                let _ = client.flush();
                let _ = client.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    let dir = session_dir(root, session);
    let tmp = dir.join("a.sock.path.test");
    std::fs::write(&tmp, sock.to_str().unwrap()).unwrap();
    std::fs::rename(&tmp, dir.join("a.sock.path")).unwrap();
    seen
}

/// A session whose sidecar cannot report the end of its output refuses the
/// version 3 watch hello; the attach says it again in version 2, and at the
/// run's end goes by `meta.json` as before: all the output, and exit 0.
#[test]
fn a_sidecar_from_before_the_end_of_output_keeps_the_run_end_verdict() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let go = root.path().join("go");
    start_flushing_all(&root, "ro-old", &ticking_then(&go, "echo ALL-DONE"));
    let hellos = sidecar_before_output_end(&root, "ro-old");

    // Going by `meta.json`, the attach counts the close as a cut-off (84)
    // if the run's end is not recorded within 2 s while the socket is still
    // published; stretched past anything load can do to the sidecar, it
    // ends as soon as the end is recorded.
    let run_end_grace = HANG.as_millis().to_string();
    let mut child = attach(
        &root,
        "ro-old",
        Stdio::null(),
        &[("TENDR_TEST_RUN_END_GRACE_MS", &run_end_grace)],
    );
    let mut stdout = child.stdout.take().unwrap();
    let mut out = read_until(&mut stdout, "tick");
    touch(&go);
    stdout.read_to_end(&mut out).unwrap();
    let (code, stderr) = finish(child);

    assert_eq!(code, Some(0), "the run ended; stderr: {stderr}");
    assert!(
        out.ends_with(b"ALL-DONE\r\n"),
        "{:?}",
        String::from_utf8_lossy(&out)
    );
    assert_eq!(*hellos.lock().unwrap(), [vec![3, 4], vec![2, 4]]);
}

/// A watcher whose attach has ended can rely on the run's end being on disk:
/// the session ends its viewers after the terminal record, not before. With
/// the sidecar held just before that record, the attach must still be
/// running; once released, `meta.json` is terminal the moment the attach
/// exits, and `export` waits for the recording's close and returns it whole.
#[test]
fn a_viewers_end_implies_the_terminal_record_and_export_gets_the_whole_recording() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let go = root.path().join("go");
    let terminal_gate = root.path().join("terminal-gate");
    let _open_terminal = harness::OpenGate(terminal_gate.clone());
    let sync_gate = root.path().join("sync-gate");
    let _open_sync = harness::OpenGate(sync_gate.clone());
    let (flush_key, flush) = run_end_flush_outlasting_load();
    // The close lasts until the test opens its gate, however long that takes.
    let long = (3 * HANG).as_millis().to_string();
    let gate_bound = (4 * HANG).as_millis().to_string();
    start(
        &root,
        "viewer-end",
        &ticking_then(&go, "printf LAST-WORDS"),
        &[
            (flush_key, &flush),
            ("TENDR_TEST_TERMINAL_GATE", terminal_gate.to_str().unwrap()),
            (
                "TENDR_TEST_RECORDING_SYNC_GATE",
                sync_gate.to_str().unwrap(),
            ),
            ("TENDR_TEST_RECORDING_CLOSE_TIMEOUT_MS", &long),
            ("TENDR_TEST_GATE_BOUND_MS", &gate_bound),
        ],
    );

    // A raw version 3 watcher, read directly: nothing depends on a
    // subprocess being scheduled in the window under test.
    let mut raw = UnixStream::connect(socket(&root, "viewer-end")).unwrap();
    write_frame(
        &mut raw,
        &Frame::Hello {
            version: Version::V3,
            mode: Mode::Watch,
        },
    )
    .unwrap();
    assert!(matches!(read_frame(&mut raw).unwrap(), Frame::Watching(_)));
    // Reads wait this long for a frame, the window in which none may be an end.
    raw.set_read_timeout(Some(Duration::from_millis(400)))
        .unwrap();
    let mut child = attach(&root, "viewer-end", Stdio::null(), &[]);
    let mut stdout = child.stdout.take().unwrap();
    let mut out = read_until(&mut stdout, "tick");
    touch(&go);
    // The child has ended and the sidecar waits before its terminal record:
    // no viewer may have been told the run ended. The output so far, the
    // last bytes included, is read; an end or a closed connection is not.
    let reached = root.path().join("terminal-gate.reached");
    harness::poll_path_exists(&reached, HANG, Duration::from_millis(20)).unwrap();
    let mut raw_out = Vec::new();
    loop {
        match read_frame(&mut raw) {
            Ok(Frame::Output { bytes, .. } | Frame::Data(bytes)) => raw_out.extend(bytes),
            Ok(Frame::OutputEnd(_)) => {
                panic!("a viewer was told the run ended before its terminal record")
            }
            Ok(_) => {}
            Err(tendr::attach_proto::FrameError::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            Err(e) => panic!("the viewer's connection ended before the terminal record: {e}"),
        }
    }
    let meta = std::fs::read_to_string(session_dir(&root, "viewer-end").join("meta.json")).unwrap();
    assert!(meta.contains("\"Running\""), "{meta}");

    touch(&terminal_gate);
    raw.set_read_timeout(Some(HANG)).unwrap();
    let end = loop {
        match read_frame(&mut raw).unwrap() {
            Frame::Output { bytes, .. } | Frame::Data(bytes) => raw_out.extend(bytes),
            Frame::OutputEnd(offset) => break offset,
            _ => {}
        }
    };
    assert!(
        String::from_utf8_lossy(&raw_out).contains("LAST-WORDS"),
        "the last bytes come before the end: {:?}",
        String::from_utf8_lossy(&raw_out)
    );
    assert!(end > 0);
    stdout.read_to_end(&mut out).unwrap();
    let (code, stderr) = finish(child);
    assert_eq!(code, Some(0), "stderr: {stderr}");

    // Terminal the moment the attach has exited, with the close still held.
    let meta: serde_json::Value = serde_json::from_slice(
        &std::fs::read(session_dir(&root, "viewer-end").join("meta.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(meta["status"], "Exited", "{meta}");
    assert_eq!(meta["pty"]["recording"]["state"], "Recording", "{meta}");

    let mut export = Command::new(assert_cmd::cargo::cargo_bin("tendr"))
        .env("HOME", root.path())
        .arg("export")
        .arg(session_dir(&root, "viewer-end"))
        .args(["--format", "asciicast"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = std::io::BufReader::new(export.stderr.take().unwrap());
    let mut line = String::new();
    std::io::BufRead::read_line(&mut stderr, &mut line).unwrap();
    assert!(line.contains("waiting for the run's sidecar"), "{line:?}");
    assert!(export.try_wait().unwrap().is_none(), "export did not wait");

    touch(&sync_gate);
    // Read before waiting: a full pipe would otherwise stall the export.
    let mut cast = String::new();
    export
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut cast)
        .unwrap();
    let status = export.wait().unwrap();
    assert!(status.success());
    assert!(cast.contains("LAST-WORDS"), "{cast}");
}

/// A viewer is told the run ended only once its terminal record is on disk. If
/// that write fails (here and on its retry), the sidecar cuts the viewers off
/// as a lost sidecar would, with no end notice: a watcher exits 84, not 0.
#[test]
fn a_viewer_is_not_told_the_run_ended_when_its_terminal_record_cannot_be_written() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let go = root.path().join("go");
    let (flush_key, flush_value) = run_end_flush_outlasting_load();
    start(
        &root,
        "viewer-unrecorded",
        &ticking_then(&go, "printf LAST-WORDS"),
        &[
            ("TENDR_TEST_FAIL", "terminal_meta"),
            (flush_key, &flush_value),
        ],
    );
    let mut child = attach(&root, "viewer-unrecorded", Stdio::null(), &[]);
    let mut stdout = child.stdout.take().unwrap();
    let mut out = read_until(&mut stdout, "tick");
    touch(&go);
    stdout.read_to_end(&mut out).unwrap();
    let (code, stderr) = finish(child);
    assert_eq!(code, Some(84), "cut off, not ended; stderr: {stderr}");
    assert!(
        String::from_utf8_lossy(&out).contains("LAST-WORDS"),
        "the run's last output still arrived: {:?}",
        String::from_utf8_lossy(&out)
    );
}

/// The terminal write that fails once and lands on its retry ends the viewers
/// as usual: the end notice, exit 0, and a terminal record the sidecar wrote.
#[test]
fn a_terminal_write_that_lands_on_its_retry_ends_the_viewers_normally() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = Home::new();
    let go = root.path().join("go");
    let (flush_key, flush_value) = run_end_flush_outlasting_load();
    start(
        &root,
        "viewer-retried",
        &ticking_then(&go, "printf LAST-WORDS"),
        &[
            ("TENDR_TEST_FAIL_ONCE", "terminal_meta"),
            (flush_key, &flush_value),
        ],
    );
    let mut child = attach(&root, "viewer-retried", Stdio::null(), &[]);
    let mut stdout = child.stdout.take().unwrap();
    let mut out = read_until(&mut stdout, "tick");
    touch(&go);
    stdout.read_to_end(&mut out).unwrap();
    let (code, stderr) = finish(child);
    assert_eq!(code, Some(0), "ended normally; stderr: {stderr}");
    assert!(String::from_utf8_lossy(&out).contains("LAST-WORDS"));
    let meta = harness::wait_terminal(&root, "viewer-retried");
    assert!(
        session_dir(&root, "viewer-retried")
            .join("terminal_meta.failed-once")
            .exists(),
        "the first terminal write was never failed, so the retry was not exercised"
    );
    assert_eq!(meta["status"], "Exited", "{meta}");
    assert_eq!(
        meta["transition_provenance"]["evidence"][0], "sidecar_write",
        "{meta}"
    );
}
