//! The per-session sidecar — the lifecycle authority.
//!
//! Spawned detached by `start`, the sidecar holds the session lock, spawns the
//! supervised child via the [`platform`](crate::platform) backend, writes run
//! [`state`](crate::model::state) transitions into
//! [`Meta`], captures the child's output into the
//! append-only log, watches for kill requests, and classifies the exit. The
//! CLI normally only *asks*; after the sidecar is gone, the narrowly scoped
//! [`reconcile`](crate::reconcile) path may heal or infer terminal state.

use std::io;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Context;

mod output_ring;
mod pipe_framer;
mod ready_check;
mod supervised_run;
#[cfg(debug_assertions)]
mod test_store;
use output_ring::OutputRing;
use pipe_framer::PipeFramer;
use ready_check::OutputMatcher;
use supervised_run::SupervisedRun;

use crate::attach_proto::RejectClass;
use crate::events::{self, EventDraft, EventWriter};
use crate::model::dep_fail::DepFailReason;
use crate::model::event::{Kind, Uuid7};
use crate::model::ids::{
    EpochTimestamp, Generation, Namespace, ProcessIdentity, RunId, SessionName, Source,
};
use crate::model::meta::Meta;
use crate::model::pty::PtyControl;
#[cfg(all(test, unix))]
use crate::model::pty::PtyMeta;
use crate::model::pty::{PtyRecording, RecordingState, RecordingStopReason};
use crate::model::spec::{DependencyBinding, IoMode, LaunchSpec};
use crate::model::state::{ExitReason, RunStatus, SidecarStep};
use crate::platform::{Current, Platform};
use crate::recorder::{Recorder, RecorderSummary, RecorderThread, StopReason};
use crate::session::{self, LockGuard, SessionDir, SessionRoot};

/// Type alias for the platform's ReadyWriter to avoid verbose turbofish.
type ReadyWriter = <Current as Platform>::ReadyWriter;

/// A viewer PTY output is teed to: the controller's, tagged with its
/// controller identity so a stale connection can never clear or replace its
/// successor's viewer, or a watcher's, tagged with the identity it is
/// registered under.
///
/// Output capture never writes to a viewer's socket. It appends each chunk
/// to the run's [`OutputRing`], and each viewer's own sender thread sends
/// from its cursor there; a viewer that falls a whole ring behind is
/// disconnected instead of stalling capture (and, through capture, the
/// child).
struct AttachViewer {
    holder: crate::model::pty_control::HolderId,
    cursor: Arc<output_ring::Cursor>,
    /// Shut the viewer's socket down (used when its cursor is lost).
    disconnect: Box<dyn Fn() + Send>,
}

/// The most read-only viewers a run serves at once, beside its controller.
const WATCH_CONNECTIONS: usize = 8;

/// The most output one frame to a viewer carries: what capture reads at once.
const PTY_READ_BYTES: usize = 4096;

/// What a newly installed viewer's sender sends: the mode replay, then the
/// output from its cursor on.
struct ViewerStart {
    ring: Arc<OutputRing>,
    cursor: Arc<output_ring::Cursor>,
    replay: Vec<u8>,
}

/// Send a viewer its mode replay, then its output from the ring, until its
/// cursor or its connection closes, the ring evicts its cursor, or it has
/// sent all of a finished ring's output. A version 2 viewer gets that output
/// stamped with its offsets; the replay, which is not the run's output, is
/// never stamped. A version 3 viewer that has been sent all of it is then
/// told so ([`crate::attach_proto::Frame::OutputEnd`]), with the final
/// offset; one cut off before then never is, nor is one whose ring finished
/// without a notice ([`output_ring::Next::Cut`]: the run's record could not
/// be written), which is sent all the output and then stops. However it
/// ends, it closes its cursor, which tells the run's end ([`flush_viewers`])
/// that it is done.
fn run_viewer_sender(
    viewer: ViewerStart,
    version: crate::attach_proto::Version,
    conn: &Mutex<Box<dyn Write + Send>>,
) {
    use crate::attach_proto::{Frame, Version, write_frame};
    let ViewerStart {
        ring,
        cursor,
        replay,
    } = viewer;
    if !replay.is_empty() && write_frame(&mut *lock(conn), &Frame::Data(replay)).is_err() {
        return ring.close(&cursor);
    }
    loop {
        let frame = match ring.next(&cursor, PTY_READ_BYTES) {
            output_ring::Next::Bytes { offset, bytes } => match version {
                Version::V1 => Frame::Data(bytes),
                Version::V2 | Version::V3 | Version::V4 => Frame::Output { offset, bytes },
            },
            output_ring::Next::Ended(head) if version.reports_end() => {
                let _ = write_frame(&mut *lock(conn), &Frame::OutputEnd(head));
                break;
            }
            output_ring::Next::Ended(_)
            | output_ring::Next::Cut
            | output_ring::Next::Evicted
            | output_ring::Next::Closed => {
                break;
            }
        };
        if write_frame(&mut *lock(conn), &frame).is_err() {
            break;
        }
    }
    ring.close(&cursor);
}

/// Tees PTY output to the attached clients, and tracks the terminal modes
/// that output has turned on, so that a client accepted later gets them
/// first.
#[derive(Default)]
struct AttachTee {
    /// The controller's viewer.
    viewer: Option<AttachViewer>,
    /// The read-only viewers, at most [`WATCH_CONNECTIONS`]. Kept apart from
    /// the controller's, so nothing that retires a controller can reach them.
    watchers: Vec<AttachViewer>,
    /// The run's latest output, which viewers send from.
    ring: Arc<OutputRing>,
    modes: crate::term_modes::TermModes,
    /// When the child last wrote output; a repaint waits for it to go quiet.
    last_output: Option<std::time::Instant>,
}

impl AttachTee {
    /// Remove `holder`'s viewer, the controller's or a watcher's, and close
    /// its cursor, which ends its sender.
    fn forget(&mut self, holder: crate::model::pty_control::HolderId) {
        let viewer = match self.viewer.take_if(|v| v.holder == holder) {
            Some(viewer) => Some(viewer),
            None => self
                .watchers
                .iter()
                .position(|w| w.holder == holder)
                .map(|i| self.watchers.swap_remove(i)),
        };
        if let Some(viewer) = viewer {
            self.ring.close(&viewer.cursor);
        }
    }
}

/// A repaint restores the PTY's size once the child's output has been quiet
/// this long after the shrink: Claude Code re-sends its mouse modes 0.25 ms
/// after a resize and redraws 19 ms after it (`scripts/pty-vm/README.md`,
/// "Claude Code in a tendr PTY").
const REPAINT_QUIET: std::time::Duration = std::time::Duration::from_millis(50);
/// The longest a repaint keeps the PTY shrunk.
const REPAINT_MAX: std::time::Duration = std::time::Duration::from_millis(500);

/// Shared sink for teeing PTY output to the attached client.
type AttachSink = Arc<Mutex<AttachTee>>;

/// Lock a mutex, recovering the data if another thread panicked while holding it.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The sidecar's PTY input authority.
struct PtyInput {
    writer: crate::pty_input::InputWriter,
}

/// Removes a run's attach endpoint, and its breadcrumb while it still names
/// that endpoint, when dropped. The run drops it before releasing the session
/// lock, and on every early exit. The endpoint is this run's own: its name
/// derives from the run identity and binding refused any pre-existing one.
struct AttachSocketCleanup {
    socket: PathBuf,
    session_dir: PathBuf,
}

impl Drop for AttachSocketCleanup {
    fn drop(&mut self) {
        crate::attach_endpoint::remove(&self.socket);
        if crate::attach_proto::read_breadcrumb(&self.session_dir).as_ref() == Some(&self.socket) {
            let _ = std::fs::remove_file(self.session_dir.join("a.sock.path"));
        }
    }
}

/// A PTY run's private attach endpoint, bound and published before the child
/// is spawned. The lifecycle guard owns it after spawn: starting the attach
/// side moves the listener to its thread and keeps the cleanup, which removes
/// the endpoint before the guard releases the session lock.
struct AttachEndpoint {
    socket: crate::attach_endpoint::BoundSocket,
    cleanup: AttachSocketCleanup,
}

/// Run the sidecar process. Called from the `_sidecar` subcommand.
///
/// Contract:
/// - Acquire session lock
/// - Read launch spec from session dir
/// - Spawn child process (write child_pid breadcrumb immediately)
/// - Write meta.json with Running state (or SpawnFailed)
/// - Send meta JSON snapshot over ready pipe (no race with disk state)
/// - Capture child stdout/stderr to output.log with timestamps
/// - Write terminal state when child exits
/// - Release lock and exit
pub fn run(session_dir: PathBuf, ready_writer: ReadyWriter) -> anyhow::Result<()> {
    remember_panics();

    // Wrap so we can track whether it's been consumed.
    // write_ready_signal takes ownership -- Option prevents double-use.
    // After spawn the lifecycle guard owns it, and answers the client itself.
    let mut ready = Some(ready_writer);

    let result = run_inner(&session_dir, &mut ready);

    if let Err(ref e) = result {
        // Only signal error if the file hasn't been consumed yet
        if let Some(file) = ready.take() {
            let _ = Current::write_ready_signal(file, &format!("ERROR:{e}\n"));
        }
    }

    result
}

/// The most recent panic message in this process, for the lifecycle guard's
/// record: a guard dropped by an unwinding panic cannot see the payload.
static LAST_PANIC: Mutex<Option<String>> = Mutex::new(None);

/// Keep each panic's message (then run the default hook; sidecar stderr is
/// /dev/null, so without this the reason would be lost).
fn remember_panics() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Ok(mut slot) = LAST_PANIC.lock() {
            *slot = Some(info.to_string());
        }
        default_hook(info);
    }));
}

fn last_panic_message() -> String {
    LAST_PANIC
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
        .unwrap_or_else(|| "unknown panic".to_owned())
}

/// Create the stdin transport and spawn a forwarding thread.
/// The transport is moved into the forwarding thread (it needs the server-side
/// handle on Windows). Cleanup is handled by `remove_stdin_transport`.
fn setup_stdin_forwarding(
    session_dir: &Path,
    child_stdin: Box<dyn Write + Send>,
    stdin_errors: &Arc<Mutex<Vec<String>>>,
) -> io::Result<()> {
    // StdinTransport is () on Unix — clippy flags the let-binding but
    // forward_stdin needs the value on Windows where the type is non-unit.
    #[allow(clippy::let_unit_value)]
    let transport = Current::create_stdin_transport(session_dir)?;

    // Spawn forwarding thread (detached -- not joined).
    // Thread owns the transport and exits when child stdin breaks or transport is removed.
    let session_dir_clone = session_dir.to_path_buf();
    let errors_clone = Arc::clone(stdin_errors);
    std::thread::spawn(move || {
        forward_stdin(transport, session_dir_clone, child_stdin, errors_clone)
    });

    Ok(())
}

/// The terminal type assumed when a PTY child would otherwise inherit none.
const DEFAULT_PTY_TERM: &str = "xterm-256color";

/// The `TERM` a PTY child runs under, given its launch spec.
///
/// An explicit `--env TERM=…` wins. Otherwise the inherited `TERM` is kept
/// unless it is unset, empty, `dumb` or removed with `--unset-env TERM`: the
/// first three come from callers that are not terminals (an agent's tool
/// shell, `ssh -T`), and would tell a child that has a real terminal that it
/// cannot draw.
fn pty_term(spec: &LaunchSpec) -> String {
    if let Some(term) = spec.env.get("TERM") {
        return term.clone();
    }
    if spec.unset_env.contains("TERM") {
        return DEFAULT_PTY_TERM.to_owned();
    }
    match std::env::var("TERM") {
        Ok(term) if !term.is_empty() && term != "dumb" => term,
        _ => DEFAULT_PTY_TERM.to_owned(),
    }
}

/// Orders the run's stops, and the reaping of the orphans it leaves, before
/// the run's end. A stop or a reaping pass runs only while the run has not
/// ended, and ending it ([`StopGate::close`]) waits for those under way. So
/// a stop has ended every process the run started before the end is
/// recorded, and neither touches the sidecar's later children: the
/// `--on-exit` hooks, which run after the end. What a stop could not do is
/// kept for the run's warnings.
#[derive(Clone, Default)]
struct StopGate(Arc<(Mutex<GateState>, std::sync::Condvar)>);

#[derive(Default)]
struct GateState {
    ended: bool,
    /// Stops and reaping passes under way.
    active: usize,
    /// Run warnings from stops.
    warnings: Vec<String>,
}

/// Leaves the gate when dropped, so a panic cannot hold the run's end.
struct GatePass<'a>(&'a StopGate);

impl Drop for GatePass<'_> {
    fn drop(&mut self) {
        let (state, changed) = &*(self.0).0;
        lock(state).active -= 1;
        changed.notify_all();
    }
}

impl StopGate {
    /// Run `f` unless the run has ended. `None` if it has.
    fn enter<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        {
            let mut state = lock(&self.0.0);
            if state.ended {
                return None;
            }
            state.active += 1;
        }
        let _pass = GatePass(self);
        Some(f())
    }

    /// [`Platform::stop_run`], unless the run has ended; a failure becomes
    /// a run warning.
    fn stop(&self, kill_handle: &<Current as Platform>::ChildKillHandle, force: bool) {
        self.enter(|| {
            if let Err(e) = Current::stop_run(kill_handle, force) {
                lock(&self.0.0)
                    .warnings
                    .push(format!("stopping the run: {e}"));
            }
        });
    }

    /// End the run: refuse new stops and reaping, and wait for those under
    /// way. Each is bounded by its grace periods and the tree search's
    /// limit (see [`Platform::stop_run`]). Returns the stops' warnings.
    fn close(&self) -> Vec<String> {
        let (state, changed) = &*self.0;
        let mut state = lock(state);
        state.ended = true;
        while state.active > 0 {
            state = changed
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        std::mem::take(&mut state.warnings)
    }
}

/// Spawn a timeout thread that stops the run after `timeout_s` seconds,
/// with the same graceful sequence as `tendr kill`.
/// Returns the `timed_out` flag. The caller passes a `cancel` flag to prevent the kill
/// after the child exits naturally.
///
/// Takes a `ChildKillHandle` (lightweight, Send + Clone) extracted from the
/// SupervisedChild, so the timeout thread uses the live backend context
/// (Job Object on Windows, process group on Unix) rather than degrading
/// to orphan-kill semantics.
fn setup_timeout(
    kill_handle: <Current as Platform>::ChildKillHandle,
    timeout_s: u64,
    cancel: Arc<AtomicBool>,
    stops: StopGate,
) -> Arc<AtomicBool> {
    let timed_out = Arc::new(AtomicBool::new(false));
    let timed_out_clone = Arc::clone(&timed_out);
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_s);
        loop {
            if cancel.load(Ordering::Relaxed) {
                return; // Child exited before timeout -- don't kill
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if cancel.load(Ordering::Relaxed) {
            return; // Final check after deadline
        }
        // Set before the stop, so the exit classifies as TimedOut however
        // the child ends during the graceful sequence.
        timed_out_clone.store(true, Ordering::Relaxed);
        // The same stop as `tendr kill`: a PTY run is hung up first, a pipe
        // run gets SIGTERM, and SIGKILL follows if it does not exit. The
        // live kill handle keeps the stop tree-aware (Job Object on Windows,
        // process group on Unix).
        stops.stop(&kill_handle, false);
    });
    timed_out
}

/// Spawn a thread that watches for a `kill_request` file from the CLI.
/// When found, validates the run_id matches (preventing stale requests from
/// killing a replacement run), then stops the run with the live
/// ChildKillHandle for tree-aware kill.
fn setup_kill_watcher(
    session_dir: &Path,
    kill_handle: <Current as Platform>::ChildKillHandle,
    run_id: RunId,
    cancel: Arc<AtomicBool>,
    stops: StopGate,
) {
    let kill_request_path = session_dir.join("kill_request");
    let kill_acted_path = session_dir.join("kill_acted");
    let run_id_str = run_id.to_string();
    std::thread::spawn(move || {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            if kill_request_path.exists() {
                // Parse the request. If unreadable or malformed, discard it
                // rather than defaulting to force (avoids partial-read upgrades).
                let parsed = std::fs::read_to_string(&kill_request_path)
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());

                // Always clean up the request file.
                let _ = std::fs::remove_file(&kill_request_path);

                let request = match parsed {
                    Some(v) => v,
                    None => continue, // Malformed — ignore, CLI will retry or fall back
                };

                // Validate run_id — reject stale requests from a previous run.
                if request["run_id"].as_str() != Some(&run_id_str) {
                    continue; // Wrong run — ignore
                }

                let force = request["force"].as_bool().unwrap_or(false);

                // Leave a breadcrumb so exit classification knows this was
                // a sidecar-mediated kill (not a spontaneous child exit).
                // The kill_forced marker handles force=true classification;
                // this breadcrumb handles force=false → Killed.
                if !force {
                    let _ = std::fs::write(&kill_acted_path, "");
                }

                // Use the live kill handle for tree-aware kill.
                stops.stop(&kill_handle, force);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    });
}

/// How often the sidecar reaps the orphans it adopted while the run lasts.
const ORPHAN_REAP_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// Spawn a thread that reaps the orphans the sidecar adopts (see
/// [`Platform::adopt_orphans`]) while the run lasts, so those that exit do
/// not stay zombies. Each pass waits by pid, leaving `child` to
/// `child_wait`.
fn setup_orphan_reaper(child: ProcessIdentity, cancel: Arc<AtomicBool>, stops: StopGate) {
    std::thread::spawn(move || {
        while !cancel.load(Ordering::Relaxed) {
            if stops.enter(|| Current::reap_orphans(&child)).is_none() {
                return;
            }
            std::thread::sleep(ORPHAN_REAP_INTERVAL);
        }
    });
}

/// Collect stdin forwarding errors into a warning list.
fn collect_warnings(stdin_errors: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    lock(stdin_errors).clone()
}

/// Outcome of the dependency wait phase.
enum DepWaitOutcome {
    /// All dependencies satisfied — proceed to spawn.
    Satisfied,
    /// A dependency failed (non-zero exit, not found, replaced).
    Failed(String),
    /// Timeout expired during the wait.
    TimedOut(String),
    /// Graceful kill request received during the wait.
    Killed(String),
    /// Force kill request received during the wait.
    KilledForced(String),
}

/// A `--after` or `--after-ready` dependency after the first scan. Only
/// `Pending` and `Latched` coexist with continued polling;
/// failure/timeout/kill are phase-terminal ([`FirstScanOutcome::Terminal`])
/// and are never represented here.
enum ScannedDependency {
    Pending(DependencyBinding, Until),
    /// Satisfied at its bound run_id and never re-examined — the binding is not
    /// retained because a latched dependency is never inspected again.
    Latched,
}

/// What satisfies a dependency.
#[derive(Clone, Copy)]
enum Until {
    /// `--after`: its run ended (successfully, unless `--any-exit`).
    Exit,
    /// `--after-ready`: its ready condition held. Its deadline passing, or
    /// its run ending, first fails the wait.
    Ready,
}

/// The dependency set produced by [`first_dependency_scan`]. Its private field
/// makes that scan the only producer, so accepting a `ScannedDependencies` (as
/// [`poll_dependencies`] does) is a static proof that a first scan has run.
struct ScannedDependencies(Vec<ScannedDependency>);

/// Exhaustive outcome of the first complete dependency scan.
enum FirstScanOutcome {
    /// Every dependency already satisfied — spawn immediately.
    ReadyToSpawn,
    /// Some pending, none failed — publish `Starting` and enter the poll loop.
    Waiting(ScannedDependencies),
    /// The scan produced, or was pre-empted by, a phase-terminal outcome.
    Terminal {
        reason: DepFailReason,
        warning: String,
    },
}

/// What `run_inner` does after the single post-scan readiness publication.
enum DepAction {
    Spawn,
    Wait(ScannedDependencies),
    ReturnTerminal,
}

/// Result of one dependency-scan iteration over the not-yet-latched set.
enum ScanStep {
    AllLatched,
    StillPending,
    Terminal(DepFailReason, String),
}

/// One dependency-scan iteration: honour a targeted kill request, then the
/// timeout, then inspect every not-yet-latched dependency — latching a
/// newly-satisfied one, or reporting the first phase-terminal condition. Shared
/// by the first scan and the poll loop so their evaluation is identical.
fn scan_iteration(
    scanned: &mut ScannedDependencies,
    session_root: &SessionRoot,
    namespace: &Namespace,
    kill_request_path: &Path,
    run_id_str: &str,
    deadline: Option<std::time::Instant>,
    after_any_exit: bool,
) -> ScanStep {
    // A kill request targeted at this run pre-empts the wait.
    if kill_request_path.exists() {
        if let Ok(content) = std::fs::read_to_string(kill_request_path) {
            if let Ok(req) = serde_json::from_str::<serde_json::Value>(&content) {
                if req["run_id"].as_str() == Some(run_id_str) {
                    let _ = std::fs::remove_file(kill_request_path);
                    let force = req["force"].as_bool().unwrap_or(false);
                    return if force {
                        ScanStep::Terminal(
                            DepFailReason::KilledForced,
                            "force-killed during dependency wait".into(),
                        )
                    } else {
                        ScanStep::Terminal(
                            DepFailReason::Killed,
                            "killed during dependency wait".into(),
                        )
                    };
                }
            }
        }
        // Wrong run_id or malformed — remove and ignore.
        let _ = std::fs::remove_file(kill_request_path);
    }

    if let Some(dl) = deadline {
        if std::time::Instant::now() >= dl {
            return ScanStep::Terminal(
                DepFailReason::TimedOut,
                "timeout expired during dependency wait".into(),
            );
        }
    }

    let mut all_latched = true;
    for slot in scanned.0.iter_mut() {
        let ScannedDependency::Pending(binding, until) = slot else {
            continue; // already latched — never re-polled
        };
        let until = *until;

        let dep_session = match session::open(session_root, namespace, &binding.session) {
            Ok(Some(s)) => s,
            Ok(None) => {
                return ScanStep::Terminal(
                    DepFailReason::Failed,
                    format!("dependency session not found: {}", binding.session),
                );
            }
            Err(e) => {
                return ScanStep::Terminal(
                    DepFailReason::Failed,
                    format!("failed to open dependency {}: {e}", binding.session),
                );
            }
        };
        let dep_meta = match session::read_meta(&dep_session) {
            Ok(m) => m,
            Err(e) => {
                return ScanStep::Terminal(
                    DepFailReason::Failed,
                    format!("failed to read dependency {}: {e}", binding.session),
                );
            }
        };

        // Bound to run_id: replacing a still-pending dependency invalidates it.
        if dep_meta.run_id() != binding.run_id {
            return ScanStep::Terminal(
                DepFailReason::Failed,
                format!(
                    "dependency {} was replaced (bound run_id {}, found {})",
                    binding.session,
                    binding.run_id,
                    dep_meta.run_id()
                ),
            );
        }

        if let Until::Ready = until {
            use crate::model::ready::ReadyState;
            match dep_meta.ready() {
                Some(ReadyState::Ready { .. }) => *slot = ScannedDependency::Latched,
                Some(ReadyState::Missed { .. }) => {
                    return ScanStep::Terminal(
                        DepFailReason::Failed,
                        format!("dependency {} missed its ready deadline", binding.session),
                    );
                }
                None if dep_meta.status().is_terminal() => {
                    return ScanStep::Terminal(
                        DepFailReason::Failed,
                        format!("dependency {} ended before it was ready", binding.session),
                    );
                }
                None => all_latched = false,
            }
        } else if dep_meta.status().is_terminal() {
            if !after_any_exit {
                use crate::model::state::{ExitReason as ER, RunStatus};
                match dep_meta.status() {
                    RunStatus::Exited {
                        how: ER::ExitedOk, ..
                    } => {} // satisfied
                    _ => {
                        return ScanStep::Terminal(
                            DepFailReason::Failed,
                            format!(
                                "dependency {} exited with non-success state",
                                binding.session
                            ),
                        );
                    }
                }
            }
            *slot = ScannedDependency::Latched;
        } else {
            all_latched = false;
        }
    }

    if all_latched {
        ScanStep::AllLatched
    } else {
        ScanStep::StillPending
    }
}

/// The first complete dependency scan — run once, before readiness is signalled.
/// Every already-satisfied dependency is latched to its observed run_id.
fn first_dependency_scan(
    session_root: &SessionRoot,
    namespace: &Namespace,
    spec: &LaunchSpec,
    deadline: Option<std::time::Instant>,
    session_dir: &Path,
    run_id: &RunId,
) -> FirstScanOutcome {
    let kill_request_path = session_dir.join("kill_request");
    let run_id_str = run_id.to_string();
    let mut scanned = ScannedDependencies(
        spec.after
            .iter()
            .map(|binding| ScannedDependency::Pending(binding.clone(), Until::Exit))
            .chain(
                spec.after_ready
                    .iter()
                    .map(|binding| ScannedDependency::Pending(binding.clone(), Until::Ready)),
            )
            .collect(),
    );
    match scan_iteration(
        &mut scanned,
        session_root,
        namespace,
        &kill_request_path,
        &run_id_str,
        deadline,
        spec.after_any_exit,
    ) {
        ScanStep::AllLatched => FirstScanOutcome::ReadyToSpawn,
        ScanStep::StillPending => FirstScanOutcome::Waiting(scanned),
        ScanStep::Terminal(reason, warning) => FirstScanOutcome::Terminal { reason, warning },
    }
}

/// Continue polling an already-scanned dependency set until it resolves. Taking
/// a `ScannedDependencies` (only [`first_dependency_scan`] can build one) makes
/// polling uninspected dependencies unrepresentable.
fn poll_dependencies(
    mut scanned: ScannedDependencies,
    session_root: &SessionRoot,
    namespace: &Namespace,
    deadline: Option<std::time::Instant>,
    session_dir: &Path,
    run_id: &RunId,
    after_any_exit: bool,
) -> DepWaitOutcome {
    let kill_request_path = session_dir.join("kill_request");
    let run_id_str = run_id.to_string();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(500));
        match scan_iteration(
            &mut scanned,
            session_root,
            namespace,
            &kill_request_path,
            &run_id_str,
            deadline,
            after_any_exit,
        ) {
            ScanStep::AllLatched => return DepWaitOutcome::Satisfied,
            ScanStep::StillPending => continue,
            ScanStep::Terminal(reason, msg) => {
                return match reason {
                    DepFailReason::Failed => DepWaitOutcome::Failed(msg),
                    DepFailReason::TimedOut => DepWaitOutcome::TimedOut(msg),
                    DepFailReason::Killed => DepWaitOutcome::Killed(msg),
                    DepFailReason::KilledForced => DepWaitOutcome::KilledForced(msg),
                };
            }
        }
    }
}

/// Prepare the single readiness publication. Leaves `meta` as `Starting` for
/// `ReadyToSpawn`/`Waiting`; for `Terminal`, transitions, emits, and persists
/// `DependencyFailed` before returning, so the snapshot signalled next is
/// truthful. Takes `session` because the terminal arm writes meta to disk.
fn apply_first_scan_outcome(
    session: &SessionDir,
    meta: &mut Meta,
    lifecycle: &mut LifecycleEvents,
    outcome: FirstScanOutcome,
) -> anyhow::Result<DepAction> {
    match outcome {
        FirstScanOutcome::ReadyToSpawn => Ok(DepAction::Spawn),
        FirstScanOutcome::Waiting(scanned) => Ok(DepAction::Wait(scanned)),
        FirstScanOutcome::Terminal { reason, warning } => {
            meta.add_warning(warning);
            meta.transition_dependency_failed(EpochTimestamp::now(), reason)?;
            lifecycle.emit(meta, true);
            session::write_meta_atomic(session, meta)?;
            Ok(DepAction::ReturnTerminal)
        }
    }
}

/// Appends the sidecar's lifecycle events to the session event log.
/// Writer identity is the run id; `seq` is contiguous across the run.
///
/// WAL order (spec §3.6): call `emit` after the meta transition but BEFORE
/// `write_meta_atomic`, with `durable: true` for terminal transitions. This
/// is an ORDERING guarantee against the crash window — a sidecar that dies
/// between the two writes leaves the event, never the meta. It is not an
/// IO-failure guarantee: if the append itself fails, supervision continues
/// (meta stays the current-state authority), the failure is recorded as a
/// meta warning, and the record is salvaged to lost+found.
struct LifecycleEvents {
    session_dir: PathBuf,
    writer: EventWriter,
    namespace: Namespace,
    session: SessionName,
    run_id: RunId,
    generation: Generation,
}

impl LifecycleEvents {
    fn new(
        session_dir: &Path,
        namespace: &Namespace,
        session: &SessionName,
        run_id: RunId,
        generation: Generation,
    ) -> Self {
        Self {
            session_dir: session_dir.to_path_buf(),
            writer: EventWriter::with_writer(session_dir, Uuid7::from(run_id)),
            namespace: namespace.clone(),
            session: session.clone(),
            run_id,
            generation,
        }
    }

    /// Same session and run, freshly minted writer identity — for a thread
    /// that appends concurrently with the lifecycle writer: a PTY run's
    /// effects thread, and the ready check. The protocol is multi-writer by
    /// design: each writer keeps its own contiguous `seq` chain (spec §1).
    fn with_fresh_writer(&self) -> Self {
        Self {
            session_dir: self.session_dir.clone(),
            writer: EventWriter::new(&self.session_dir),
            namespace: self.namespace.clone(),
            session: self.session.clone(),
            run_id: self.run_id,
            generation: self.generation,
        }
    }

    /// The lifecycle event for meta's CURRENT status.
    fn lifecycle_draft(&self, meta: &Meta) -> EventDraft {
        EventDraft {
            id: None,
            kind: events::lifecycle_kind(meta.status()),
            namespace: self.namespace.clone(),
            session: self.session.clone(),
            run_id: self.run_id,
            generation: Some(self.generation.as_u64()),
            source: Source::trusted("tendr.sidecar").expect("tendr.sidecar is grammatical"),
            block_id: None,
            parent_id: None,
            data: Some(events::lifecycle_data(
                meta.status(),
                "direct",
                meta.launch_spec().boundary.as_ref(),
            )),
            preview: None,
        }
    }

    /// Append the lifecycle event for meta's CURRENT status. Never fails the
    /// run: an append failure becomes a meta warning and the record is
    /// salvaged to lost+found — supervision must not die, and the history
    /// record must not silently vanish, because the event log is unwritable.
    fn emit(&mut self, meta: &mut Meta, durable: bool) {
        let draft = self.lifecycle_draft(meta);
        if let Err(e) = self.writer.append(draft.clone(), durable) {
            meta.add_warning(format!("event log append failed: {e}"));
            self.salvage_to_lost_found(draft);
        }
    }

    /// Meta could not be written after a terminal transition: keep a copy of
    /// the terminal record, with the write error, outside the session dir.
    fn salvage_unrecorded(&self, meta: &Meta, record_error: &str) {
        let mut draft = self.lifecycle_draft(meta);
        if let Some(data) = draft.data.as_mut() {
            data["meta_write_error"] = serde_json::Value::String(record_error.to_owned());
            data["warnings"] = serde_json::json!(meta.warnings());
        }
        self.salvage_to_lost_found(draft);
    }

    /// Append a non-lifecycle sidecar fact (`callback.finished`, spec §1)
    /// through the same writer, so `seq` stays contiguous after the
    /// terminal transition. Best-effort by design: no
    /// salvage, no meta warning — these are not terminal transitions.
    fn append_fact(&mut self, fact: Fact, data: &impl serde::Serialize) {
        let (Ok(kind), Ok(data)) = (Kind::new(fact.kind()), serde_json::to_value(data)) else {
            return; // unreachable: every Fact kind is grammatical (tested)
        };
        let draft = EventDraft {
            id: None,
            kind,
            namespace: self.namespace.clone(),
            session: self.session.clone(),
            run_id: self.run_id,
            generation: Some(self.generation.as_u64()),
            source: Source::trusted("tendr.sidecar").expect("tendr.sidecar is grammatical"),
            block_id: None,
            parent_id: None,
            data: Some(data),
            preview: None,
        };
        let _ = self.writer.append(draft, false);
    }

    /// Last-resort preservation when the session's event log is unwritable:
    /// the fully-addressed record lands in `~/.tendr/lost+found/events.jsonl`
    /// (spec §7 machinery) instead of vanishing. Best-effort by design.
    fn salvage_to_lost_found(&self, draft: EventDraft) {
        let Some(tendr_root) = self
            .session_dir
            .ancestors()
            .find(|p| p.ends_with("sessions"))
            .and_then(Path::parent)
        else {
            return;
        };
        let event = events::stamp_orphan_event(draft);
        let _ = events::append_lost_found(tendr_root, &event);
    }
}

/// The non-lifecycle facts the sidecar appends. Only PTY runs record
/// the recording and control facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fact {
    CallbackFinished,
    RecordingStopped,
    ControlChanged,
    InputRevoked,
    Ready,
    ReadyMissed,
}

impl Fact {
    /// The event kind.
    fn kind(self) -> &'static str {
        match self {
            Self::CallbackFinished => "callback.finished",
            Self::RecordingStopped => "recording.stopped",
            Self::ControlChanged => "pty.control_changed",
            Self::InputRevoked => "pty.input_revoked",
            Self::Ready => "run.ready",
            Self::ReadyMissed => "run.ready_missed",
        }
    }
}

/// Test-only crash injection: `TENDR_TEST_ABORT=<point>` aborts the sidecar
/// there, a true crash that skips the lifecycle guard (WAL ordering, orphan
/// recovery). Points: `after_spawn`, `after_running`, `before_terminal_event`,
/// `before_terminal_meta`, `before_recording_close` (the terminal record is
/// written, the PTY recording not yet closed). Compiled into debug builds
/// only; release sidecars
/// ignore the variable entirely.
fn test_abort_point(point: &str) {
    if cfg!(debug_assertions) && std::env::var("TENDR_TEST_ABORT").as_deref() == Ok(point) {
        std::process::abort();
    }
}

/// Test-only fault injection at a named sidecar step. `TENDR_TEST_FAIL` is a
/// comma-separated list of points that return an injected error;
/// `TENDR_TEST_PANIC` names points that panic. The points are the
/// [`SidecarStep`] wire names plus `ready_rewrite`, `terminal_meta`,
/// `recording_meta` (the write of the recording's end),
/// `failure_record` and `output_log_write` (every write to `output.log`). If
/// `TENDR_TEST_FAULT_GATE` names a file, a named point
/// first waits for it (bounded), so a test can let the child reach a known
/// state before the fault fires. Compiled into debug builds only; release
/// sidecars ignore all three variables entirely.
fn test_fault(point: &str) -> io::Result<()> {
    if !cfg!(debug_assertions) {
        return Ok(());
    }
    let names = |var: &str| {
        std::env::var(var)
            .map(|v| v.split(',').any(|p| p.trim() == point))
            .unwrap_or(false)
    };
    let panics = names("TENDR_TEST_PANIC");
    let fails = names("TENDR_TEST_FAIL");
    if panics || fails {
        wait_for_gate_file("TENDR_TEST_FAULT_GATE");
    }
    if panics {
        panic!("injected panic at {point}");
    }
    if fails {
        return Err(io::Error::other(format!("injected fault at {point}")));
    }
    Ok(())
}

/// Test-only: whether `TENDR_TEST_FAIL_ONCE` names `point`, for a write that
/// fails on its first try and succeeds on its retry. When it does, it leaves
/// a `<point>.failed-once` marker in `session_dir`, so a test can tell the
/// fault fired. Compiled into debug builds only; release sidecars ignore the
/// variable entirely.
fn test_fault_once(point: &str, session_dir: &Path) -> bool {
    if !cfg!(debug_assertions) || std::env::var("TENDR_TEST_FAIL_ONCE").as_deref() != Ok(point) {
        return false;
    }
    let _ = std::fs::write(session_dir.join(format!("{point}.failed-once")), b"");
    true
}

/// Wait until the file named by env var `var` exists, if it is set. Bounded
/// by [`gate_bound`], so a failed test cannot strand the sidecar.
fn wait_for_gate_file(var: &str) {
    let Some(gate) = std::env::var_os(var) else {
        return;
    };
    let gate = PathBuf::from(gate);
    let deadline = std::time::Instant::now() + gate_bound();
    while !gate.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// How long a test gate holds the sidecar at most: 30 s, or
/// `TENDR_TEST_GATE_BOUND_MS` milliseconds, so a test can hold it however
/// slow the machine. Only gates use it.
fn gate_bound() -> std::time::Duration {
    crate::test_timer::or_env(
        "TENDR_TEST_GATE_BOUND_MS",
        std::time::Duration::from_secs(30),
    )
}

/// Test-only gate before the readiness write, so a test can kill the `start`
/// client inside the spawn-to-readiness window without a timing race: the
/// sidecar waits until the file named by `TENDR_TEST_READY_GATE` exists
/// (bounded, so a failed test cannot strand it). Compiled into debug builds
/// only; release sidecars ignore the variable entirely.
fn test_ready_gate() {
    if cfg!(debug_assertions) {
        wait_for_gate_file("TENDR_TEST_READY_GATE");
    }
}

/// Test-only stall of a PTY session's output reader: before its first read it
/// sleeps for `TENDR_TEST_PTY_READ_DELAY_MS` milliseconds, as a reader starved
/// of CPU would, so a test can let a short-lived child write and exit before
/// anything reads the PTY. If `TENDR_TEST_PTY_READ_STALLED` names a path, that
/// file is created first, so a test knows the reader is held from then on.
/// Compiled into debug builds only; release sidecars ignore both variables
/// entirely.
fn test_pty_read_delay() {
    if !cfg!(debug_assertions) {
        return;
    }
    if let Some(path) = std::env::var_os("TENDR_TEST_PTY_READ_STALLED") {
        let _ = std::fs::File::create(path);
    }
    if let Some(ms) = std::env::var("TENDR_TEST_PTY_READ_DELAY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// Forward pushed stdin for a PTY session through the single input writer.
fn setup_pty_stdin_forwarding(
    session_dir: &Path,
    input: &PtyInput,
    errors: &Arc<Mutex<Vec<String>>>,
) -> io::Result<()> {
    #[allow(clippy::let_unit_value)]
    let transport = Current::create_stdin_transport(session_dir)?;
    let session_dir = session_dir.to_path_buf();
    let writer = input.writer.clone();
    let errors = Arc::clone(errors);
    std::thread::spawn(move || forward_pty_stdin(transport, &session_dir, &writer, &errors));
    Ok(())
}

/// Test-only gate before the run's terminal record, so a test can observe a
/// run whose child has exited and whose viewers have not yet seen its end.
/// The sidecar creates `<gate>.reached` and waits for the file named by
/// `TENDR_TEST_TERMINAL_GATE` (bounded). Debug builds only.
fn test_terminal_gate() {
    if cfg!(debug_assertions) {
        if let Some(gate) = std::env::var_os("TENDR_TEST_TERMINAL_GATE") {
            let mut reached = gate.clone();
            reached.push(".reached");
            let _ = std::fs::write(reached, b"");
            wait_for_gate_file("TENDR_TEST_TERMINAL_GATE");
        }
    }
}

/// Test-only gate between the terminal meta write and the lock release, so a
/// test can observe a session that is terminal but still locked (#91). Waits
/// for the file named by `TENDR_TEST_UNLOCK_GATE` (bounded). Debug builds only.
fn test_unlock_gate() {
    if cfg!(debug_assertions) {
        wait_for_gate_file("TENDR_TEST_UNLOCK_GATE");
    }
}

/// Each push connection claims the PTY as an agent for its duration and writes
/// through the input writer, one acknowledged chunk at a time.
///
/// A push that finds another agent holding the input waits its turn
/// ([`claim_for_fifo`]). One that cannot claim (a human holds control) or whose
/// claim is revoked by a takeover has its remaining bytes drained and discarded,
/// never written to the PTY. The FIFO is drained rather than closed because reopening it would
/// hand the still-connected push writer to the next accept. The legacy push CLI
/// therefore cannot observe the rejection; revocation is recorded as a
/// `pty.input_revoked` event and the rejection as a run warning.
///
/// Unlike an attach-socket push, a FIFO writer's hang-up is not watched for:
/// `exec` closes the FIFO as soon as its frame is in the pipe, so hang-up is
/// how a complete frame ends. A frame waiting on a full PTY keeps the claim
/// until the child reads it, or a takeover revokes it (PR #68 review,
/// finding 6).
fn forward_pty_stdin(
    transport: <Current as Platform>::StdinTransport,
    session_dir: &Path,
    writer: &crate::pty_input::InputWriter,
    errors: &Mutex<Vec<String>>,
) {
    use crate::model::pty_control::{IncompleteReason, InputOutcome};

    let mut buf = [0u8; 8192];
    loop {
        let Some(mut reader) = Current::accept_stdin_connection(&transport, session_dir) else {
            return;
        };
        let handle = claim_for_fifo(writer, errors);
        // Cleared once a takeover revokes the claim.
        let mut authorized = handle.is_some();
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    lock(errors).push(format!("stdin read failed: {e}"));
                    // Give the claim up with the frame: nothing more of it
                    // can arrive, and a held claim would refuse every agent.
                    if let Some(handle) = handle {
                        writer.disconnect(handle);
                    }
                    return;
                }
            };
            let Some(current) = handle.as_ref().filter(|_| authorized) else {
                continue; // rejected or revoked: drain and discard
            };
            match writer.write(current, buf[..n].to_vec()) {
                Some(InputOutcome::Accepted { .. }) => {}
                Some(InputOutcome::Incomplete {
                    reason: IncompleteReason::NotAuthorized(_),
                    ..
                }) => authorized = false,
                Some(InputOutcome::Incomplete { .. }) | None => {
                    lock(errors).push("stdin forwarding: child stdin closed".to_owned());
                    if let Some(handle) = handle {
                        writer.disconnect(handle);
                    }
                    return;
                }
            }
        }
        if let Some(handle) = handle {
            // Release only after this push's input is done, so the next push can
            // claim; a revoked handle releases nothing.
            writer.end_of_input_and_wait(handle);
        }
    }
}

/// Claim the PTY input for one FIFO writer (an `exec` frame).
///
/// Another agent's push is waited out: agents take the input one at a time,
/// so the frame is queued behind it rather than dropped (PR #68 review,
/// finding 2). A human at the terminal is never typed into, so a human holder
/// refuses the frame, which is then discarded and reported as a run warning.
fn claim_for_fifo(
    writer: &crate::pty_input::InputWriter,
    errors: &Mutex<Vec<String>>,
) -> Option<crate::model::pty_control::ControllerHandle> {
    use crate::model::pty_control::{ControlError, ControllerKind};
    use crate::pty_input::RequestError;

    let holder = writer.next_holder();
    loop {
        match writer.claim(holder, ControllerKind::Agent) {
            Ok(handle) => return Some(handle),
            Err(RequestError::Control(ControlError::Busy {
                kind: ControllerKind::Agent,
                ..
            })) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(e) => {
                lock(errors).push(format!("push rejected: {e}"));
                return None;
            }
        }
    }
}

/// How long [`take_session_lock`] retries a held session lock.
const LOCK_PROBE_GRACE: std::time::Duration = std::time::Duration::from_millis(100);

/// Take the session lock for this sidecar. Commands that ask whether a
/// sidecar is alive (`session::is_locked`: `status`, `kill`, `start`,
/// `prune`) take the lock themselves and drop it at once, and the sidecar's
/// own take is two steps (create the lock file, then lock it), so such a
/// probe can land in between. Its hold lasts one call, so a lock still held
/// after [`LOCK_PROBE_GRACE`] is another sidecar's, and the start fails as
/// before.
fn take_session_lock(session: &SessionDir) -> Result<LockGuard, session::SessionError> {
    let deadline = std::time::Instant::now() + LOCK_PROBE_GRACE;
    loop {
        match LockGuard::try_acquire(session) {
            Err(session::SessionError::Locked(_)) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            taken => return taken,
        }
    }
}

fn run_inner(session_dir: &Path, ready: &mut Option<ReadyWriter>) -> anyhow::Result<()> {
    // --- Setup: lock, read spec, create meta ---
    let sidecar_identity = Current::self_identity()?;

    let session_name_str = session_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow::anyhow!("invalid session directory"))?;
    let session_name = SessionName::new(session_name_str)?;

    // Path structure: root/<namespace>/<session>/
    let ns_dir = session_dir
        .parent()
        .ok_or_else(|| anyhow::anyhow!("session dir has no parent (namespace)"))?;
    let namespace_str = ns_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow::anyhow!("invalid namespace directory"))?;
    let namespace = Namespace::new(namespace_str)?;

    let root = ns_dir
        .parent()
        .ok_or_else(|| anyhow::anyhow!("namespace dir has no parent (root)"))?;
    let session_root = SessionRoot::new(root.to_path_buf());
    let session = session::open_raw(&session_root, &namespace, &session_name)?;

    let lock = take_session_lock(&session)?;

    // Read launch spec
    let spec_path = session_dir.join("launch_spec.json");
    let spec_json =
        std::fs::read_to_string(&spec_path).context("failed to read launch_spec.json")?;
    let launch_spec: LaunchSpec =
        serde_json::from_str(&spec_json).context("invalid launch_spec.json")?;
    let _ = std::fs::remove_file(&spec_path);

    let run_id = RunId::new();
    let generation = {
        let gen_path = session_dir.join("generation");
        if let Ok(content) = std::fs::read_to_string(&gen_path) {
            let _ = std::fs::remove_file(&gen_path); // consumed
            content
                .trim()
                .parse::<u64>()
                .ok()
                .map(Generation::from_u64)
                .unwrap_or_else(Generation::first)
        } else {
            Generation::first()
        }
    };

    let mut meta = Meta::new_starting(
        session_name.clone(),
        run_id,
        generation,
        launch_spec,
        sidecar_identity,
        EpochTimestamp::now(),
    );

    // The event log records history from the very first state, even though
    // meta only hits disk at Starting for dependency waits (WAL: event first).
    let mut lifecycle =
        LifecycleEvents::new(session_dir, &namespace, &session_name, run_id, generation);
    lifecycle.emit(&mut meta, false);

    // Re-set CLOEXEC on the ready fd before spawning the child.
    // The sidecar inherited this fd with CLOEXEC cleared (so it survived the sidecar's exec),
    // but the child must NOT hold the pipe open -- otherwise the CLI's read_to_string blocks
    // until the child exits, defeating the readiness handshake.
    if let Some(writer) = ready.take() {
        let sealed = Current::seal_ready_fd(writer)
            .map_err(|e| anyhow::anyhow!("failed to seal ready fd: {e}"))?;
        *ready = Some(sealed);
    }

    // Build effective env: user-supplied first, then TENDR_* overlay (authoritative).
    // The spawn removes `unset_env` names from the inherited env before applying
    // this, so both still win over an unset.
    let mut effective_env = meta.launch_spec().env.clone();
    effective_env.insert(
        "TENDR_SESSION".to_owned(),
        meta.session().as_str().to_owned(),
    );
    effective_env.insert("TENDR_NAMESPACE".to_owned(), namespace.as_str().to_owned());
    effective_env.insert("TENDR_RUN_ID".to_owned(), run_id.to_string());
    effective_env.insert("TENDR_GENERATION".to_owned(), generation.to_string());
    effective_env.insert(
        "TENDR_SESSION_DIR".to_owned(),
        session_dir.to_str().unwrap_or("").to_owned(),
    );
    // A PTY is a real terminal: don't hand its child a `TERM` that says it
    // cannot draw.
    if meta.launch_spec().io_mode == IoMode::Pty {
        effective_env.insert("TERM".to_owned(), pty_term(meta.launch_spec()));
    }

    // --- Wait for --after and --after-ready dependencies ---
    let has_deps =
        !meta.launch_spec().after.is_empty() || !meta.launch_spec().after_ready.is_empty();
    if has_deps {
        // Persist Starting so the session is observable on disk during the scan.
        session::write_meta_atomic(&session, &meta)?;

        // One deadline for the whole wait, fixed before the first scan so that
        // splitting scan-from-poll cannot silently extend the timeout.
        let deadline = meta
            .launch_spec()
            .timeout_s
            .map(|t| std::time::Instant::now() + std::time::Duration::from_secs(t));
        let after_any_exit = meta.launch_spec().after_any_exit;

        // Readiness fires only AFTER the first complete scan, through one funnel.
        // So `start` returning proves every dependency was inspected once (and
        // already-satisfied ones latched), or a terminal condition was persisted
        // and signalled first.
        let outcome = first_dependency_scan(
            &session_root,
            &namespace,
            meta.launch_spec(),
            deadline,
            session_dir,
            &run_id,
        );
        let action = apply_first_scan_outcome(&session, &mut meta, &mut lifecycle, outcome)?;
        signal_readiness(&session, ready, &mut meta);

        match action {
            DepAction::Spawn => {} // every dependency already satisfied — proceed
            DepAction::ReturnTerminal => return Ok(()),
            DepAction::Wait(scanned) => match poll_dependencies(
                scanned,
                &session_root,
                &namespace,
                deadline,
                session_dir,
                &run_id,
                after_any_exit,
            ) {
                DepWaitOutcome::Satisfied => {} // proceed to spawn
                DepWaitOutcome::Failed(msg) => {
                    meta.add_warning(msg);
                    meta.transition_dependency_failed(
                        EpochTimestamp::now(),
                        DepFailReason::Failed,
                    )?;
                    lifecycle.emit(&mut meta, true);
                    session::write_meta_atomic(&session, &meta)?;
                    return Ok(());
                }
                DepWaitOutcome::TimedOut(msg) => {
                    meta.add_warning(msg);
                    meta.transition_dependency_failed(
                        EpochTimestamp::now(),
                        DepFailReason::TimedOut,
                    )?;
                    lifecycle.emit(&mut meta, true);
                    session::write_meta_atomic(&session, &meta)?;
                    return Ok(());
                }
                DepWaitOutcome::Killed(msg) => {
                    meta.add_warning(msg);
                    meta.transition_dependency_failed(
                        EpochTimestamp::now(),
                        DepFailReason::Killed,
                    )?;
                    lifecycle.emit(&mut meta, true);
                    session::write_meta_atomic(&session, &meta)?;
                    return Ok(());
                }
                DepWaitOutcome::KilledForced(msg) => {
                    meta.add_warning(msg);
                    meta.transition_dependency_failed(
                        EpochTimestamp::now(),
                        DepFailReason::KilledForced,
                    )?;
                    lifecycle.emit(&mut meta, true);
                    session::write_meta_atomic(&session, &meta)?;
                    return Ok(());
                }
            },
        }
    }

    // --- Spawn child (with SpawnFailed handling inline) ---
    // A PTY session's private attach socket is bound and published before the
    // child exists, so a PTY session never runs without its listener. A bind
    // failure ends the run as `SpawnFailed` (there is no child yet), with
    // `attach_socket_failed` evidence rather than a spawn syscall's. Dropping
    // the endpoint removes the socket and its breadcrumb: here if the spawn
    // fails, otherwise in the lifecycle guard before it releases the session
    // lock.
    let attach = if meta.launch_spec().io_mode == IoMode::Pty {
        match crate::attach_endpoint::bind_for_session(&session_root, session_dir, run_id) {
            Ok(bound) => {
                if let Some(tightened) = &bound.tightened_root {
                    meta.add_warning(tightened.to_string());
                }
                Some(AttachEndpoint {
                    cleanup: AttachSocketCleanup {
                        socket: bound.path.clone(),
                        session_dir: session_dir.to_path_buf(),
                    },
                    socket: bound,
                })
            }
            Err(e) => {
                meta.add_warning(format!("attach socket unavailable: {e}"));
                meta.transition_attach_socket_failed(EpochTimestamp::now())?;
                lifecycle.emit(&mut meta, true);
                session::write_meta_atomic(&session, &meta)?;
                signal_readiness(&session, ready, &mut meta);
                return Ok(());
            }
        }
    } else {
        None
    };

    // Before the child exists, so nothing it orphans escapes the sidecar,
    // where a stop can find it.
    let adopts_orphans = Current::adopt_orphans().unwrap_or_else(|e| {
        meta.add_warning(format!(
            "a stop may miss processes the child leaves behind: cannot adopt them ({e})"
        ));
        false
    });
    let spawned = if meta.launch_spec().io_mode == IoMode::Pty {
        Current::spawn_child_pty(
            meta.launch_spec().argv(),
            meta.launch_spec().cwd.as_deref(),
            &meta.launch_spec().unset_env,
            &effective_env,
        )
    } else {
        Current::spawn_child(
            meta.launch_spec().argv(),
            meta.launch_spec().stdin_mode == crate::model::spec::StdinMode::Pipe,
            meta.launch_spec().cwd.as_deref(),
            &meta.launch_spec().unset_env,
            &effective_env,
        )
    };
    let child = match spawned {
        Ok(child) => child,
        Err(e) => {
            meta.add_warning(format!("spawn failed: {e}"));
            meta.transition_spawn_failed(EpochTimestamp::now())?;
            lifecycle.emit(&mut meta, true);
            session::write_meta_atomic(&session, &meta)?;
            signal_readiness(&session, ready, &mut meta);
            return Ok(());
        }
    };

    // From here the guard owns the child: no exit below can leave it
    // unsupervised (see supervised_run.rs).
    let run = SupervisedRun::adopt(
        child,
        session,
        lock,
        meta,
        lifecycle,
        ready.take(),
        attach,
        adopts_orphans,
    );
    let mut run = run.publish_running()?;
    let how = run.supervise()?;
    run.finish(how)
}

/// Run the `--on-exit` hooks for a terminal run, unlocked and separate from
/// the run lifecycle. Each outcome is a best-effort `callback.finished` fact,
/// and the batch is written under `callbacks/<run_id>.json` outside the
/// session dir, so it survives `--replace`.
fn run_on_exit_hooks(meta: &Meta, session_dir: &Path, lifecycle: &mut LifecycleEvents) {
    let on_exit_callbacks = meta.launch_spec().on_exit.clone();
    if on_exit_callbacks.is_empty() {
        return;
    }
    let RunStatus::Exited { how, .. } = meta.status() else {
        return;
    };
    let exit_reason = exit_reason_env(how);
    let run_id = meta.run_id().to_string();
    let session_name = meta.session().as_str().to_string();
    let namespace = meta
        .launch_spec()
        .namespace
        .as_deref()
        .unwrap_or("default")
        .to_string();
    let generation = meta.generation().to_string();
    let session_dir_str = session_dir.to_str().unwrap_or("").to_string();

    let mut callback_results: Vec<serde_json::Value> = Vec::new();

    for (i, callback_cmd) in on_exit_callbacks.iter().enumerate() {
        let argv = shell_words::split(callback_cmd).unwrap_or_else(|_| vec![callback_cmd.clone()]);
        if argv.is_empty() {
            continue;
        }
        let result = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .env("TENDR_SESSION", &session_name)
            .env("TENDR_NAMESPACE", &namespace)
            .env("TENDR_RUN_ID", &run_id)
            .env("TENDR_GENERATION", &generation)
            .env("TENDR_EXIT_REASON", &exit_reason)
            .env("TENDR_SESSION_DIR", &session_dir_str)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output();

        let record = match result {
            Ok(output) if output.status.success() => {
                serde_json::json!({"index": i, "command": callback_cmd, "status": "ok"})
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                serde_json::json!({
                    "index": i,
                    "command": callback_cmd,
                    "status": "failed",
                    "exit_code": output.status.code(),
                    "stderr": stderr.trim()
                })
            }
            Err(e) => {
                serde_json::json!({
                    "index": i,
                    "command": callback_cmd,
                    "status": "spawn_failed",
                    "error": e.to_string()
                })
            }
        };
        // The durable per-callback fact: emitted as each
        // callback finishes, same record shape as the batch file.
        lifecycle.append_fact(Fact::CallbackFinished, &record);
        callback_results.push(record);
    }

    // Write callback results keyed by run_id, outside the session dir
    // This survives --replace (which removes the session dir)
    let callbacks_dir = session_dir
        .ancestors()
        .find(|p| p.ends_with("sessions"))
        .and_then(|p| p.parent())
        .map(|tendr_root| tendr_root.join("callbacks"));

    if let Some(dir) = callbacks_dir {
        let _ = std::fs::create_dir_all(&dir);
        let record = serde_json::json!({
            "run_id": run_id,
            "session": session_name,
            "namespace": namespace,
            "callbacks": callback_results
        });
        let _ = std::fs::write(dir.join(format!("{run_id}.json")), record.to_string());
    }
}

/// `TENDR_EXIT_REASON` for `--on-exit` hooks. `SidecarFailed` is the bare
/// reason name, so a hook can match it exactly; the failing step is in meta.
/// Every other reason keeps the Debug form hooks have always received.
fn exit_reason_env(how: &ExitReason) -> String {
    match how {
        ExitReason::SidecarFailed { .. } => "SidecarFailed".to_owned(),
        other => format!("{other:?}"),
    }
}

/// Forward data from the stdin transport to the child's stdin pipe.
/// Accepts connections in a loop to support multiple pushes.
/// Exits when: child stdin write fails (child exited) or transport is removed.
fn forward_stdin(
    transport: <Current as Platform>::StdinTransport,
    session_dir: PathBuf,
    mut child_stdin: Box<dyn Write + Send>,
    errors: Arc<Mutex<Vec<String>>>,
) {
    use std::io::Read;
    let mut buf = [0u8; 8192];
    loop {
        // Block until a writer connects (returns None if transport removed)
        let mut reader = match Current::accept_stdin_connection(&transport, &session_dir) {
            Some(r) => r,
            None => return, // transport closed/removed
        };
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break, // writer disconnected
                Ok(n) => n,
                Err(e) => {
                    if let Ok(mut errs) = errors.lock() {
                        errs.push(format!("stdin read failed: {e}"));
                    }
                    return;
                }
            };
            if child_stdin.write_all(&buf[..n]).is_err() {
                if let Ok(mut errs) = errors.lock() {
                    errs.push("stdin forwarding: child stdin closed".to_owned());
                }
                return;
            }
        }
    }
}

/// Outcome of offering the meta snapshot to the `start` client. Deliberately
/// not a `Result`: readiness is a courtesy to the client that asked, never a
/// condition of the run (#71), so it must not be `?`-able.
#[must_use = "an undelivered readiness must be recorded as a session warning"]
enum ReadyDelivery {
    Delivered,
    /// The client has gone (killed mid-handshake, its pane closed).
    ClientGone(io::Error),
    /// Readiness went out earlier (the `--after` path signals after its
    /// first dependency scan).
    AlreadySent,
}

impl ReadyDelivery {
    /// Record a lost delivery in meta. Returns whether meta changed.
    fn record(self, meta: &mut Meta) -> bool {
        match self {
            Self::Delivered | Self::AlreadySent => false,
            Self::ClientGone(e) => {
                meta.add_warning(format!("readiness not delivered: start client gone ({e})"));
                true
            }
        }
    }
}

/// Send the meta snapshot over the readiness channel, consuming the writer.
/// The CLI reads this snapshot directly -- no race with subsequent disk writes.
fn deliver_ready(ready: &mut Option<ReadyWriter>, meta: &Meta) -> ReadyDelivery {
    let Some(writer) = ready.take() else {
        return ReadyDelivery::AlreadySent;
    };
    let message = match serde_json::to_string(meta) {
        Ok(json) => format!("OK:{json}\n"),
        Err(e) => format!("ERROR:meta snapshot not serializable: {e}\n"),
    };
    test_ready_gate();
    if let Err(e) = test_fault(SidecarStep::Readiness.as_str()) {
        drop(writer);
        return ReadyDelivery::ClientGone(e);
    }
    match Current::write_ready_signal(writer, &message) {
        Ok(()) => ReadyDelivery::Delivered,
        Err(e) => ReadyDelivery::ClientGone(e),
    }
}

/// Deliver readiness if it is still owed, and persist a lost delivery as a
/// session warning. Infallible by design: the sidecar then carries on exactly
/// as it would have (supervising, waiting on dependencies, or finishing a
/// terminal path). Meta was already written before every call site, so the
/// rewrite only adds the warning; if the rewrite fails too, the warning stays
/// in memory and the next meta write carries it.
fn signal_readiness(session: &SessionDir, ready: &mut Option<ReadyWriter>, meta: &mut Meta) {
    if deliver_ready(ready, meta).record(meta) {
        let _ = test_fault("ready_rewrite")
            .map_err(|e| e.to_string())
            .and_then(|()| session::write_meta_atomic(session, meta).map_err(|e| e.to_string()));
    }
}

use crate::log_files::LogSink;
/// Write one record of a stream to the shared log file. A warning the
/// writer raised (a failed rotation) goes to `failed`, once.
fn write_log_line(
    log: &Mutex<Box<dyn LogSink>>,
    failed: &std::sync::mpsc::Sender<String>,
    tag: char,
    line: String,
    terminator: Option<crate::log::Terminator>,
) -> io::Result<()> {
    let formatted = serde_json::to_string(&crate::log::LogLine {
        ts: crate::log::timestamp_secs(),
        tag: tag.to_string(),
        content: serde_json::Value::String(line),
        terminator,
    })
    .expect("JSON serialization cannot fail")
        + "\n";
    test_fault("output_log_write")?;
    let mut log = lock(log);
    log.write_all(formatted.as_bytes())?;
    if let Some(warning) = log.take_warning() {
        let _ = failed.send(warning);
    }
    Ok(())
}

/// The warning for a stream whose `output.log` write failed.
fn log_write_warning(tag: char, e: &io::Error) -> String {
    let stream = if tag == 'E' { "stderr" } else { "stdout" };
    format!("{stream} capture: output.log write failed; later output not logged: {e}")
}

/// How much a pipe capture reads at once.
const PIPE_READ_BYTES: usize = 8192;

/// Read a pipe stream and write its records to the shared log file, framed
/// by [`PipeFramer`]: each record is written as soon as it ends, and none
/// holds more than [`crate::log::MAX_RECORD_BYTES`]. Invalid UTF-8 is logged
/// lossily. Each record is then offered to `ready`, the run's output ready
/// check, if it has one. `telemetry` follows the bytes waiting for a
/// terminator. After the first failed write, send its warning to `failed`,
/// then read the rest unlogged so the child never blocks: unparsed, unless
/// the ready check still needs its records.
fn capture_stream(
    mut stream: Box<dyn std::io::Read + Send>,
    tag: char,
    log: &Mutex<Box<dyn LogSink>>,
    failed: &std::sync::mpsc::Sender<String>,
    mut ready: Option<OutputMatcher>,
    delimiter: crate::model::spec::LogDelimiter,
    telemetry: &crate::pipe_reader::Telemetry,
) {
    let slot = usize::from(tag == 'E');
    let mut framer = PipeFramer::new(delimiter);
    let mut logging = true;
    let mut emit = |bytes: &[u8], terminator| -> io::Result<()> {
        if logging {
            let text = String::from_utf8_lossy(bytes).into_owned();
            match write_log_line(log, failed, tag, text, terminator) {
                Ok(()) => telemetry.record_written(),
                Err(e) => {
                    let _ = failed.send(log_write_warning(tag, &e));
                    if ready.is_none() {
                        return Err(e);
                    }
                    logging = false;
                }
            }
        }
        if let Some(ready) = ready.as_mut() {
            ready.record(bytes, terminator);
        }
        Ok(())
    };
    let mut buf = vec![0u8; PIPE_READ_BYTES];
    let written = loop {
        let n = match stream.read(&mut buf) {
            Ok(0) => break framer.finish(&mut emit),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break framer.finish(&mut emit), // pipe closed
        };
        let fed = framer.feed(&buf[..n], &mut emit);
        telemetry.set_pending(slot, framer.pending());
        if fed.is_err() {
            break fed;
        }
    };
    telemetry.set_pending(slot, 0);
    if written.is_err() {
        let _ = io::copy(&mut stream, &mut io::sink());
    }
}

/// Read raw bytes from a stream, record them, write them to the log, offer
/// them to `ready`, the run's output ready check, and tee them to the attach
/// sink. Used for PTY sessions where a human may be attached.
#[allow(clippy::too_many_arguments)]
fn capture_stream_with_tee(
    mut stream: Box<dyn std::io::Read + Send>,
    tag: char,
    log: &Mutex<Box<dyn LogSink>>,
    failed: &std::sync::mpsc::Sender<String>,
    attach_sink: &AttachSink,
    recorder: Option<&Recorder>,
    mut ready: Option<OutputMatcher>,
) {
    let mut buf = [0u8; PTY_READ_BYTES];
    let mut logging = true;
    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };

        // Record first: sequencing never waits for storage.
        if let Some(recorder) = recorder {
            recorder.output(&buf[..n]);
        }

        // Write to log (best-effort chunk-based transcript). After the first
        // failed write, skip the log but keep recording and teeing.
        if logging {
            let text = String::from_utf8_lossy(&buf[..n]);
            for line in text.lines() {
                if let Err(e) = write_log_line(log, failed, tag, line.to_owned(), None) {
                    let _ = failed.send(log_write_warning(tag, &e));
                    logging = false;
                    break;
                }
            }
        }
        if let Some(ready) = ready.as_mut() {
            ready.chunk(&buf[..n]);
        }

        // Append raw bytes to the ring the viewers send from; never block.
        // The chunk's offset is assigned here, under the tee's lock. A sender
        // stuck writing to a client that stopped reading cannot see its
        // cursor evicted, so every cursor (at most nine) is checked here, and
        // a lost one's socket is shut down, which unblocks that write.
        let mut tee = lock(attach_sink);
        tee.modes.feed(&buf[..n]);
        tee.last_output = Some(std::time::Instant::now());
        let span = tee.ring.append(&buf[..n]);
        if let Some(viewer) = tee.viewer.take_if(|v| v.cursor.is_lost(span)) {
            (viewer.disconnect)(); // its sender failed, or it fell a whole ring behind
        }
        tee.watchers.retain(|watcher| {
            let lost = watcher.cursor.is_lost(span);
            if lost {
                (watcher.disconnect)();
            }
            !lost
        });
    }
}

/// The PTY input the single writer drives: the terminal's input, its
/// window size, and the recorder that records applied sizes and, with
/// `record_input` (`start --record-input`), the input written.
struct PtyDevice {
    writer: crate::platform::PtyWriter,
    resize: Option<crate::platform::PtyResize>,
    recorder: Option<Recorder>,
    record_input: bool,
    /// A file to create the first time the PTY refuses input as full
    /// ([`pty_full_marker`]).
    full_marker: Option<std::path::PathBuf>,
}

/// In debug builds, the path in `TENDR_TEST_PTY_FULL_FILE`: a test whose
/// input must be stuck on a full PTY learns that it is, rather than infer it
/// from a forwarder that has not moved for a while, which load can fake.
/// Release builds read no variable.
fn pty_full_marker() -> Option<std::path::PathBuf> {
    if cfg!(debug_assertions) {
        std::env::var_os("TENDR_TEST_PTY_FULL_FILE").map(std::path::PathBuf::from)
    } else {
        None
    }
}

impl crate::model::pty_control::PtyInputSink for PtyDevice {
    fn try_write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = match &self.recorder {
            Some(recorder) if self.record_input => {
                recorder.input_written(bytes, |bytes| self.writer.try_write(bytes))
            }
            _ => self.writer.try_write(bytes),
        };
        if matches!(&written, Err(e) if e.kind() == io::ErrorKind::WouldBlock) {
            if let Some(marker) = self.full_marker.take() {
                let _ = std::fs::write(marker, b"");
            }
        }
        written
    }
}

impl crate::pty_input::WritablePty for PtyDevice {
    fn wait_writable(&self, timeout: std::time::Duration) -> io::Result<bool> {
        self.writer.wait_writable(timeout)
    }

    fn resize(&self, size: crate::recording::Geometry, cause: crate::recording::ResizeCause) {
        let Some(resize) = &self.resize else {
            return;
        };
        let apply = || resize.apply(size);
        let _ = match &self.recorder {
            Some(recorder) => recorder.resize_applied(size, cause, apply),
            None => apply(),
        };
    }

    fn size(&self) -> Option<crate::recording::Geometry> {
        self.resize.as_ref()?.size()
    }
}

/// A live attach connection: a handle used only to shut the connection
/// down, and how to retire it when a takeover supersedes it.
struct Registered {
    control: crate::attach_endpoint::Stream,
    retirement: Retirement,
}

/// How a superseded connection is retired.
enum Retirement {
    /// An attach client: told with `MSG_RETIRED` through its framed writer
    /// (shared with its output sender), then shut down.
    Viewer {
        conn: Arc<Mutex<Box<dyn Write + Send>>>,
    },
    /// A push: flagged revoked and its read side shut down, which wakes a handler
    /// waiting for the next frame; the handler then reports the outcome itself.
    Push { revoked: Arc<AtomicBool> },
    /// A read-only viewer: never superseded, since it holds no control. It is
    /// registered only so the run's end shuts it down.
    Watcher,
}

/// Live attach connections by controller identity, so a takeover can retire
/// exactly the superseded connection, and so the run's end can shut every
/// connection down, watchers included.
#[derive(Clone, Default)]
struct ConnectionRegistry(Arc<Mutex<RegistryState>>);

#[derive(Default)]
struct RegistryState {
    live: std::collections::HashMap<crate::model::pty_control::HolderId, Registered>,
    /// Set when the run ends; nothing registers after that.
    closed: bool,
}

impl ConnectionRegistry {
    /// Register a connection. Returns false, dropping `entry`, once the run has
    /// ended: the caller must reject the connection.
    #[must_use]
    fn insert(&self, holder: crate::model::pty_control::HolderId, entry: Registered) -> bool {
        let mut state = lock(&self.0);
        if state.closed {
            return false;
        }
        state.live.insert(holder, entry);
        true
    }

    /// Refuse every connection from now on, leaving the live ones as they
    /// are: the run is ending, and a client that resolved the endpoint just
    /// before it went (a pipe's listener outlives the breadcrumb) must not be
    /// admitted into the window before the viewers are ended.
    fn close_admission(&self) {
        lock(&self.0).closed = true;
    }

    fn remove(&self, holder: crate::model::pty_control::HolderId) -> Option<Registered> {
        lock(&self.0).live.remove(&holder)
    }

    /// Remove `holder` for retirement, unless it is a watcher: a watcher is
    /// never retired, whatever identity a takeover names.
    fn remove_retirable(&self, holder: crate::model::pty_control::HolderId) -> Option<Registered> {
        let mut state = lock(&self.0);
        if matches!(state.live.get(&holder)?.retirement, Retirement::Watcher) {
            return None;
        }
        state.live.remove(&holder)
    }

    fn contains(&self, holder: crate::model::pty_control::HolderId) -> bool {
        lock(&self.0).live.contains_key(&holder)
    }

    /// Refuse further registrations and shut every live connection down, so
    /// each client sees end of stream and each handler thread exits. The same
    /// lock as `insert`, so no connection can slip in after the sweep.
    fn close(&self) {
        let entries: Vec<Registered> = {
            let mut state = lock(&self.0);
            state.closed = true;
            state.live.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            if let Retirement::Push { revoked } = &entry.retirement {
                revoked.store(true, Ordering::SeqCst);
            }
            let _ = entry.control.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// Ends a PTY session's attach side when its run ends, in two steps around
/// the terminal record.
///
/// Before it ([`Self::record_effects`]): the run's side effects already
/// decided are recorded, so they precede the terminal event and meta write.
/// The effects thread then stops, so nothing reaches the session paths after
/// the terminal record, when they may belong to a replacement run (finding 3;
/// invalid-states review, findings 1 and 5).
///
/// After it ([`Self::end_viewers`]): every viewer is sent the run's output up
/// to its last byte ([`flush_viewers`]), which is also its end notice, and
/// then every connection is shut down (PR #68 review, finding 1). So a
/// viewer that has seen the run end can rely on the terminal record being on
/// disk: `attach; status` shows the run ended, `attach; export` the
/// recording's end (it waits for the close).
struct PtyTeardown {
    registry: ConnectionRegistry,
    effects: RunEffects,
    sink: AttachSink,
}

impl PtyTeardown {
    /// Admission is closed first, so no one joins while the effects are
    /// recorded and the terminal record is written.
    fn record_effects(&self) {
        self.registry.close_admission();
        self.effects.flush_and_stop();
    }

    fn end_viewers(&self) {
        flush_viewers(&self.sink, run_end_flush(), true);
        self.registry.close();
    }

    /// The run's record could not be written: every viewer is still sent the
    /// run's output, but no end of it, and the connections are shut down, as
    /// when a sidecar is lost. A watcher then knows it was cut off (84); a
    /// controller's attach still exits 0, as it does after a lost sidecar.
    fn interrupt_viewers(&self) {
        flush_viewers(&self.sink, run_end_flush(), false);
        self.registry.close();
    }
}

/// How long the run's end waits for its viewers to be sent the last of its
/// output before it shuts their connections: a viewer that is not reading
/// is cut off then, and gets no more.
const RUN_END_FLUSH: std::time::Duration = std::time::Duration::from_secs(2);

/// [`RUN_END_FLUSH`]. Debug builds accept `TENDR_TEST_RUN_END_FLUSH_MS` so
/// tests whose viewers must get the run's last output are not cut off by a
/// loaded machine.
fn run_end_flush() -> std::time::Duration {
    crate::test_timer::or_env("TENDR_TEST_RUN_END_FLUSH_MS", RUN_END_FLUSH)
}

/// At the run's end, once capture has appended its last output: finish the
/// ring, so each viewer's sender ends once it has sent everything, and wait
/// up to `within` for every viewer installed now (the controller's and the
/// watchers') to have done so and closed its cursor. Shutting a connection
/// before then would cut its client off short of the run's last bytes. With
/// `end` true each sender then tells its viewer the run ended; with it false
/// each just stops, so the viewer gets the bytes and no end of them.
fn flush_viewers(sink: &AttachSink, within: std::time::Duration, end: bool) {
    let (ring, cursors) = {
        let tee = lock(sink);
        let cursors: Vec<_> = tee
            .viewer
            .iter()
            .chain(&tee.watchers)
            .map(|viewer| Arc::clone(&viewer.cursor))
            .collect();
        (Arc::clone(&tee.ring), cursors)
    };
    let until = std::time::Instant::now() + within;
    ring.finish(end);
    ring.wait_closed(&cursors, until);
}

/// A change of who owns the PTY's input, with the controller epoch it
/// concerns: the one granted, or the one released.
#[derive(Debug, Clone, Copy)]
enum ControlChange {
    /// A human took control.
    Human(
        crate::pty_input::Trigger,
        crate::model::pty_control::ControllerEpoch,
    ),
    /// The human released it; it falls back to the agent.
    Released(crate::model::pty_control::ControllerEpoch),
}

/// The `pty.control_changed` event's `trigger`.
#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ChangeTrigger {
    Attach,
    Takeover,
    /// A reconnecting client regained the control it held; never a takeover,
    /// even though it may retire its own stale connection.
    Resume,
    Detach,
}

impl ControlChange {
    fn owner(self) -> PtyControl {
        match self {
            Self::Human(..) => PtyControl::HumanControl,
            Self::Released(_) => PtyControl::AgentControl,
        }
    }

    fn trigger(self) -> ChangeTrigger {
        use crate::pty_input::Trigger;
        match self {
            Self::Human(Trigger::Attach, _) => ChangeTrigger::Attach,
            Self::Human(Trigger::Takeover, _) => ChangeTrigger::Takeover,
            Self::Human(Trigger::Resume, _) => ChangeTrigger::Resume,
            Self::Released(_) => ChangeTrigger::Detach,
        }
    }

    fn epoch(self) -> crate::model::pty_control::ControllerEpoch {
        match self {
            Self::Human(_, epoch) | Self::Released(epoch) => epoch,
        }
    }
}

/// A side effect of a PTY run, for the session's event log and `meta.json`.
/// The run's effects thread ([`RunEffects`]) is the only thread that writes
/// them, so the teardown's flush orders every one before the terminal record.
enum RunEffect {
    /// `pty.control_changed`, then the new owner published to the guard and
    /// patched into `meta.json`.
    ControlChanged(ControlChange),
    /// `pty.input_revoked`: `accepted` of `total` bytes a superseded or
    /// disconnected controller queued were written.
    InputRevoked {
        kind: crate::model::pty_control::ControllerKind,
        accepted: usize,
        total: usize,
    },
    /// `recording.stopped`, then the stop patched into `meta.json`.
    RecordingStopped(crate::recorder::Stopped),
    /// Everything sent earlier is recorded: acknowledge and carry on.
    Recorded(std::sync::mpsc::SyncSender<()>),
    /// Everything sent earlier is recorded: acknowledge and stop.
    Flush(std::sync::mpsc::SyncSender<()>),
}

#[derive(serde::Serialize)]
struct ControlChangedData {
    control: PtyControl,
    trigger: ChangeTrigger,
    /// The controller epoch granted, or released by a detach. A takeover
    /// grants the epoch after the retired controller's.
    epoch: u64,
}

#[derive(serde::Serialize)]
struct InputRevokedData {
    kind: crate::model::pty_control::ControllerKind,
    accepted: usize,
    total: usize,
}

#[derive(serde::Serialize)]
struct RecordingStoppedData {
    last_recorded_sequence: Option<u64>,
    #[serde(flatten)]
    reason: RecordingStopReason,
}

/// Records a PTY run's side effects on their own thread, in the order they
/// were decided, so a slow or stalled state root never delays a takeover's
/// acknowledgement, any PTY input step, or capture (PR #68 review, finding 3).
struct RunEffects {
    tx: std::sync::mpsc::Sender<RunEffect>,
}

impl RunEffects {
    /// Start the thread. `control` is the live owner the guard folds into its
    /// whole-meta writes; this thread updates it.
    fn spawn(
        session_dir: PathBuf,
        mut facts: LifecycleEvents,
        control: Arc<Mutex<PtyControl>>,
    ) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // WAL order (spec §3.6): each fact is appended before any meta
            // write can carry what it reports. The append itself is
            // best-effort, not fsynced. Meta patches are under META_WRITE, so
            // a guard write either precedes the patch or folds its state in.
            for effect in rx {
                match effect {
                    RunEffect::ControlChanged(change) => {
                        let owner = change.owner();
                        facts.append_fact(
                            Fact::ControlChanged,
                            &ControlChangedData {
                                control: owner.clone(),
                                trigger: change.trigger(),
                                epoch: change.epoch().get(),
                            },
                        );
                        let _serialized = lock(&META_WRITE);
                        *lock(&control) = owner.clone();
                        patch_meta_file(&session_dir, |meta| meta.set_pty_control(owner));
                    }
                    RunEffect::InputRevoked {
                        kind,
                        accepted,
                        total,
                    } => facts.append_fact(
                        Fact::InputRevoked,
                        &InputRevokedData {
                            kind,
                            accepted,
                            total,
                        },
                    ),
                    RunEffect::RecordingStopped(stopped) => {
                        facts.append_fact(
                            Fact::RecordingStopped,
                            &RecordingStoppedData {
                                last_recorded_sequence: stopped
                                    .last_recorded
                                    .map(crate::recording::Sequence::get),
                                reason: stop_reason(stopped.reason),
                            },
                        );
                        let _serialized = lock(&META_WRITE);
                        patch_meta_file(&session_dir, |meta| {
                            if let Some(mut recording) =
                                meta.pty().and_then(|p| p.recording.clone())
                            {
                                recording.state = stopped_state(stopped, None);
                                meta.set_pty_recording(recording);
                            }
                        });
                    }
                    RunEffect::Recorded(done) => {
                        let _ = done.send(());
                    }
                    RunEffect::Flush(done) => {
                        let _ = done.send(());
                        return;
                    }
                }
            }
        });
        Self { tx }
    }

    fn sender(&self) -> std::sync::mpsc::Sender<RunEffect> {
        self.tx.clone()
    }

    /// Wait until every effect sent so far is recorded, then stop: an effect
    /// sent later queues behind the flush and is dropped with the channel,
    /// never recorded.
    fn flush_and_stop(&self) {
        let (done, flushed) = std::sync::mpsc::sync_channel(1);
        if self.tx.send(RunEffect::Flush(done)).is_ok() {
            let _ = flushed.recv();
        }
    }
}

/// Connections awaiting their first frame (a hello or a resume). Only the run
/// owner can connect, so stalling them all locks only the owner out, and only
/// for [`crate::attach_proto::HELLO_TIMEOUT`].
const PENDING_CONNECTIONS: usize = 5;

/// Attaches, takeovers, resumes and pushes. A retiring controller keeps its
/// connection about 2.4 s (its retirement write plus
/// [`TAKEOVER_RECORD_GRACE`]), so repeated takeovers need a cap.
const CONTROLLER_CONNECTIONS: usize = 8;

/// A capped count of connections of one kind.
struct Pool {
    in_use: std::sync::atomic::AtomicUsize,
    cap: usize,
}

impl Pool {
    fn new(cap: usize) -> Arc<Self> {
        Arc::new(Self {
            in_use: std::sync::atomic::AtomicUsize::new(0),
            cap,
        })
    }

    /// A slot, held until the returned guard drops; `None` if all are taken.
    fn take(self: &Arc<Self>) -> Option<Slot> {
        // `try_update` is the new name, but it is not in the advertised MSRV;
        // keep `fetch_update` until the MSRV reaches it.
        #[allow(deprecated)]
        let taken = self
            .in_use
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < self.cap).then_some(n + 1)
            })
            .ok();
        taken.map(|_| Slot(Arc::clone(self)))
    }
}

/// One taken slot of a [`Pool`], returned when dropped.
struct Slot(Arc<Pool>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.in_use.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The admission pools of one run's attach socket. Every connection holds a
/// pending slot until its first frame is read, then gives it back before
/// taking the slot of the mode it asked for.
#[derive(Clone)]
struct AttachPools {
    pending: Arc<Pool>,
    controllers: Arc<Pool>,
    watchers: Arc<Pool>,
}

impl Default for AttachPools {
    fn default() -> Self {
        Self {
            pending: Pool::new(PENDING_CONNECTIONS),
            controllers: Pool::new(CONTROLLER_CONNECTIONS),
            watchers: Pool::new(WATCH_CONNECTIONS),
        }
    }
}

/// Refuse a connection for which its pool has no free slot.
fn reject_full(stream: &mut crate::attach_endpoint::Stream) {
    reject_connection(stream, RejectClass::Runtime, "too many attach connections");
}

/// Ownership side effects, decided on the input writer thread. Only the
/// connection registry is touched there; the event log and `meta.json` are
/// written by [`RunEffects`]. Nothing here checks whether the run has ended:
/// an effect sent after the teardown's flush is never recorded.
struct SidecarControlHooks {
    effects: std::sync::mpsc::Sender<RunEffect>,
    registry: ConnectionRegistry,
    attach_sink: AttachSink,
    retire_waits: RetireWaits,
}

impl SidecarControlHooks {
    /// Queue an effect. Never blocks: the queue is unbounded, and once the
    /// effects thread has stopped the send fails and the effect is dropped.
    fn record(&self, effect: RunEffect) {
        let _ = self.effects.send(effect);
    }
}

impl crate::pty_input::ControlHooks for SidecarControlHooks {
    fn human_control(
        &mut self,
        trigger: crate::pty_input::Trigger,
        epoch: crate::model::pty_control::ControllerEpoch,
    ) {
        // Minimal by design: who owns the PTY's input, nothing else.
        self.record(RunEffect::ControlChanged(ControlChange::Human(
            trigger, epoch,
        )));
    }

    fn human_released(&mut self, epoch: crate::model::pty_control::ControllerEpoch) {
        self.record(RunEffect::ControlChanged(ControlChange::Released(epoch)));
    }

    fn retire(
        &mut self,
        holder: crate::model::pty_control::HolderId,
        kind: crate::model::pty_control::ControllerKind,
        epoch: crate::model::pty_control::ControllerEpoch,
    ) {
        // Forget the connection now, on the writer thread, before the successor
        // is granted control: from here on it can never install a viewer. An
        // unregistered holder (a FIFO exec forwarder) learns of revocation from
        // its write outcomes.
        let _ = kind;
        let Some(entry) = self.registry.remove_retirable(holder) else {
            return;
        };
        match entry.retirement {
            // Never removed for retirement: a watcher holds no control.
            Retirement::Watcher => {}
            Retirement::Push { revoked } => {
                // Nonblocking: interrupt a handler idling on its next frame. A
                // handler waiting on a PTY write gets a NotAuthorized outcome.
                revoked.store(true, Ordering::SeqCst);
                let _ = entry.control.shutdown(std::net::Shutdown::Read);
            }
            Retirement::Viewer { conn } => {
                // The takeover's `pty.control_changed` is already queued; this
                // tells the retiring thread when it is in the event log.
                let (done, recorded) = std::sync::mpsc::sync_channel(1);
                self.record(RunEffect::Recorded(done));
                // Notifying and shutting down may wait on a stalled connection;
                // never block the writer with that.
                let sink = Arc::clone(&self.attach_sink);
                let control = entry.control;
                let waits = self.retire_waits.clone();
                std::thread::spawn(move || {
                    retire_connection(holder, epoch, &conn, &control, &sink, &recorded, &waits)
                });
            }
        }
    }

    fn input_revoked(
        &mut self,
        kind: crate::model::pty_control::ControllerKind,
        accepted: usize,
        total: usize,
    ) {
        self.record(RunEffect::InputRevoked {
            kind,
            accepted,
            total,
        });
    }
}

/// How long retiring a client that may not have been told waits for the
/// takeover to reach the event log before ending its connection.
const TAKEOVER_RECORD_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// How [`retire_connection`] waits: for the framed writer, then for the
/// takeover's record. Always the default outside tests; a test lengthens
/// them so that load cannot end either wait.
#[derive(Clone)]
struct RetireWaits {
    /// Attempts to take the framed writer, 10 ms apart.
    lock_attempts: u32,
    /// How long to wait for the record: [`TAKEOVER_RECORD_GRACE`].
    record_grace: std::time::Duration,
    /// Told of each attempt that finds the writer busy.
    #[cfg(test)]
    contended: Option<std::sync::mpsc::Sender<()>>,
}

impl Default for RetireWaits {
    fn default() -> Self {
        Self {
            lock_attempts: 20,
            record_grace: TAKEOVER_RECORD_GRACE,
            #[cfg(test)]
            contended: None,
        }
    }
}

/// Finish retiring a connection the takeover hook has already removed from the
/// registry: tell it, shut the socket down (which also unblocks any output
/// write stuck on it), and drop its viewer if it had installed one.
///
/// The client is told in one of two ways, and nothing here can block on it
/// for long: the takeover has already been decided, and the shutdown follows
/// either way.
///
/// - **`MSG_RETIRED`**, if it can be sent. It shares the connection's framed
///   writer with the viewer's sender, which holds the lock for one output
///   frame at a time, so a client that reads its output gets the message
///   after up to 200 ms of lock attempts and a write of up to 200 ms.
/// - **The event log**, otherwise. The lock stays held only while an output
///   write is stalled, that is, while the client is not reading, and such a
///   client could not read a message queued behind that output either (PR #68
///   review, open question a). It sees only end of stream, whenever it reads
///   again, and then looks for the takeover of its epoch in the event log. So
///   the connection ends only once the takeover's `pty.control_changed` is
///   recorded (`recorded` acknowledges it), or after
///   [`TAKEOVER_RECORD_GRACE`] if the state root is stalled.
///
/// The connection also waits for the record when an output write was in
/// flight at the first attempt, even if `MSG_RETIRED` was then written: that
/// write may have ended part-way through a frame, and the client cannot read
/// a message that follows a torn frame.
fn retire_connection(
    holder: crate::model::pty_control::HolderId,
    epoch: crate::model::pty_control::ControllerEpoch,
    conn: &Mutex<Box<dyn Write + Send>>,
    control: &crate::attach_endpoint::Stream,
    sink: &AttachSink,
    recorded: &std::sync::mpsc::Receiver<()>,
    waits: &RetireWaits,
) {
    use crate::attach_proto::{Frame, write_frame};

    let _ = control.set_write_timeout(Some(std::time::Duration::from_millis(200)));
    let mut told = false;
    let mut contended = false;
    for _ in 0..waits.lock_attempts {
        if let Ok(mut conn) = conn.try_lock() {
            told = write_frame(&mut *conn, &Frame::Retired(epoch)).is_ok();
            break;
        }
        contended = true;
        #[cfg(test)]
        if let Some(contended) = &waits.contended {
            let _ = contended.send(());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if contended || !told {
        // Returns at once if the effects thread has stopped: the run ended.
        let _ = recorded.recv_timeout(waits.record_grace);
    }
    let _ = control.shutdown(std::net::Shutdown::Both);
    lock(sink).forget(holder);
}

/// One acknowledged agent push: claim control if nobody holds it, write each
/// received frame before reading the next (so the client feels the PTY's
/// backpressure), and report exactly what was written.
///
/// The claim is released only after all input is written. Neither of the
/// handler's two waits can hold control hostage:
///
/// - **waiting for the next frame:** a takeover retires the registered push,
///   which flags it revoked and shuts its read side down; the handler wakes and
///   reports `revoked`;
/// - **waiting for a PTY write:** a takeover makes the write outcome
///   `NotAuthorized`; a client that vanishes is noticed by polling for hang-up,
///   and its input is cancelled.
///
/// A push that stops early reports how far it got. A vanished client gets no
/// report; its connection is simply gone.
fn handle_push_connection(
    mut stream: crate::attach_endpoint::Stream,
    writer: &crate::pty_input::InputWriter,
    registry: &ConnectionRegistry,
) {
    use crate::attach_proto::{Frame, FrameError, Progress, PushOutcome, read_frame, write_frame};
    use crate::model::pty_control::{ControllerKind, IncompleteReason, InputOutcome};

    let holder = writer.next_holder();
    let revoked = Arc::new(AtomicBool::new(false));
    let Ok(control) = stream.try_clone() else {
        return;
    };
    // Register before claiming, so a takeover right after the grant retires it.
    let registered = registry.insert(
        holder,
        Registered {
            control,
            retirement: Retirement::Push {
                revoked: Arc::clone(&revoked),
            },
        },
    );
    if !registered {
        return reject_connection(&mut stream, RejectClass::Control, "session ended");
    }
    let handle = match writer.claim(holder, ControllerKind::Agent) {
        Ok(handle) => handle,
        Err(e) => {
            registry.remove(holder);
            return reject_request(&mut stream, &e);
        }
    };
    // The client vanished or broke the protocol: cancel its input.
    let gone = |stream: &crate::attach_endpoint::Stream, handle| {
        registry.remove(holder);
        let _ = stream.shutdown(std::net::Shutdown::Both);
        writer.disconnect(handle);
    };
    if write_frame(&mut stream, &Frame::Accepted(handle.epoch())).is_err() {
        return gone(&stream, handle);
    }

    // Bytes of the frames written so far: every byte of each, since a frame
    // not written in full ends the push. The outcome is built from this and
    // the frame that stopped it, so it can only report what happened.
    let mut written = 0u64;
    let outcome = loop {
        match read_frame(&mut stream) {
            Ok(Frame::Data(payload)) => {
                let len = payload.len() as u64;
                let Some(outcome) = writer.submit(&handle, payload) else {
                    continue; // an empty frame writes nothing
                };
                // The bytes of this frame that were not written.
                let stopped = |accepted: u64| Progress {
                    accepted: written + accepted,
                    unwritten: len - accepted,
                };
                match await_push_write(&outcome, &stream, &revoked) {
                    PushWrite::Done(InputOutcome::Accepted { .. }) => written += len,
                    PushWrite::Done(InputOutcome::Incomplete {
                        accepted, reason, ..
                    }) => {
                        let progress = stopped(accepted as u64);
                        break if matches!(reason, IncompleteReason::NotAuthorized(_)) {
                            PushOutcome::Revoked(progress)
                        } else {
                            PushOutcome::Closed(progress)
                        };
                    }
                    PushWrite::WriterGone => break PushOutcome::Closed(stopped(0)),
                    PushWrite::ClientGone => return gone(&stream, handle),
                }
            }
            Ok(Frame::Detach) => {
                // Every frame was written before the next was read, and any
                // frame that was not stopped the loop: all of this push is
                // written. A takeover that lands before the end marker is
                // served supersedes nothing still to write, so the push is
                // `written` either way (PR #68 review, finding 4).
                break PushOutcome::Written { bytes: written };
            }
            // Other frames, and unknown or malformed ones, are ignored.
            Ok(_) | Err(FrameError::Malformed(_) | FrameError::Unknown(_)) => {}
            Err(FrameError::Io(_)) if revoked.load(Ordering::SeqCst) => {
                break PushOutcome::Revoked(Progress {
                    accepted: written,
                    unwritten: 0,
                });
            }
            Err(FrameError::Io(_)) => return gone(&stream, handle),
        }
    };
    // A revoked handle releases nothing, so a push taken over after its last
    // frame must not wait for an end marker served behind its successor's
    // input; nothing of its own is still queued either way.
    if matches!(outcome, PushOutcome::Written { .. }) && !revoked.load(Ordering::SeqCst) {
        // The end marker releases control if it is still held.
        writer.end_of_input_and_wait(handle);
    } else {
        writer.disconnect(handle); // release if still held; nothing else is queued
    }
    registry.remove(holder);
    let _ = write_frame(&mut stream, &Frame::InputDone(outcome));
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// How waiting for one push write ended.
enum PushWrite {
    Done(crate::model::pty_control::InputOutcome),
    WriterGone,
    ClientGone,
}

/// Wait for a push write's outcome, watching for the client to vanish. On
/// [`PushWrite::ClientGone`] the caller disconnects the handle, which cancels
/// the write, so the wait cannot outlast the PTY accepting nothing.
fn await_push_write(
    outcome: &std::sync::mpsc::Receiver<crate::model::pty_control::InputOutcome>,
    stream: &crate::attach_endpoint::Stream,
    revoked: &AtomicBool,
) -> PushWrite {
    use std::sync::mpsc::RecvTimeoutError;

    loop {
        match outcome.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(done) => return PushWrite::Done(done),
            Err(RecvTimeoutError::Disconnected) => return PushWrite::WriterGone,
            // A retired push shut its own read side down; its write outcome
            // (NotAuthorized) is what ends the wait, not a hang-up.
            Err(RecvTimeoutError::Timeout)
                if !revoked.load(Ordering::SeqCst)
                    && crate::attach_endpoint::peer_hung_up(stream) =>
            {
                return PushWrite::ClientGone;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Where an installed viewer's output starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Placement {
    /// The offset of the first output byte the viewer is sent.
    from: u64,
    /// What the ring held, when the viewer asked to resume from an offset
    /// outside it: it is then placed at the head instead.
    gone: Option<output_ring::Span>,
}

/// Which of the tee's viewers a connection installs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seat {
    /// The controller's, replacing its predecessor's.
    Controller,
    /// One of the read-only viewers, beside the others.
    Watcher,
}

/// Install `holder`'s viewer in `seat` unless its connection has been
/// retired, or the run has ended, with a cursor at `resume` if the ring
/// holds that offset, and otherwise (or with no `resume`) at the ring's head.
/// Returns where its output starts, which the reply tells it, and what its
/// sender sends.
///
/// The mode replay is sent first unless the viewer resumes where it left
/// off: its terminal already has those modes.
///
/// The registry check, the span and the install are all taken under the
/// sink lock. Combined with retirement removing the holder from the
/// registry synchronously (on the writer thread, before the successor is
/// even granted control), a retired connection can never install its viewer
/// over its successor's.
fn install_viewer(
    registry: &ConnectionRegistry,
    sink: &AttachSink,
    holder: crate::model::pty_control::HolderId,
    seat: Seat,
    resume: Option<u64>,
    disconnect: Box<dyn Fn() + Send>,
) -> (Placement, Option<ViewerStart>) {
    let mut tee = lock(sink);
    // Stable while the tee's lock is held: capture appends under it.
    let span = tee.ring.span();
    let placement = match resume {
        Some(offset) if (span.oldest..=span.head).contains(&offset) => Placement {
            from: offset,
            gone: None,
        },
        Some(_) => Placement {
            from: span.head,
            gone: Some(span),
        },
        None => Placement {
            from: span.head,
            gone: None,
        },
    };
    if !registry.contains(holder) {
        return (placement, None);
    }
    // Under the tee's lock, so the modes replayed are exactly those of the
    // output before the cursor: no output lands between the replay and the
    // output that follows it.
    let replay = if resume.is_some() && placement.gone.is_none() {
        Vec::new()
    } else {
        tee.modes.replay()
    };
    let cursor = tee
        .ring
        .cursor_at(placement.from)
        .expect("the placement is in the span, read under the same lock");
    let viewer = AttachViewer {
        holder,
        cursor: Arc::clone(&cursor),
        disconnect,
    };
    match seat {
        Seat::Controller => tee.viewer = Some(viewer),
        Seat::Watcher => tee.watchers.push(viewer),
    }
    let start = ViewerStart {
        ring: Arc::clone(&tee.ring),
        cursor,
        replay,
    };
    (placement, Some(start))
}

/// Accept attach connections for the run `run_id` until the listener closes.
fn run_attach_listener(
    listener: &crate::attach_endpoint::Listener,
    run_id: RunId,
    writer: &crate::pty_input::InputWriter,
    registry: &ConnectionRegistry,
    attach_sink: &AttachSink,
    pools: &AttachPools,
) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else {
            continue;
        };
        // Only the run owner's own processes may attach. The socket directory
        // is already owner-only; this checks the connecting process itself.
        if crate::attach_endpoint::verify_peer(&stream).is_err() {
            reject_connection(&mut stream, RejectClass::Identity, "peer identity rejected");
            continue;
        }
        let Some(pending) = pools.pending.take() else {
            reject_full(&mut stream);
            continue;
        };
        let (writer, registry, sink, pools) = (
            writer.clone(),
            registry.clone(),
            Arc::clone(attach_sink),
            pools.clone(),
        );
        std::thread::spawn(move || {
            handle_attach_connection(stream, run_id, &writer, &registry, &sink, pending, &pools);
        });
    }
}

fn reject_connection(
    stream: &mut crate::attach_endpoint::Stream,
    class: RejectClass,
    reason: &str,
) {
    use crate::attach_proto::{Frame, write_frame};
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_millis(200)));
    let refusal = Frame::Rejected {
        class,
        reason: reason.to_owned(),
    };
    let _ = write_frame(stream, &refusal);
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// Refuse a connection whose claim or takeover the input writer turned down.
fn reject_request(
    stream: &mut crate::attach_endpoint::Stream,
    error: &crate::pty_input::RequestError,
) {
    reject_connection(stream, request_reject_class(error), &error.to_string());
}

/// A refused claim or takeover's class: every control refusal (a holder, a
/// stale handle, an exhausted epoch) is a control conflict; a writer that has
/// stopped is a runtime failure.
fn request_reject_class(error: &crate::pty_input::RequestError) -> RejectClass {
    use crate::pty_input::RequestError;
    match error {
        RequestError::Control(_) => RejectClass::Control,
        RequestError::WriterGone => RejectClass::Runtime,
    }
}

/// Refuse a resume the input writer turned down, saying why in the words of
/// the resume rule.
fn reject_resume(
    stream: &mut crate::attach_endpoint::Stream,
    error: &crate::pty_input::RequestError,
) {
    use crate::model::pty_control::ControlError;
    use crate::pty_input::RequestError;
    let why = match error {
        RequestError::Control(ControlError::Stale { .. }) => {
            "control changed while disconnected; attach again".to_owned()
        }
        RequestError::Control(ControlError::Busy { .. }) => {
            "an agent's push holds the terminal".to_owned()
        }
        other => other.to_string(),
    };
    reject_connection(
        stream,
        request_reject_class(error),
        &format!("cannot resume: {why}"),
    );
}

/// What a viewer's connection asked for in its first frame.
#[derive(Clone, Copy)]
enum Ask {
    Attach,
    Takeover,
    /// Regain the control and the output a lost connection had.
    Resume(crate::attach_proto::ResumePoint),
}

/// One attach connection: a hello of any version, or a resume; a claim,
/// takeover or resume through the input writer; then relay input and
/// resizes until detach, disconnect, or retirement. A viewer of the run
/// `run_id` speaking version 2 or later is told where its output starts and
/// gets it stamped with offsets, and from version 3 where it ends
/// ([`run_viewer_sender`]). A watch hello or a watch resume goes to
/// [`handle_watch_connection`] instead, and a push to
/// [`handle_push_connection`].
///
/// A resume decides control and output on this one connection: once the
/// control rule grants it ([`crate::model::pty_control::InputArbiter::resume`]),
/// the answer is either resumed, with the output from the offset asked for
/// and no mode replay, or gone, naming what the ring holds, with the mode
/// replay and the output from the head.
///
/// `pending` is this connection's pending slot, given back once the first
/// frame is read; the connection then holds a slot of the pool its mode
/// belongs to in `pools` until it ends: a watcher's, or else a
/// controller's.
fn handle_attach_connection(
    mut stream: crate::attach_endpoint::Stream,
    run_id: RunId,
    writer: &crate::pty_input::InputWriter,
    registry: &ConnectionRegistry,
    attach_sink: &AttachSink,
    pending: Slot,
    pools: &AttachPools,
) {
    use crate::attach_proto::{
        Frame, FrameError, Mode, ProtocolError, ResumePoint, Version, read_frame, write_frame,
    };
    use crate::model::pty_control::ControllerKind;

    // One overall deadline for the whole hello: a client trickling bytes cannot
    // hold a connection slot open by keeping each individual read short.
    let hello = read_frame(&mut crate::attach_endpoint::DeadlineReader {
        stream: &stream,
        deadline: std::time::Instant::now() + hello_timeout(),
    });
    // The first frame is read: the pending slot is free for the next arrival
    // before this connection takes any slot of its own.
    drop(pending);
    let (version, ask) = match hello {
        Ok(Frame::Hello {
            mode: Mode::Push, ..
        }) => {
            let Some(_slot) = pools.controllers.take() else {
                return reject_full(&mut stream);
            };
            let _ = stream.set_read_timeout(None);
            return handle_push_connection(stream, writer, registry);
        }
        Ok(Frame::Hello {
            version,
            mode: Mode::Watch,
        }) => {
            let Some(_slot) = pools.watchers.take() else {
                return reject_full(&mut stream);
            };
            let _ = stream.set_read_timeout(None);
            let holder = writer.next_holder();
            return handle_watch_connection(
                stream,
                run_id,
                version,
                None,
                holder,
                registry,
                attach_sink,
            );
        }
        // A watcher's resume: a watcher's slot, and never the input writer,
        // whose control rule its point has no epoch to reach. Resuming is
        // part of version 2; a resume names a later version it speaks.
        Ok(Frame::WatchResume { point, version }) => {
            let Some(_slot) = pools.watchers.take() else {
                return reject_full(&mut stream);
            };
            let _ = stream.set_read_timeout(None);
            if point.run_id != run_id {
                return reject_connection(
                    &mut stream,
                    RejectClass::Control,
                    "cannot resume: the run it was attached to is not running",
                );
            }
            let holder = writer.next_holder();
            return handle_watch_connection(
                stream,
                run_id,
                version,
                Some(point.offset),
                holder,
                registry,
                attach_sink,
            );
        }
        Ok(Frame::Hello {
            version,
            mode: Mode::Attach,
        }) => (version, Ask::Attach),
        Ok(Frame::Hello {
            version,
            mode: Mode::Takeover,
        }) => (version, Ask::Takeover),
        // Resuming is part of version 2; a resume names a later version it
        // speaks.
        Ok(Frame::Resume { point, version }) => (version, Ask::Resume(point)),
        Err(FrameError::Malformed(e @ ProtocolError::UnsupportedHello)) => {
            return reject_connection(&mut stream, RejectClass::Protocol, &e.to_string());
        }
        _ => {
            return reject_connection(
                &mut stream,
                RejectClass::Protocol,
                "attach requires a protocol hello",
            );
        }
    };
    let Some(_slot) = pools.controllers.take() else {
        return reject_full(&mut stream);
    };
    let _ = stream.set_read_timeout(None);
    if let Ask::Resume(point) = ask {
        if point.run_id != run_id {
            return reject_connection(
                &mut stream,
                RejectClass::Control,
                "cannot resume: the run it was attached to is not running",
            );
        }
    }

    let (Ok(conn_stream), Ok(control), Ok(shutdown)) =
        (stream.try_clone(), stream.try_clone(), stream.try_clone())
    else {
        return;
    };
    let conn: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(conn_stream)));
    let holder = writer.next_holder();
    // Register before asking for control, so a takeover that lands immediately
    // after the grant can still find and retire this connection.
    let registered = registry.insert(
        holder,
        Registered {
            control,
            retirement: Retirement::Viewer {
                conn: Arc::clone(&conn),
            },
        },
    );
    if !registered {
        return reject_connection(&mut stream, RejectClass::Control, "session ended");
    }
    // A resume also learns how much input the epoch it resumes wrote: final
    // now, since the grant ended that epoch's writes.
    let granted = match ask {
        Ask::Attach => writer.claim(holder, ControllerKind::Human).map(|h| (h, 0)),
        Ask::Takeover => writer.takeover(holder).map(|t| (t.handle, 0)),
        Ask::Resume(point) => writer
            .resume(holder, point.epoch)
            .map(|t| (t.handle, t.written)),
    };
    let (handle, input_written) = match granted {
        Ok(granted) => granted,
        Err(e) => {
            registry.remove(holder);
            if matches!(ask, Ask::Resume(_)) {
                return reject_resume(&mut stream, &e);
            }
            return reject_request(&mut stream, &e);
        }
    };

    // The install and the reply happen under the connection's lock, so
    // nothing is written between them: a retirement decided after the install
    // sends its `MSG_RETIRED` after the reply. The sender starts only after
    // both, so no output comes ahead of the reply either.
    let disconnect = Box::new(move || {
        let _ = shutdown.shutdown(std::net::Shutdown::Both);
    });
    let mut reply_to = lock(&conn);
    // Refused if this connection was retired in the meantime.
    let resume = match ask {
        Ask::Resume(point) => Some(point.offset),
        Ask::Attach | Ask::Takeover => None,
    };
    let (placement, viewer) = install_viewer(
        registry,
        attach_sink,
        holder,
        Seat::Controller,
        resume,
        disconnect,
    );
    let point = ResumePoint {
        run_id,
        epoch: handle.epoch(),
        offset: placement.from,
    };
    // From version 4 a resume is told how much of its lost connection's
    // input was written.
    let input_written = version.reports_input().then_some(input_written);
    let reply = match (ask, placement.gone, version) {
        (Ask::Resume(_), None, _) => Frame::Resumed {
            point,
            input_written,
        },
        (Ask::Resume(_), Some(span), _) => Frame::Gone {
            point,
            oldest: span.oldest,
            input_written,
        },
        (Ask::Attach | Ask::Takeover, _, Version::V1) => Frame::Accepted(handle.epoch()),
        // Version 3's and 4's answers are version 2's.
        (Ask::Attach | Ask::Takeover, _, Version::V2 | Version::V3 | Version::V4) => {
            Frame::AcceptedV2(point)
        }
    };
    let accepted = write_frame(&mut *reply_to, &reply);
    drop(reply_to);
    let installed = viewer.map(|viewer| {
        let installed = (Arc::clone(&viewer.ring), Arc::clone(&viewer.cursor));
        if accepted.is_ok() {
            let conn = Arc::clone(&conn);
            // Detached: exits when its cursor or its connection closes.
            std::thread::spawn(move || run_viewer_sender(viewer, version, &conn));
        }
        installed
    });
    let mut detached = false;
    if accepted.is_ok() {
        loop {
            match read_frame(&mut stream) {
                Ok(Frame::Data(payload)) => {
                    // A full input queue must not hide a client that has left.
                    let queued = writer.write_nowait_unless(&handle, payload, || {
                        crate::attach_endpoint::peer_hung_up(&stream)
                    });
                    if !queued {
                        break;
                    }
                }
                Ok(Frame::Resize(size)) => writer.resize(&handle, size),
                Ok(Frame::Repaint) => start_repaint(writer, attach_sink, &handle),
                Ok(Frame::Detach) => {
                    detached = true;
                    break;
                }
                Err(FrameError::Io(_)) => break,
                // Other frames, unknown ones, and malformed ones such as a
                // resize with a zero dimension, are ignored.
                Ok(_) | Err(FrameError::Malformed(_) | FrameError::Unknown(_)) => {}
            }
        }
    }

    let _ = stream.shutdown(std::net::Shutdown::Both);
    if detached {
        // What the client typed before its detach is written first (#111),
        // within a bound, so a child not reading cannot keep it in control.
        writer.detach(handle, DETACH_WRITE_GRACE);
    } else {
        // A disconnect, retirement, or a protocol violation such as an
        // oversized frame: release ahead of queued input, and cancel what
        // this client still has queued.
        writer.disconnect(handle);
    }
    registry.remove(holder);
    lock(attach_sink).forget(holder);
    if let Some((ring, cursor)) = installed {
        ring.close(&cursor);
    }
}

/// [`crate::attach_proto::HELLO_TIMEOUT`]. Debug builds accept
/// `TENDR_TEST_HELLO_TIMEOUT_MS` so tests can hold hello-less connections
/// pending however slow the machine.
fn hello_timeout() -> std::time::Duration {
    crate::test_timer::or_env(
        "TENDR_TEST_HELLO_TIMEOUT_MS",
        crate::attach_proto::HELLO_TIMEOUT,
    )
}

/// How long a detaching controller's queued keystrokes may take to be
/// written before the rest is revoked and control released.
const DETACH_WRITE_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// One read-only viewer of the run `run_id`, registered as `holder`: told
/// where its output starts, then sent that output (stamped from version 2,
/// and its end reported from version 3) until it detaches, disconnects,
/// falls a ring behind, or the run ends.
///
/// A fresh watcher is told [`crate::attach_proto::Frame::Watching`] and
/// starts at the head with the mode replay. One resuming from the offset
/// `resume` is answered as a resuming controller is, at
/// [`ControllerEpoch::ZERO`](crate::model::pty_control::ControllerEpoch::ZERO),
/// which names no control: resumed, with the output from that offset and
/// no mode replay, or gone, naming what the ring holds, with the mode
/// replay and the output from the head.
///
/// It never reaches the input writer: it asks for no control, so no
/// control event records it and no takeover retires it, and its input,
/// resizes and repaints are read and dropped.
fn handle_watch_connection(
    mut stream: crate::attach_endpoint::Stream,
    run_id: RunId,
    version: crate::attach_proto::Version,
    resume: Option<u64>,
    holder: crate::model::pty_control::HolderId,
    registry: &ConnectionRegistry,
    attach_sink: &AttachSink,
) {
    use crate::attach_proto::{
        Frame, FrameError, ResumePoint, WatchPoint, read_frame, write_frame,
    };
    use crate::model::pty_control::ControllerEpoch;

    let (Ok(conn_stream), Ok(control), Ok(shutdown)) =
        (stream.try_clone(), stream.try_clone(), stream.try_clone())
    else {
        return;
    };
    let registered = registry.insert(
        holder,
        Registered {
            control,
            retirement: Retirement::Watcher,
        },
    );
    if !registered {
        return reject_connection(&mut stream, RejectClass::Control, "session ended");
    }
    let conn: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(conn_stream)));
    let disconnect = Box::new(move || {
        let _ = shutdown.shutdown(std::net::Shutdown::Both);
    });
    let (placement, viewer) = install_viewer(
        registry,
        attach_sink,
        holder,
        Seat::Watcher,
        resume,
        disconnect,
    );
    let point = ResumePoint {
        run_id,
        epoch: ControllerEpoch::ZERO,
        offset: placement.from,
    };
    let reply = match (resume, placement.gone) {
        (None, _) => Frame::Watching(WatchPoint {
            run_id,
            offset: placement.from,
        }),
        // A watcher sends no input, so its answer reports none.
        (Some(_), None) => Frame::Resumed {
            point,
            input_written: None,
        },
        (Some(_), Some(span)) => Frame::Gone {
            point,
            oldest: span.oldest,
            input_written: None,
        },
    };
    // Its sender starts only after the reply, so no output comes ahead of it.
    let accepted = write_frame(&mut *lock(&conn), &reply);
    let installed = viewer.map(|viewer| {
        let installed = (Arc::clone(&viewer.ring), Arc::clone(&viewer.cursor));
        if accepted.is_ok() {
            // Detached: exits when its cursor or its connection closes.
            std::thread::spawn(move || run_viewer_sender(viewer, version, &conn));
        }
        installed
    });
    if accepted.is_ok() {
        // Only the end matters; every other frame is dropped unread.
        while !matches!(
            read_frame(&mut stream),
            Ok(Frame::Detach) | Err(FrameError::Io(_))
        ) {}
    }

    let _ = stream.shutdown(std::net::Shutdown::Both);
    registry.remove(holder);
    lock(attach_sink).forget(holder);
    if let Some((ring, cursor)) = installed {
        ring.close(&cursor);
    }
}

/// Shrink the PTY by one row for `handle`'s repaint, if it applies, and restore
/// it from another thread once the child's output goes quiet, so this
/// connection's input is not held up meanwhile.
fn start_repaint(
    writer: &crate::pty_input::InputWriter,
    sink: &AttachSink,
    handle: &crate::model::pty_control::ControllerHandle,
) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static CORRELATION: AtomicU32 = AtomicU32::new(1);
    let correlation = std::num::NonZeroU32::new(CORRELATION.fetch_add(1, Ordering::Relaxed))
        .unwrap_or(std::num::NonZeroU32::MIN);
    if !writer.repaint_shrink(handle, correlation) {
        return;
    }
    let (writer, sink) = (writer.clone(), Arc::clone(sink));
    std::thread::spawn(move || {
        wait_for_quiet_output(&sink, REPAINT_QUIET, REPAINT_MAX);
        writer.repaint_restore(correlation);
    });
}

/// Wait until the child has written nothing for `quiet`, counted from now at
/// the earliest, or until `max` has passed.
fn wait_for_quiet_output(sink: &AttachSink, quiet: std::time::Duration, max: std::time::Duration) {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    loop {
        let now = Instant::now();
        let deadline = quiet_output_deadline(start, lock(sink).last_output, quiet, max);
        if now >= deadline {
            return;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(10)));
    }
}

/// When a wait for quiet output that began at `start` ends, given the last
/// output so far: `quiet` after that output (output from before `start`
/// counts as at `start`), but never later than `max` after `start`.
fn quiet_output_deadline(
    start: std::time::Instant,
    last_output: Option<std::time::Instant>,
    quiet: std::time::Duration,
    max: std::time::Duration,
) -> std::time::Instant {
    let last = last_output.map_or(start, |t| t.max(start));
    (last + quiet).min(start + max)
}

/// Serializes the sidecar's `meta.json` writes: the patches the effects thread
/// makes ([`RunEffects`]: control changes and recording stops) and the ready
/// check's, and the lifecycle guard's writes, which fold in the live owner,
/// the recording state and the ready outcome they read under this lock.
static META_WRITE: Mutex<()> = Mutex::new(());

/// Best-effort: patch the session's `meta.json` through a typed `Meta`
/// round-trip (read → `patch` → write); the caller holds [`META_WRITE`]. Keeps meta.json
/// a valid typed `Meta` — consistent with how the sidecar serializes meta
/// everywhere else — instead of hand-patching an untyped JSON value.
/// Persistence is best-effort tmp+rename (no fsync): the durable lifecycle
/// writes go through `write_meta_atomic` elsewhere.
fn patch_meta_file(session_dir: &Path, patch: impl FnOnce(&mut Meta)) {
    let meta_path = session_dir.join("meta.json");
    let Ok(content) = std::fs::read_to_string(&meta_path) else {
        return;
    };
    let Ok(mut meta) = serde_json::from_str::<Meta>(&content) else {
        return;
    };
    patch(&mut meta);
    let Ok(json) = serde_json::to_string_pretty(&meta) else {
        return;
    };
    let tmp = session_dir.join("meta.json.tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, &meta_path);
    }
}

/// A PTY run's recording: the recorder and where its segments live.
struct PtyRecordingRun {
    thread: RecorderThread,
    /// Relative to the session directory.
    dir: String,
    input_recorded: bool,
}

impl PtyRecordingRun {
    fn meta(&self, state: RecordingState) -> PtyRecording {
        PtyRecording {
            dir: self.dir.clone(),
            input_recorded: self.input_recorded,
            state,
            deleted_at: None,
        }
    }
}

/// Start recording a PTY run as its launch spec asks: output and applied
/// geometry, and input too with `RecordingPolicy::OutputAndInput`; `None`
/// for `RecordingPolicy::Off`. The child starts at the platform's initial
/// PTY size, under its `TERM` ([`pty_term`]; recorded empty if it comes from
/// `--pass-env` or is not recordable). A stop is queued on the run's effects
/// channel, which appends it as a `recording.stopped` event and writes it to
/// `meta.json`; the recorder never touches the session paths itself.
fn start_pty_recording(
    session_dir: &Path,
    run_id: RunId,
    launch_spec: &LaunchSpec,
    limits: crate::recorder::RecorderLimits,
    effects: std::sync::mpsc::Sender<RunEffect>,
) -> Option<PtyRecordingRun> {
    use crate::model::spec::RecordingPolicy;
    use crate::recording::{Geometry, SegmentHeader, Sequence, TermName};

    let input_recorded = match launch_spec.recording {
        RecordingPolicy::Off => return None,
        RecordingPolicy::Output => false,
        RecordingPolicy::OutputAndInput => true,
    };
    let dir = format!("recording/{run_id}");
    let passed_term = launch_spec.pass_env.contains("TERM")
        && !launch_spec.env.contains_key("TERM")
        && !launch_spec.unset_env.contains("TERM");
    let term = if passed_term {
        TermName::new("").expect("an empty TERM is recordable")
    } else {
        TermName::new(pty_term(launch_spec))
            .unwrap_or_else(|_| TermName::new("").expect("an empty TERM is recordable"))
    };
    let origin_unix_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    let header = SegmentHeader {
        run_id,
        segment_index: 0,
        first_sequence: Sequence::FIRST,
        origin_unix_ns,
        geometry: Geometry::new(
            crate::platform::INITIAL_PTY_ROWS,
            crate::platform::INITIAL_PTY_COLS,
        )
        .expect("the initial PTY size is nonzero"),
        input_recorded,
        term,
    };

    let store = run_store(session_dir.join(&dir));
    // Runs at the stop, with the recorder locked: only queue it.
    let thread = RecorderThread::start(header, store, limits, move |stopped| {
        let _ = effects.send(RunEffect::RecordingStopped(stopped));
    });
    Some(PtyRecordingRun {
        thread,
        dir,
        input_recorded,
    })
}

/// The segment store of a run's recording: the run's directory. A debug
/// build wraps it so a test can hold the recording's close open
/// (`TENDR_TEST_RECORDING_SYNC_GATE`, see `test_store`).
#[cfg(debug_assertions)]
fn run_store(dir: PathBuf) -> test_store::GatedStore<crate::recorder::DirectoryStore> {
    test_store::GatedStore(crate::recorder::DirectoryStore::new(dir))
}

#[cfg(not(debug_assertions))]
fn run_store(dir: PathBuf) -> crate::recorder::DirectoryStore {
    crate::recorder::DirectoryStore::new(dir)
}

/// Recording limits. Debug builds accept `TENDR_TEST_RECORDING_MAX_BYTES` so
/// tests can reach the size limit, and `TENDR_TEST_RECORDING_CLOSE_TIMEOUT_MS`
/// so tests that hold the close open are not stalled out of it by a loaded
/// machine.
fn recorder_limits() -> crate::recorder::RecorderLimits {
    let mut limits = crate::recorder::RecorderLimits::default();
    if cfg!(debug_assertions) {
        if let Some(max) = std::env::var("TENDR_TEST_RECORDING_MAX_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            limits.max_bytes = max;
        }
    }
    limits.close_timeout = crate::test_timer::or_env(
        "TENDR_TEST_RECORDING_CLOSE_TIMEOUT_MS",
        limits.close_timeout,
    );
    limits
}

/// The recorder's stop reason as metadata and events carry it.
fn stop_reason(reason: StopReason) -> RecordingStopReason {
    match reason {
        StopReason::SizeLimit => RecordingStopReason::SizeLimit,
        StopReason::WriteFailed(kind) => RecordingStopReason::WriteFailed {
            error: format!("{kind:?}"),
        },
        StopReason::BacklogFull => RecordingStopReason::BacklogFull,
        StopReason::Stalled => RecordingStopReason::Stalled,
    }
}

fn stopped_state(
    stopped: crate::recorder::Stopped,
    last_synced: Option<crate::recording::Sequence>,
) -> RecordingState {
    RecordingState::Stopped {
        last_recorded_sequence: stopped.last_recorded.map(crate::recording::Sequence::get),
        last_synced_sequence: last_synced.map(crate::recording::Sequence::get),
        reason: stop_reason(stopped.reason),
    }
}

/// The run warning for a recording that stopped early.
fn recording_stop_warning(stopped: crate::recorder::Stopped) -> String {
    let at = stopped.last_recorded.map_or_else(
        || "before its first record".to_owned(),
        |s| format!("at sequence {}", s.get()),
    );
    let cause = match stopped.reason {
        StopReason::WriteFailed(kind) => format!("write_failed: {kind:?}"),
        reason => reason.as_str().to_owned(),
    };
    format!("recording stopped {at} ({cause}); later output was not recorded")
}

/// The recording's final state, and a run warning if it stopped early.
fn finished_recording(summary: RecorderSummary) -> (RecordingState, Option<String>) {
    let Some(stopped) = summary.stopped else {
        return (
            RecordingState::Complete {
                last_recorded_sequence: summary.last_recorded.map(crate::recording::Sequence::get),
                last_synced_sequence: summary.last_synced.map(crate::recording::Sequence::get),
            },
            None,
        );
    };
    (
        stopped_state(stopped, summary.last_synced),
        Some(recording_stop_warning(stopped)),
    )
}

// Every test here exercises the Unix-only PTY control path.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::model::ids::{EpochTimestamp, Generation, ProcessIdentity, RunId, SessionName};
    use crate::model::pty::PtyControl;
    use crate::model::spec::LaunchSpec;
    use crate::recorder::RecorderLimits;
    use std::num::NonZeroU32;

    /// A refused claim or takeover goes out with the class the client maps to
    /// an exit code: any holder or stale handle is a control conflict.
    #[test]
    fn a_refused_request_is_classed_by_why() {
        use crate::model::pty_control::{
            ControlError, ControllerEpoch, ControllerKind, HolderId, StaleReason,
        };
        use crate::pty_input::RequestError;

        let busy = ControlError::Busy {
            holder: HolderId::new(1),
            kind: ControllerKind::Agent,
            epoch: ControllerEpoch::new(3),
        };
        let stale = ControlError::Stale {
            reason: StaleReason::EpochMismatch,
        };
        for control in [busy, stale, ControlError::EpochExhausted] {
            assert_eq!(
                request_reject_class(&RequestError::Control(control)),
                RejectClass::Control,
                "{control:?}"
            );
        }
        assert_eq!(
            request_reject_class(&RequestError::WriterGone),
            RejectClass::Runtime
        );
    }

    #[test]
    fn a_repaint_waits_for_quiet_output_but_not_past_its_bound() {
        use std::time::{Duration, Instant};
        let quiet = Duration::from_millis(100);
        let max = Duration::from_millis(300);
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);

        // Nothing written: done once `quiet` has passed.
        assert_eq!(quiet_output_deadline(start, None, quiet, max), at(100));
        // Output from before the wait counts as at its start.
        let before = start.checked_sub(Duration::from_millis(50));
        if let Some(before) = before {
            assert_eq!(
                quiet_output_deadline(start, Some(before), quiet, max),
                at(100)
            );
        }
        // Output at t: not done before t + quiet.
        for (t, done) in [(40, 140), (199, 299)] {
            assert_eq!(
                quiet_output_deadline(start, Some(at(t)), quiet, max),
                at(done),
                "output at {t} ms"
            );
        }
        // Output that keeps arriving: never past start + max.
        for t in [200, 250, 299, 300, 1_000] {
            assert_eq!(
                quiet_output_deadline(start, Some(at(t)), quiet, max),
                at(300),
                "output at {t} ms"
            );
        }
    }

    /// The loop around the policy returns once it says so: with nothing
    /// written, after `quiet` at the earliest.
    #[test]
    fn a_repaint_wait_with_no_output_returns_after_quiet() {
        use std::time::{Duration, Instant};
        let quiet = Duration::from_millis(20);
        let sink: AttachSink = Arc::default();
        let start = Instant::now();
        // `max` long enough that only quiet can end the wait; a lower bound.
        wait_for_quiet_output(&sink, quiet, Duration::from_secs(3600));
        assert!(start.elapsed() >= quiet);
    }

    #[test]
    fn takeover_retirement_refuses_the_old_viewer_before_the_hook_returns() {
        use crate::model::pty_control::{ControllerEpoch, ControllerKind, HolderId};
        use crate::pty_input::ControlHooks;
        use std::os::unix::net::UnixStream;

        let dir = tempfile::tempdir().unwrap();
        let registry = ConnectionRegistry::default();
        let sink: AttachSink = Arc::default();
        let (old_conn, _peer) = UnixStream::pair().unwrap();
        let old = HolderId::new(1);
        assert!(registry.insert(
            old,
            Registered {
                retirement: Retirement::Viewer {
                    conn: Arc::new(Mutex::new(Box::new(old_conn.try_clone().unwrap()))),
                },
                control: old_conn,
            },
        ));
        let (mut hooks, _control, _teardown) = hooks_for(dir.path());
        hooks.registry = registry.clone();
        hooks.attach_sink = Arc::clone(&sink);

        hooks.retire(old, ControllerKind::Human, ControllerEpoch::new(2));

        // No waiting: the old connection may try to install at any instant after
        // the takeover is decided, including before any notification thread runs.
        let (_, installed) = install_viewer(
            &registry,
            &sink,
            old,
            Seat::Controller,
            None,
            Box::new(|| {}),
        );
        assert!(
            installed.is_none(),
            "a retired connection installed its viewer"
        );
        assert!(lock(&sink).viewer.is_none());
    }

    /// The run's end closes admission before the terminal record is written,
    /// and leaves the connections already made until the viewers are ended:
    /// a client that resolved the endpoint a moment before it went cannot
    /// join in between.
    #[test]
    fn closed_admission_refuses_new_connections_and_keeps_live_ones() {
        use crate::model::pty_control::HolderId;
        use std::io::Read;
        use std::os::unix::net::UnixStream;

        let registry = ConnectionRegistry::default();
        let connection = |id| {
            let (conn, peer) = UnixStream::pair().unwrap();
            let entry = Registered {
                retirement: Retirement::Viewer {
                    conn: Arc::new(Mutex::new(Box::new(conn.try_clone().unwrap()))),
                },
                control: conn,
            };
            (HolderId::new(id), entry, peer)
        };
        let (first, entry, mut first_peer) = connection(1);
        assert!(registry.insert(first, entry));

        registry.close_admission();
        let (late, entry, _late_peer) = connection(2);
        assert!(
            !registry.insert(late, entry),
            "admitted after admission closed"
        );

        first_peer
            .set_read_timeout(Some(std::time::Duration::from_millis(100)))
            .unwrap();
        let mut byte = [0u8; 1];
        let live = first_peer.read(&mut byte).unwrap_err();
        assert!(
            matches!(
                live.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
            "the live connection was shut down: {live:?}"
        );
        registry.close();
        assert_eq!(
            first_peer.read(&mut byte).unwrap(),
            0,
            "ended with the viewers"
        );
    }

    mod resume_placement {
        use super::*;
        use proptest::prelude::*;

        /// Append output as capture does: modes tracked, under the tee's lock.
        fn capture(sink: &AttachSink, bytes: &[u8]) {
            let mut tee = lock(sink);
            tee.modes.feed(bytes);
            tee.ring.append(bytes);
        }

        /// Read `len` bytes from a viewer's cursor, checking each read starts
        /// where the last ended, from `from`.
        fn read_viewer(start: &ViewerStart, from: u64, len: usize) -> Vec<u8> {
            let mut out = Vec::new();
            while out.len() < len {
                match start.ring.next(&start.cursor, 7) {
                    output_ring::Next::Bytes { offset, bytes } => {
                        assert_eq!(offset, from + out.len() as u64);
                        out.extend(bytes);
                    }
                    other => panic!("{other:?}"),
                }
            }
            out
        }

        proptest! {
            /// A viewer resuming from any offset the ring holds gets exactly
            /// the output from there, so what it had before plus what it gets
            /// now is the whole output, with no mode replay. From any other
            /// offset its output is gone: it is told the ring's exact span,
            /// and gets the mode replay, then the output from the head. The
            /// output after the replayed mode is printable text, so it turns
            /// no other mode on.
            #[test]
            fn a_resumed_viewer_continues_exactly_where_it_stopped(
                capacity in 1usize..96,
                chunks in proptest::collection::vec(proptest::collection::vec(0x20u8..0x7f, 0..24), 0..12),
                later in proptest::collection::vec(0x20u8..0x7f, 0..24),
                at in 0u64..400,
            ) {
                use crate::model::pty_control::HolderId;
                use std::os::unix::net::UnixStream;

                let sink: AttachSink = Arc::new(Mutex::new(AttachTee {
                    ring: Arc::new(OutputRing::with_capacity(capacity)),
                    ..AttachTee::default()
                }));
                let registry = ConnectionRegistry::default();
                let register = |holder| {
                    let (conn, _peer) = UnixStream::pair().unwrap();
                    let revoked = Arc::new(AtomicBool::new(false));
                    let registered = registry.insert(
                        holder,
                        Registered { control: conn, retirement: Retirement::Push { revoked } },
                    );
                    assert!(registered);
                };
                // Bracketed paste on, then the first viewer, whose cursor
                // makes the ring keep output.
                capture(&sink, b"\x1b[?2004h");
                register(HolderId::new(1));
                install_viewer(&registry, &sink, HolderId::new(1), Seat::Controller, None, Box::new(|| {}));
                for chunk in &chunks {
                    capture(&sink, chunk);
                }
                let mut recording = b"\x1b[?2004h".to_vec();
                recording.extend(chunks.concat());
                let head = recording.len() as u64;
                let oldest = head - (recording.len() - 8).min(capacity) as u64;

                register(HolderId::new(2));
                let (placement, start) =
                    install_viewer(&registry, &sink, HolderId::new(2), Seat::Controller, Some(at), Box::new(|| {}));
                let start = start.expect("a registered viewer is installed");
                // Live output joins on, as much as the ring keeps behind the
                // new cursor.
                let room = capacity - (head - placement.from) as usize;
                let later = &later[..later.len().min(room)];
                capture(&sink, later);
                recording.extend_from_slice(later);
                let rest = recording.len() - placement.from as usize;
                let suffix = read_viewer(&start, placement.from, rest);
                if (oldest..=head).contains(&at) {
                    prop_assert_eq!(placement, Placement { from: at, gone: None });
                    prop_assert!(start.replay.is_empty(), "a resume replays no modes");
                    let resumed = [&recording[..at as usize], &suffix[..]].concat();
                    prop_assert_eq!(resumed, recording);
                } else {
                    prop_assert_eq!(
                        placement,
                        Placement { from: head, gone: Some(output_ring::Span { oldest, head }) }
                    );
                    prop_assert_eq!(&start.replay, b"\x1b[?2004h");
                    prop_assert_eq!(&suffix[..], &recording[head as usize..]);
                }
            }
        }
    }

    /// A client whose output is stalled cannot be sent `MSG_RETIRED`; it
    /// learns of the takeover from the event log when it sees the end of its
    /// connection. So the end must not come before the takeover is recorded.
    #[test]
    fn a_stalled_client_is_cut_off_only_once_the_takeover_is_recorded() {
        retire_behind_a_busy_writer(false);
    }

    /// An output write in flight at the takeover may end part-way through a
    /// frame, so a `MSG_RETIRED` written after it may be unreadable: that
    /// client too is cut off only once the takeover is recorded.
    #[test]
    fn a_client_told_after_a_busy_write_is_cut_off_only_once_recorded() {
        retire_behind_a_busy_writer(true);
    }

    /// Retire a viewer whose output sender holds the framed writer, while the
    /// state root stalls the takeover's record. With `busy`, the writer is
    /// freed once a retirement attempt has found it held; otherwise it is
    /// held throughout. The connection must stay open until the record is
    /// made, and end once it is.
    ///
    /// The record wait outlasts [`crate::test_support::HANG`], so only the
    /// record can end the connection within the test; with `busy` the lock
    /// attempts never run out, so only the freed writer ends them.
    fn retire_behind_a_busy_writer(busy: bool) {
        use crate::model::pty_control::{ControllerEpoch, ControllerKind, HolderId};
        use crate::pty_input::{ControlHooks, Trigger};
        use crate::test_support::HANG;
        use std::io::Read;
        use std::os::unix::net::UnixStream;

        let dir = tempfile::tempdir().unwrap();
        let meta = write_pty_meta(dir.path());
        let (old_conn, mut client) = UnixStream::pair().unwrap();
        let conn: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(old_conn.try_clone().unwrap())));
        let held = Arc::clone(&conn);
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (holding, writer_busy) = std::sync::mpsc::channel::<()>();
        let sender = std::thread::spawn(move || {
            let _held = lock(&held);
            let _ = holding.send(());
            let _ = released.recv();
        });
        writer_busy.recv().unwrap();
        let (mut hooks, _control, teardown) = hooks_for(dir.path());
        let (contended, found_busy) = std::sync::mpsc::channel();
        hooks.retire_waits = RetireWaits {
            lock_attempts: if busy { u32::MAX } else { 20 },
            record_grace: std::time::Duration::from_secs(3600),
            contended: Some(contended),
        };
        let old = HolderId::new(1);
        assert!(hooks.registry.insert(
            old,
            Registered {
                retirement: Retirement::Viewer { conn },
                control: old_conn,
            },
        ));
        // The takeover's record cannot complete while the state root stalls.
        stall_meta_json(dir.path());

        hooks.human_control(Trigger::Takeover, ControllerEpoch::new(2));
        hooks.retire(old, ControllerKind::Human, ControllerEpoch::new(2));
        let mut buf = [0u8; 64];
        let mut told = 0;
        let mut early = None;
        if busy {
            // An attempt found the writer held: free it, and MSG_RETIRED
            // follows.
            found_busy
                .recv_timeout(HANG)
                .expect("the retirement tried the writer");
            let _ = release.send(());
            client.set_read_timeout(Some(HANG)).unwrap();
            match client.read(&mut buf) {
                Ok(0) => early = Some("end of stream".to_owned()),
                Ok(n) => told += n,
                Err(e) => early = Some(e.to_string()),
            }
        }

        // Waits out a premature end of the connection; under load it may
        // come too late to be seen, never too early.
        std::thread::sleep(std::time::Duration::from_millis(600));
        client.set_nonblocking(true).unwrap();
        while early.is_none() {
            match client.read(&mut buf) {
                Ok(0) => early = Some("end of stream".to_owned()),
                Ok(n) => told += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => early = Some(e.to_string()),
            }
        }

        // Unstall before asserting anything: the stalled record holds the
        // process-wide meta lock, which would hang every later test.
        unstall_meta_json(dir.path(), &meta);
        client.set_nonblocking(false).unwrap();
        // EINVAL on macOS once the peer has shut the socket down; a read then
        // returns end of stream at once, so it cannot hang.
        let _ = client.set_read_timeout(Some(HANG));
        let end = client.read(&mut buf);
        let _ = release.send(());
        sender.join().unwrap();
        teardown.record_effects();

        assert_eq!(
            early, None,
            "the connection ended before the takeover was recorded"
        );
        assert_eq!(
            told > 0,
            busy,
            "MSG_RETIRED is sent once the writer is free"
        );
        assert!(
            matches!(end, Ok(0)),
            "the connection did not end once the takeover was recorded: {end:?}"
        );
    }

    /// Control hooks for a session at `dir`, the owner they publish, and the
    /// teardown that ends them.
    fn hooks_for(dir: &Path) -> (SidecarControlHooks, Arc<Mutex<PtyControl>>, PtyTeardown) {
        let control = Arc::new(Mutex::new(PtyControl::AgentControl));
        let effects = RunEffects::spawn(
            dir.to_path_buf(),
            LifecycleEvents::new(
                dir,
                &Namespace::new("default").unwrap(),
                &SessionName::new("effects").unwrap(),
                RunId::new(),
                Generation::first(),
            ),
            Arc::clone(&control),
        );
        let registry = ConnectionRegistry::default();
        let sink: AttachSink = Arc::default();
        let hooks = SidecarControlHooks {
            effects: effects.sender(),
            registry: registry.clone(),
            attach_sink: Arc::clone(&sink),
            retire_waits: RetireWaits::default(),
        };
        let teardown = PtyTeardown {
            registry,
            effects,
            sink,
        };
        (hooks, control, teardown)
    }

    /// Make `dir/meta.json` a FIFO: reading it blocks until a writer opens it,
    /// standing in for a stalled state root.
    fn stall_meta_json(dir: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let path = dir.join("meta.json");
        let _ = std::fs::remove_file(&path);
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c` is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    }

    /// Feed the stalled `meta.json` FIFO one valid meta, unblocking its reader.
    fn unstall_meta_json(dir: &Path, meta: &Meta) {
        let mut fifo = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("meta.json"))
            .unwrap();
        fifo.write_all(serde_json::to_string_pretty(meta).unwrap().as_bytes())
            .unwrap();
    }

    /// A takeover is acknowledged as soon as the owner is updated in memory: the
    /// control hooks, which run on the input writer thread, must not wait for
    /// the event log or `meta.json` (PR #68 review, finding 3).
    #[test]
    fn control_hooks_do_not_wait_for_a_stalled_meta_json() {
        use crate::pty_input::ControlHooks;

        let dir = tempfile::tempdir().unwrap();
        let meta = write_pty_meta(dir.path());
        stall_meta_json(dir.path());
        let (mut hooks, control, teardown) = hooks_for(dir.path());

        let (done, returned) = std::sync::mpsc::channel();
        let writer_thread = std::thread::spawn(move || {
            hooks.human_control(
                crate::pty_input::Trigger::Takeover,
                crate::model::pty_control::ControllerEpoch::new(2),
            );
            let _ = done.send(());
            hooks
        });
        // meta.json stays stalled until after this wait, so a hook that
        // waited for it could not return within it: its returning is the
        // proof, however long that takes.
        let prompt = returned.recv_timeout(crate::test_support::HANG).is_ok();
        // Unblock whoever reads meta.json, so neither outcome hangs the test.
        unstall_meta_json(dir.path(), &meta);
        let _hooks = writer_thread.join().unwrap();
        assert!(prompt, "human_control waited for meta.json");

        // The change is still recorded, in order, once the state root recovers.
        teardown.record_effects();
        assert_eq!(*lock(&control), PtyControl::HumanControl);
        let on_disk: Meta =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("meta.json")).unwrap())
                .unwrap();
        assert_eq!(on_disk.pty().unwrap().control, PtyControl::HumanControl);
        assert_eq!(control_facts(dir.path()), ["pty.control_changed"]);
    }

    /// The control and revocation facts in `dir`'s event log, in order.
    fn control_facts(dir: &Path) -> Vec<String> {
        crate::events::read_session_events(dir)
            .unwrap()
            .events
            .iter()
            .map(|e| e.kind.as_str().to_owned())
            .filter(|k| k.starts_with("pty."))
            .collect()
    }

    /// A run's end records every control effect already decided, before the
    /// terminal record, and nothing decided after it (PR #68 review, findings 1
    /// and 3): the session paths may belong to a replacement run by then.
    #[test]
    fn a_run_end_records_queued_control_effects_and_nothing_later() {
        use crate::model::pty_control::ControllerKind;
        use crate::pty_input::ControlHooks;

        let dir = tempfile::tempdir().unwrap();
        write_pty_meta(dir.path());
        let (mut hooks, _control, teardown) = hooks_for(dir.path());

        hooks.human_control(
            crate::pty_input::Trigger::Attach,
            crate::model::pty_control::ControllerEpoch::new(1),
        );
        hooks.input_revoked(ControllerKind::Agent, 1, 2);
        teardown.record_effects();
        // Recorded by the time the teardown returns, without polling.
        assert_eq!(
            control_facts(dir.path()),
            ["pty.control_changed", "pty.input_revoked"]
        );

        hooks.human_released(crate::model::pty_control::ControllerEpoch::new(1));
        hooks.input_revoked(ControllerKind::Human, 0, 1);
        // Waits out a late record; under load it can only miss one.
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(control_facts(dir.path()).len(), 2, "nothing after the end");
        let on_disk: Meta =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("meta.json")).unwrap())
                .unwrap();
        assert_eq!(on_disk.pty().unwrap().control, PtyControl::HumanControl);
    }

    /// A PTY meta.json for run `run_id` whose recording is still `Recording`.
    fn recording_meta(run_id: RunId) -> Meta {
        let mut meta = Meta::new_starting(
            SessionName::new("ptytest").unwrap(),
            run_id,
            Generation::first(),
            LaunchSpec::new(vec!["bash".into()]).unwrap(),
            ProcessIdentity {
                pid: NonZeroU32::new(100).unwrap(),
                start_time_ns: 1000,
            },
            EpochTimestamp::now(),
        );
        meta.set_pty(PtyMeta::new());
        meta.set_pty_recording(PtyRecording {
            dir: format!("recording/{run_id}"),
            input_recorded: false,
            state: RecordingState::Recording,
            deleted_at: None,
        });
        meta
    }

    fn read_meta(dir: &Path) -> Meta {
        serde_json::from_str(&std::fs::read_to_string(dir.join("meta.json")).unwrap()).unwrap()
    }

    fn event_kinds(dir: &Path) -> Vec<String> {
        crate::events::read_session_events(dir)
            .unwrap()
            .events
            .iter()
            .map(|e| e.kind.as_str().to_owned())
            .collect()
    }

    /// A recording's stop report is written before the run's terminal record
    /// or not at all, never after the run has ended (invalid-states review of
    /// PR #68, finding 1). After the end the session paths may belong to a
    /// replacement run, whose meta.json a late report would patch with this
    /// run's stop.
    ///
    /// The recording stops at once (its directory cannot be created) while
    /// meta.json is stalled, so the report cannot finish. The run then ends:
    /// the recording is finished and the attach side torn down. If that
    /// returns while the report is still pending, the replacement's meta is
    /// what the report finds when the state root recovers. So the end must not
    /// return until the report is written.
    #[test]
    fn a_stalled_recording_stop_report_never_lands_after_the_run_ends() {
        let dir = tempfile::tempdir().unwrap();
        let run_a = RunId::new();
        let meta_a = recording_meta(run_a);
        std::fs::write(dir.path().join("recording"), b"not a directory").unwrap();
        stall_meta_json(dir.path());
        let (hooks, _control, teardown) = hooks_for(dir.path());
        let limits = RecorderLimits {
            close_timeout: std::time::Duration::from_millis(50),
            ..RecorderLimits::default()
        };
        let recording = start_pty_recording(
            dir.path(),
            run_a,
            &LaunchSpec::new(vec!["true".into()]).unwrap(),
            limits,
            hooks.effects.clone(),
        )
        .expect("the default spec records");
        let deadline = std::time::Instant::now() + crate::test_support::HANG;
        while recording.thread.recorder().stopped().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "recording never stopped"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // The run ends, as SupervisedRun::finish does before its terminal record.
        let (ended_tx, ended) = std::sync::mpsc::channel();
        let run_end = std::thread::spawn(move || {
            let (state, _warning) = finished_recording(recording.thread.finish());
            teardown.record_effects();
            let _ = ended_tx.send(());
            state
        });

        // The run's end must wait for the report. This waits out an early
        // end (the 50 ms close timeout is far inside it): under load it can
        // only miss one, never report one wrongly.
        assert!(
            ended
                .recv_timeout(std::time::Duration::from_secs(2))
                .is_err(),
            "the run ended while its recording's stop report was still pending"
        );
        // Let the state root recover with this run's own meta; the end completes.
        unstall_meta_json(dir.path(), &meta_a);
        ended
            .recv_timeout(crate::test_support::HANG)
            .expect("the run ends once the state root recovers");
        let final_state = run_end.join().unwrap();
        assert!(matches!(final_state, RecordingState::Stopped { .. }));

        // Recorded before the end returned, so before the terminal record.
        let on_disk = read_meta(dir.path());
        assert_eq!(on_disk.run_id(), run_a);
        assert!(
            matches!(
                on_disk.pty().unwrap().recording.as_ref().unwrap().state,
                RecordingState::Stopped { .. }
            ),
            "the stop is in meta.json before the run's end returns"
        );
        assert!(
            event_kinds(dir.path()).contains(&"recording.stopped".to_owned()),
            "the stop is in the event log before the run's end returns"
        );
        // The replacement run takes over the session paths.
        let meta_b = recording_meta(RunId::new());
        std::fs::write(
            dir.path().join("meta.json"),
            serde_json::to_string_pretty(&meta_b).unwrap(),
        )
        .unwrap();
        let events_at_end = event_kinds(dir.path());

        // Waits out a late report; under load it can only miss one.
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(
            serde_json::to_value(read_meta(dir.path())).unwrap(),
            serde_json::to_value(&meta_b).unwrap(),
            "run A's stop report patched the replacement run's meta.json"
        );
        assert_eq!(
            event_kinds(dir.path()),
            events_at_end,
            "nothing after the end"
        );
    }

    /// Every fact kind is grammatical, so `append_fact` never drops one for
    /// its kind.
    #[test]
    fn every_fact_kind_is_grammatical() {
        for fact in [
            Fact::CallbackFinished,
            Fact::RecordingStopped,
            Fact::ControlChanged,
            Fact::InputRevoked,
            Fact::Ready,
            Fact::ReadyMissed,
        ] {
            assert!(Kind::new(fact.kind()).is_ok(), "{fact:?}");
        }
    }

    /// The typed effects keep the events' v1 data shapes.
    #[test]
    fn run_effects_keep_their_event_data() {
        use crate::model::pty_control::{ControllerEpoch, ControllerKind};
        use crate::pty_input::{ControlHooks, Trigger};

        let dir = tempfile::tempdir().unwrap();
        write_pty_meta(dir.path());
        let (mut hooks, _control, teardown) = hooks_for(dir.path());
        hooks.human_control(Trigger::Takeover, ControllerEpoch::new(3));
        hooks.human_released(ControllerEpoch::new(3));
        hooks.input_revoked(ControllerKind::Agent, 1, 2);
        let _ = hooks
            .effects
            .send(RunEffect::RecordingStopped(crate::recorder::Stopped {
                last_recorded: crate::recording::Sequence::new(4),
                reason: StopReason::WriteFailed(io::ErrorKind::StorageFull),
            }));
        teardown.record_effects();

        let data: Vec<serde_json::Value> = crate::events::read_session_events(dir.path())
            .unwrap()
            .events
            .iter()
            .map(|e| serde_json::json!({"kind": e.kind.as_str(), "data": e.data}))
            .collect();
        assert_eq!(
            data,
            [
                serde_json::json!({"kind": "pty.control_changed",
                    "data": {"control": "HumanControl", "trigger": "takeover", "epoch": 3}}),
                serde_json::json!({"kind": "pty.control_changed",
                    "data": {"control": "AgentControl", "trigger": "detach", "epoch": 3}}),
                serde_json::json!({"kind": "pty.input_revoked",
                    "data": {"kind": "Agent", "accepted": 1, "total": 2}}),
                serde_json::json!({"kind": "recording.stopped",
                    "data": {"last_recorded_sequence": 4, "reason": "write_failed",
                        "error": "StorageFull"}}),
            ]
        );
    }

    /// A PTY that accepts everything and records it.
    #[derive(Clone, Default)]
    struct RecordingPty(Arc<Mutex<Vec<u8>>>);

    impl crate::model::pty_control::PtyInputSink for RecordingPty {
        fn try_write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            lock(&self.0).extend_from_slice(bytes);
            Ok(bytes.len())
        }
    }

    impl crate::pty_input::WritablePty for RecordingPty {
        fn wait_writable(&self, _timeout: std::time::Duration) -> io::Result<bool> {
            Ok(true)
        }

        fn resize(&self, _size: crate::recording::Geometry, _cause: crate::recording::ResizeCause) {
        }
    }

    /// Hooks with no side effects: a takeover supersedes the push without
    /// interrupting its connection, as when its end marker is already on the way.
    struct InertHooks;

    impl crate::pty_input::ControlHooks for InertHooks {
        fn human_control(
            &mut self,
            _trigger: crate::pty_input::Trigger,
            _epoch: crate::model::pty_control::ControllerEpoch,
        ) {
        }
        fn human_released(&mut self, _epoch: crate::model::pty_control::ControllerEpoch) {}
        fn retire(
            &mut self,
            _holder: crate::model::pty_control::HolderId,
            _kind: crate::model::pty_control::ControllerKind,
            _epoch: crate::model::pty_control::ControllerEpoch,
        ) {
        }
        fn input_revoked(
            &mut self,
            _kind: crate::model::pty_control::ControllerKind,
            _accepted: usize,
            _total: usize,
        ) {
        }
    }

    #[test]
    fn a_pool_admits_up_to_its_cap_and_takes_back_dropped_slots() {
        let pool = Pool::new(2);
        let first = pool.take().expect("a first slot");
        let second = pool.take().expect("a second slot");
        assert!(pool.take().is_none(), "a full pool admitted a third");
        drop(first);
        let third = pool.take().expect("a dropped slot is free again");
        assert!(pool.take().is_none());
        drop((second, third));
        assert_eq!(pool.in_use.load(Ordering::SeqCst), 0);
    }

    /// An attach socket served by a real listener with a recording PTY.
    struct Served {
        path: std::path::PathBuf,
        pools: AttachPools,
        _dir: tempfile::TempDir,
    }

    fn serve_attach() -> Served {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("attach.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let pools = AttachPools::default();
        let writer =
            crate::pty_input::InputWriter::spawn(RunId::new(), RecordingPty::default(), InertHooks);
        let served = pools.clone();
        // Lives until the test process ends; nothing closes the listener.
        std::thread::spawn(move || {
            run_attach_listener(
                &listener,
                RunId::new(),
                &writer,
                &ConnectionRegistry::default(),
                &AttachSink::default(),
                &served,
            );
        });
        Served {
            path,
            pools,
            _dir: dir,
        }
    }

    /// Connect, send `first` and read the answer.
    fn ask(
        path: &Path,
        first: &crate::attach_proto::Frame,
    ) -> (std::os::unix::net::UnixStream, crate::attach_proto::Frame) {
        use crate::attach_proto::{read_frame, write_frame};
        let mut conn = std::os::unix::net::UnixStream::connect(path).unwrap();
        conn.set_read_timeout(Some(crate::test_support::HANG))
            .unwrap();
        write_frame(&mut conn, first).unwrap();
        let answer = read_frame(&mut conn).expect("the sidecar answers");
        (conn, answer)
    }

    fn push_hello() -> crate::attach_proto::Frame {
        crate::attach_proto::Frame::Hello {
            version: crate::attach_proto::Version::V1,
            mode: crate::attach_proto::Mode::Push,
        }
    }

    fn is_full_refusal(frame: &crate::attach_proto::Frame) -> bool {
        matches!(
            frame,
            crate::attach_proto::Frame::Rejected {
                class: RejectClass::Runtime,
                ..
            }
        )
    }

    #[test]
    fn a_full_controller_pool_refuses_a_push_but_leaves_pending_slots_usable() {
        use crate::attach_proto::{Frame, read_frame};
        let served = serve_attach();
        let held: Vec<Slot> = (0..CONTROLLER_CONNECTIONS)
            .map(|_| served.pools.controllers.take().expect("a free slot"))
            .collect();

        let (_conn, answer) = ask(&served.path, &push_hello());
        assert!(is_full_refusal(&answer), "{answer:?}");

        // A connection still waiting for its hello is admitted, not refused.
        let mut waiting = std::os::unix::net::UnixStream::connect(&served.path).unwrap();
        // Waits out an answer before the hello; under load it can only miss
        // one (the 5 s hello timeout is far beyond it).
        waiting
            .set_read_timeout(Some(std::time::Duration::from_millis(300)))
            .unwrap();
        assert!(
            matches!(
                read_frame(&mut waiting),
                Err(crate::attach_proto::FrameError::Io(e))
                    if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
            ),
            "a pending connection was answered before its hello"
        );

        drop(held);
        let (_conn, answer) = ask(&served.path, &push_hello());
        assert!(matches!(answer, Frame::Accepted(_)), "{answer:?}");
    }

    #[test]
    fn every_way_a_connection_ends_returns_its_slots() {
        use crate::attach_proto::{Frame, PushOutcome, read_frame, write_frame};
        let served = serve_attach();
        let rounds = 3 * CONTROLLER_CONNECTIONS
            .max(PENDING_CONNECTIONS)
            .max(WATCH_CONNECTIONS);
        let in_use = || {
            (
                served.pools.pending.in_use.load(Ordering::SeqCst),
                served.pools.controllers.in_use.load(Ordering::SeqCst),
                served.pools.watchers.in_use.load(Ordering::SeqCst),
            )
        };
        // The sidecar returns a slot once it sees its connection end, which
        // load can delay: each round starts once the last one's are back, so
        // a late return is never taken for a lost one.
        let all_returned = || {
            let deadline = std::time::Instant::now() + crate::test_support::HANG;
            while in_use() != (0, 0, 0) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "slots still taken: {:?}",
                    in_use()
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        for round in 0..rounds {
            all_returned();
            // A malformed first frame.
            let (_conn, answer) = ask(&served.path, &Frame::Detach);
            assert!(
                matches!(
                    answer,
                    Frame::Rejected {
                        class: RejectClass::Protocol,
                        ..
                    }
                ),
                "round {round}: {answer:?}"
            );
            // A push that ends normally.
            let (mut conn, answer) = ask(&served.path, &push_hello());
            assert!(
                matches!(answer, Frame::Accepted(_)),
                "round {round}: {answer:?}"
            );
            write_frame(&mut conn, &Frame::Detach).unwrap();
            assert_eq!(
                read_frame(&mut conn).unwrap(),
                Frame::InputDone(PushOutcome::Written { bytes: 0 })
            );
            drop(conn);
            // A refusal: control is held by a push, so an attach is turned away.
            let (holder, answer) = ask(&served.path, &push_hello());
            assert!(
                matches!(answer, Frame::Accepted(_)),
                "round {round}: {answer:?}"
            );
            let (_conn, answer) = ask(
                &served.path,
                &Frame::Hello {
                    version: crate::attach_proto::Version::V1,
                    mode: crate::attach_proto::Mode::Attach,
                },
            );
            assert!(
                matches!(
                    answer,
                    Frame::Rejected {
                        class: RejectClass::Control,
                        ..
                    }
                ),
                "round {round}: {answer:?}"
            );
            // Ended, not dropped, so the next round's push finds control free.
            let mut holder = holder;
            write_frame(&mut holder, &Frame::Detach).unwrap();
            assert!(matches!(
                read_frame(&mut holder).unwrap(),
                Frame::InputDone(_)
            ));
            // A watcher that detaches, and one that just goes.
            let (mut watcher, answer) = ask(&served.path, &watch_hello());
            assert!(
                matches!(answer, Frame::Watching(_)),
                "round {round}: {answer:?}"
            );
            write_frame(&mut watcher, &Frame::Detach).unwrap();
            let (_gone, answer) = ask(&served.path, &watch_hello());
            assert!(
                matches!(answer, Frame::Watching(_)),
                "round {round}: {answer:?}"
            );
        }
        all_returned();
    }

    fn watch_hello() -> crate::attach_proto::Frame {
        crate::attach_proto::Frame::Hello {
            version: crate::attach_proto::Version::V1,
            mode: crate::attach_proto::Mode::Watch,
        }
    }

    /// Watchers and controllers are admitted from pools of their own: eight
    /// controller-pool connections leave a watcher admitted, and eight
    /// watchers refuse a ninth while a push is still admitted.
    #[test]
    fn watchers_and_controllers_fill_separate_pools() {
        use crate::attach_proto::Frame;
        let served = serve_attach();
        let held: Vec<Slot> = (0..CONTROLLER_CONNECTIONS)
            .map(|_| served.pools.controllers.take().expect("a free slot"))
            .collect();
        let (_conn, answer) = ask(&served.path, &push_hello());
        assert!(is_full_refusal(&answer), "{answer:?}");
        let mut watchers = Vec::new();
        for _ in 0..WATCH_CONNECTIONS {
            let (conn, answer) = ask(&served.path, &watch_hello());
            assert!(matches!(answer, Frame::Watching(_)), "{answer:?}");
            watchers.push(conn);
        }
        drop(held);

        let (_conn, answer) = ask(&served.path, &watch_hello());
        assert!(is_full_refusal(&answer), "a ninth watcher: {answer:?}");
        let (_conn, answer) = ask(&served.path, &push_hello());
        assert!(matches!(answer, Frame::Accepted(_)), "{answer:?}");
    }

    /// A takeover that lands after a push's last frame was written, but before
    /// its end marker is served, leaves nothing of the push unwritten: the push
    /// reports `written` (PR #68 review, finding 4).
    #[test]
    fn a_push_taken_over_after_its_last_frame_reports_written() {
        use crate::attach_proto::{Frame, PushOutcome, read_frame, write_frame};
        use std::os::unix::net::UnixStream;

        let pty = RecordingPty::default();
        let writer = crate::pty_input::InputWriter::spawn(RunId::new(), pty.clone(), InertHooks);
        let registry = ConnectionRegistry::default();
        let (server, mut client) = UnixStream::pair().unwrap();
        let handler = {
            let (writer, registry) = (writer.clone(), registry.clone());
            std::thread::spawn(move || handle_push_connection(server, &writer, &registry))
        };
        assert!(matches!(
            read_frame(&mut client).unwrap(),
            Frame::Accepted(_)
        ));

        write_frame(&mut client, &Frame::Data(b"abc".to_vec())).unwrap();
        let deadline = std::time::Instant::now() + crate::test_support::HANG;
        while lock(&pty.0).len() < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "the frame was never written"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // The frame is written, so its Accepted outcome is already on its way;
        // the takeover is served before the end marker below.
        writer.takeover(writer.next_holder()).unwrap();
        write_frame(&mut client, &Frame::Detach).unwrap();

        assert_eq!(
            read_frame(&mut client).unwrap(),
            Frame::InputDone(PushOutcome::Written { bytes: 3 }),
            "every byte was written, so the push must not report revoked"
        );
        handler.join().unwrap();
    }

    /// A PTY that records what it accepts and, while `stalled`, accepts nothing.
    #[derive(Clone, Default)]
    struct StallablePty {
        written: Arc<Mutex<Vec<u8>>>,
        stalled: Arc<AtomicBool>,
    }

    impl crate::model::pty_control::PtyInputSink for StallablePty {
        fn try_write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.stalled.load(Ordering::SeqCst) {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            lock(&self.written).extend_from_slice(bytes);
            Ok(bytes.len())
        }
    }

    impl crate::pty_input::WritablePty for StallablePty {
        fn wait_writable(&self, timeout: std::time::Duration) -> io::Result<bool> {
            if self.stalled.load(Ordering::SeqCst) {
                std::thread::sleep(timeout.min(std::time::Duration::from_millis(1)));
                return Ok(false);
            }
            Ok(true)
        }

        fn resize(&self, _size: crate::recording::Geometry, _cause: crate::recording::ResizeCause) {
        }
    }

    /// Hooks whose takeover flags the superseded push revoked but leaves its
    /// connection open, as when the takeover lands after its Detach was read.
    struct RevokingHooks(ConnectionRegistry);

    impl crate::pty_input::ControlHooks for RevokingHooks {
        fn human_control(
            &mut self,
            _trigger: crate::pty_input::Trigger,
            _epoch: crate::model::pty_control::ControllerEpoch,
        ) {
        }
        fn human_released(&mut self, _epoch: crate::model::pty_control::ControllerEpoch) {}
        fn retire(
            &mut self,
            holder: crate::model::pty_control::HolderId,
            _kind: crate::model::pty_control::ControllerKind,
            _epoch: crate::model::pty_control::ControllerEpoch,
        ) {
            if let Some(Registered {
                retirement: Retirement::Push { revoked },
                ..
            }) = self.0.remove_retirable(holder)
            {
                revoked.store(true, Ordering::SeqCst);
            }
        }
        fn input_revoked(
            &mut self,
            _kind: crate::model::pty_control::ControllerKind,
            _accepted: usize,
            _total: usize,
        ) {
        }
    }

    /// A push revoked after its last frame was written reports at once: its
    /// stale handle releases nothing, so it does not wait for an end marker
    /// served behind its successor's stalled input (#102).
    #[test]
    fn a_revoked_push_reports_without_waiting_behind_its_successor() {
        use crate::attach_proto::{Frame, PushOutcome, read_frame, write_frame};
        use std::os::unix::net::UnixStream;

        let pty = StallablePty::default();
        let registry = ConnectionRegistry::default();
        let writer = crate::pty_input::InputWriter::spawn(
            RunId::new(),
            pty.clone(),
            RevokingHooks(registry.clone()),
        );
        let (server, mut client) = UnixStream::pair().unwrap();
        let handler = {
            let (writer, registry) = (writer.clone(), registry.clone());
            std::thread::spawn(move || handle_push_connection(server, &writer, &registry))
        };
        assert!(matches!(
            read_frame(&mut client).unwrap(),
            Frame::Accepted(_)
        ));

        write_frame(&mut client, &Frame::Data(b"abc".to_vec())).unwrap();
        let deadline = std::time::Instant::now() + crate::test_support::HANG;
        while lock(&pty.written).len() < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "the frame was never written"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // The successor's input is queued ahead of the push's end and cannot
        // be written while the PTY is stalled.
        pty.stalled.store(true, Ordering::SeqCst);
        let successor = writer.takeover(writer.next_holder()).unwrap().handle;
        writer.write_nowait(&successor, b"xyz".to_vec());
        write_frame(&mut client, &Frame::Detach).unwrap();

        // The PTY stays stalled until the answer is read, so an answer that
        // waited behind the successor could not come at all.
        client
            .set_read_timeout(Some(crate::test_support::HANG))
            .unwrap();
        let answer = read_frame(&mut client);
        pty.stalled.store(false, Ordering::SeqCst);
        assert_eq!(
            answer.ok(),
            Some(Frame::InputDone(PushOutcome::Written { bytes: 3 })),
            "a revoked push must not wait behind its successor's input"
        );
        handler.join().unwrap();
        // The disconnect cancelled nothing of the successor's: its input is
        // written once the PTY takes input again.
        let deadline = std::time::Instant::now() + crate::test_support::HANG;
        while lock(&pty.written).len() < 6 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(lock(&pty.written).as_slice(), b"abcxyz");
    }

    /// Write a PTY-enabled meta.json (AgentControl by default) into `dir`.
    fn write_pty_meta(dir: &Path) -> Meta {
        let mut meta = Meta::new_starting(
            SessionName::new("ptytest").unwrap(),
            RunId::new(),
            Generation::first(),
            LaunchSpec::new(vec!["bash".into()]).unwrap(),
            ProcessIdentity {
                pid: NonZeroU32::new(100).unwrap(),
                start_time_ns: 1000,
            },
            EpochTimestamp::now(),
        );
        meta.set_pty(PtyMeta::new());
        std::fs::write(
            dir.join("meta.json"),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();
        meta
    }

    /// attach -> HumanControl and detach -> AgentControl each leave meta.json a
    /// valid typed Meta carrying the expected pty.control, other fields intact.
    #[test]
    fn set_pty_control_round_trips_as_typed_meta() {
        let dir = tempfile::tempdir().unwrap();
        let original = write_pty_meta(dir.path());
        assert_eq!(original.pty().unwrap().control, PtyControl::AgentControl);

        // attach
        patch_meta_file(dir.path(), |m| m.set_pty_control(PtyControl::HumanControl));
        let after_attach: Meta =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("meta.json")).unwrap())
                .expect("meta.json still deserializes as typed Meta after attach");
        assert_eq!(
            after_attach.pty().unwrap().control,
            PtyControl::HumanControl
        );
        assert_eq!(
            after_attach.run_id().to_string(),
            original.run_id().to_string(),
            "a control flip must not disturb other meta fields"
        );

        // detach
        patch_meta_file(dir.path(), |m| m.set_pty_control(PtyControl::AgentControl));
        let after_detach: Meta =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("meta.json")).unwrap())
                .unwrap();
        assert_eq!(
            after_detach.pty().unwrap().control,
            PtyControl::AgentControl
        );
    }
}

#[cfg(test)]
mod take_session_lock_tests {
    use super::*;
    use crate::model::ids::{Namespace, SessionName};

    /// A hold that outlasts the grace is another sidecar's: the start still
    /// fails. (The grace itself is not tested by timing: a probe's hold ends
    /// within its one call, far inside it.)
    #[test]
    fn a_lasting_hold_still_fails_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let session = session::create(
            &SessionRoot::new(dir.path().to_path_buf()),
            &Namespace::new("default").unwrap(),
            &SessionName::new("s").unwrap(),
        )
        .unwrap();
        let _other = LockGuard::try_acquire(&session).unwrap();
        assert!(matches!(
            take_session_lock(&session),
            Err(session::SessionError::Locked(_))
        ));
    }
}
