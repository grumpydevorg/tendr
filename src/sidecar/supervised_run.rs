//! The lifecycle guard: from the moment the child is spawned until a terminal
//! state is recorded, a [`SupervisedRun`] owns it.
//!
//! The invariant: after spawn, either the sidecar is alive and owns the child,
//! or meta is terminal and the child is dead, or the sidecar died by a true
//! crash (SIGKILL, OOM, abort) and reconciliation closes the gap. The guard
//! makes the second case the only way out of the first:
//!
//! - [`SupervisedRun<Spawned>::publish_running`] is the only way to `Running`,
//!   so the resources `Running` promises (stdin transport; for a PTY session,
//!   its recorder, input writer and attach listener) are in place before it is
//!   published. A PTY session's attach socket is bound even earlier, before the
//!   child is spawned, and the guard owns it from adoption.
//! - [`SupervisedRun<Running>::finish`] is the only normal exit. It writes the
//!   terminal record first; a PTY run's recording is closed after it, still
//!   under the session lock, and its end written in a second meta write.
//! - Any other exit (an error, an early return, a panic unwind) kills the child
//!   through the platform kill path and records
//!   `Exited { reason: SidecarFailed { step } }`, then runs the hooks.
//!
//! Typestate stops at the process boundary: persisted meta stays
//! runtime-validated (`transition.rs`), because a type parameter does not
//! survive serialization.

use std::io;
use std::marker::PhantomData;
use std::num::NonZeroI32;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::ready_check::ReadyCheck;
use super::{
    AttachEndpoint, AttachSink, AttachSocketCleanup, LifecycleEvents, META_WRITE, PtyInput,
    PtyRecordingRun, PtyTeardown, ReadyWriter, StopGate, capture_stream, capture_stream_with_tee,
    collect_warnings, deliver_ready, finished_recording, lock, recording_stop_warning,
    run_on_exit_hooks, setup_kill_watcher, setup_orphan_reaper, setup_pty_stdin_forwarding,
    setup_stdin_forwarding, setup_timeout, stopped_state, test_abort_point, test_fault,
    test_fault_once, test_pty_read_delay, test_terminal_gate, test_unlock_gate,
};
use super::{
    AttachPools, ConnectionRegistry, PtyDevice, RetireWaits, RunEffects, SidecarControlHooks,
    recorder_limits, run_attach_listener, start_pty_recording,
};
use crate::model::ids::{EpochTimestamp, ProcessIdentity};
use crate::model::meta::Meta;
use crate::model::pty::{PtyControl, PtyMeta, PtyRecording, RecordingState};
use crate::model::spec::StdinMode;
use crate::model::state::{ExitReason, SidecarStep};
use crate::pipe_reader::{PUBLISH_INTERVAL, Telemetry};
use crate::platform::{Current, Platform, ProcessStatus};
use crate::session::{self, LockGuard, SessionDir};

type SupervisedChild = <Current as Platform>::SupervisedChild;
type ChildKillHandle = <Current as Platform>::ChildKillHandle;

/// The child is spawned; `Running` is not yet published.
pub(super) struct Spawned;
/// `Running` is published; supervision is under way.
pub(super) struct Running;

/// Owner of a spawned child. See the module docs for the contract.
#[must_use = "dropping a SupervisedRun kills the child and records SidecarFailed"]
pub(super) struct SupervisedRun<Phase> {
    core: RunCore,
    _phase: PhantomData<Phase>,
}

/// The guard has already killed the child and recorded the failure; the
/// sidecar only has to exit.
#[derive(Debug)]
pub(super) struct SidecarFailure {
    step: SidecarStep,
}

impl std::fmt::Display for SidecarFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "sidecar failed at {}; the child was stopped and the failure recorded",
            self.step
        )
    }
}

impl std::error::Error for SidecarFailure {}

/// Everything the guard owns. `Drop` is here, not on [`SupervisedRun`], so a
/// phase change can move the core into a new wrapper without running it.
struct RunCore {
    child: SupervisedChild,
    kill_handle: ChildKillHandle,
    identity: ProcessIdentity,
    meta: Meta,
    lifecycle: LifecycleEvents,
    session: SessionDir,
    /// The `start` client's readiness channel while it is still unsent.
    ready: Option<ReadyWriter>,
    stdin_errors: Arc<Mutex<Vec<String>>>,
    /// A PTY session's attach side; `None` for a pipe session, decided at
    /// adoption. Dropped, removing the socket and its breadcrumb, before the
    /// lock is released.
    pty: Option<PtySide>,
    /// A PTY run's recording, from the start of capture until it is closed
    /// after the run's terminal record ([`Self::close_recording`]): the run
    /// is final when the terminal record is written, the recording only when
    /// its close is.
    recording: Option<PtyRecordingRun>,
    /// The warning of a recording that stopped in the run is in `meta`.
    stop_warned: bool,
    /// A PTY run's viewers, from the end of its attach side until they are
    /// ended after the terminal record.
    viewers: Option<PtyTeardown>,
    /// Stops the timeout and kill-request watchers once the run is ending.
    watch_cancel: Arc<AtomicBool>,
    /// Orders stops and orphan reaping before the run's end.
    stops: StopGate,
    /// The sidecar adopts what the child orphans, and must reap it.
    adopts_orphans: bool,
    timed_out: Arc<AtomicBool>,
    /// What the sidecar is doing now; recorded if the guard is dropped.
    step: SidecarStep,
    /// Set once the run has an outcome; `Drop` is then a no-op.
    ended: bool,
    /// Released after the terminal record is written, before the hooks run.
    lock: Option<LockGuard>,
    /// The run's ready condition, checked from `Running` until the run ends.
    ready_check: Option<ReadyCheck>,
}

/// A PTY run's attach side, in two phases, so what exists together is
/// constructed together.
enum PtySide {
    /// The attach socket is bound and published; nothing is running yet.
    Bound(AttachEndpoint),
    /// The effects thread, recorder, input writer and listener are running.
    Started(StartedPty),
}

struct StartedPty {
    /// Held for its `Drop`, which removes the socket and its breadcrumb.
    _socket: AttachSocketCleanup,
    /// Tee for PTY output to an attached client.
    sink: AttachSink,
    /// The input owner, set by the effects thread once the change is logged.
    /// `meta` never tracks it, so every write folds it in.
    control: Arc<Mutex<PtyControl>>,
    /// Ends the attach side with the run.
    teardown: PtyTeardown,
}

/// End a started attach side before the terminal record: record its pending
/// effects and fold the final owner into `meta`. Dropping it then removes
/// the socket, so no one new connects. The viewers already connected are
/// ended after the terminal record ([`RunCore::end_viewers`]), so that their
/// end means the run's end is on disk; the teardown is handed back for that.
fn end_attach_side(pty: StartedPty, meta: &mut Meta) -> PtyTeardown {
    let StartedPty {
        teardown, control, ..
    } = pty;
    teardown.record_effects();
    // The effects thread has stopped: nothing changes the owner any more.
    meta.set_pty_control(lock(&control).clone());
    teardown
}

impl SupervisedRun<Spawned> {
    /// Take ownership of a freshly spawned child. `ready` is the readiness
    /// channel if it has not been used yet (no `--after` dependencies);
    /// `attach` is a PTY session's attach socket, bound before spawn;
    /// `adopts_orphans` says whether the sidecar adopts what the child
    /// orphans ([`Platform::adopt_orphans`]).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn adopt(
        child: SupervisedChild,
        session: SessionDir,
        lock: LockGuard,
        meta: Meta,
        lifecycle: LifecycleEvents,
        ready: Option<ReadyWriter>,
        attach: Option<AttachEndpoint>,
        adopts_orphans: bool,
    ) -> Self {
        let identity = Current::child_identity(&child);
        let kill_handle = Current::child_kill_handle(&child);
        Self {
            core: RunCore {
                child,
                kill_handle,
                identity,
                meta,
                lifecycle,
                session,
                ready,
                stdin_errors: Arc::new(Mutex::new(Vec::new())),
                pty: attach.map(PtySide::Bound),
                recording: None,
                stop_warned: false,
                viewers: None,
                watch_cancel: Arc::new(AtomicBool::new(false)),
                stops: StopGate::default(),
                adopts_orphans,
                timed_out: Arc::new(AtomicBool::new(false)),
                step: SidecarStep::Breadcrumb,
                ended: false,
                lock: Some(lock),
                ready_check: None,
            },
            _phase: PhantomData,
        }
    }

    /// Set up what `Running` promises, publish it, deliver readiness, and
    /// start the timeout and kill watchers. The only way to `Running`.
    ///
    /// # Errors
    /// [`SidecarFailure`] when a step that ends the run failed (stdin
    /// transport, persisting `Running`). The child is already stopped and the
    /// failure recorded.
    pub(super) fn publish_running(mut self) -> Result<SupervisedRun<Running>, SidecarFailure> {
        self.core.publish_running()?;
        Ok(SupervisedRun {
            core: self.core,
            _phase: PhantomData,
        })
    }
}

impl SupervisedRun<Running> {
    /// Capture output until the child closes it, then observe its exit. A PTY
    /// child's capture ends at most 2 s after the child has exited and its
    /// output has been read, even while other processes hold the terminal.
    ///
    /// # Errors
    /// [`SidecarFailure`] when the exit cannot be observed. The child is
    /// already stopped and the failure recorded.
    pub(super) fn supervise(&mut self) -> Result<ExitReason, SidecarFailure> {
        self.core.supervise()
    }

    /// The only normal exit: classify, record the terminal state, release the
    /// lock and run the hooks.
    ///
    /// # Errors
    /// When the terminal meta could not be written. The child has exited,
    /// the durable terminal event lets reconciliation heal meta, a copy is
    /// salvaged to lost+found, and the hooks still run.
    pub(super) fn finish(self, how: ExitReason) -> anyhow::Result<()> {
        let mut core = self.core;
        core.finish(how)
    }
}

impl RunCore {
    fn session_dir(&self) -> &Path {
        self.session.path()
    }

    /// End the run at `step`: stop the child, record `SidecarFailed`, and
    /// return the marker for the caller to propagate.
    fn fail(&mut self, step: SidecarStep, error: impl std::fmt::Display) -> SidecarFailure {
        self.end_failed(step, &error.to_string());
        SidecarFailure { step }
    }

    fn publish_running(&mut self) -> Result<(), SidecarFailure> {
        let dir = self.session_dir().to_path_buf();

        // Recover: the breadcrumb only matters to crash recovery.
        self.step = SidecarStep::Breadcrumb;
        let breadcrumb = serde_json::to_string(&self.identity)
            .map_err(io::Error::other)
            .and_then(|json| {
                test_fault(SidecarStep::Breadcrumb.as_str())?;
                std::fs::write(dir.join("child_pid"), json)
            });
        if let Err(e) = breadcrumb {
            self.meta
                .add_warning(format!("orphan breadcrumb not written: {e}"));
        }
        test_abort_point("after_spawn");

        // End: a PTY session never runs without its listener, and the listener
        // reaches the PTY only through the input writer.
        // A failed start drops the endpoint, removing the socket.
        let pty_input = match self.pty.take() {
            Some(PtySide::Bound(endpoint)) => {
                self.step = SidecarStep::AttachBind;
                match self.start_pty(endpoint) {
                    Ok((started, input)) => {
                        self.pty = Some(PtySide::Started(started));
                        Some(input)
                    }
                    Err(e) => return Err(self.fail(SidecarStep::AttachBind, e)),
                }
            }
            // A pipe session.
            None => None,
            // Only SupervisedRun<Spawned>::publish_running reaches here, and it
            // consumes the run, so the side is started at most once. A panic
            // is recorded by the guard as SidecarFailed.
            Some(PtySide::Started(_)) => {
                unreachable!("a PTY attach side is started only once, when Running is published")
            }
        };

        // End: a --stdin run whose input can never arrive is a failed run.
        if self.meta.launch_spec().stdin_mode == StdinMode::Pipe {
            self.step = SidecarStep::StdinTransport;
            let transport =
                test_fault(SidecarStep::StdinTransport.as_str()).and_then(|()| match &pty_input {
                    Some(input) => setup_pty_stdin_forwarding(&dir, input, &self.stdin_errors),
                    None => match Current::child_stdin(&mut self.child) {
                        Some(writer) => setup_stdin_forwarding(&dir, writer, &self.stdin_errors),
                        None => Err(io::Error::other("child stdin not piped")),
                    },
                });
            if let Err(e) = transport {
                return Err(self.fail(SidecarStep::StdinTransport, e));
            }
        }

        // End: an unobservable Running would be a lie.
        self.step = SidecarStep::RunningMeta;
        if let Err(e) = self.meta.transition_running(self.identity) {
            return Err(self.fail(SidecarStep::RunningMeta, e));
        }
        if self.pty.is_some() {
            self.meta.set_pty(PtyMeta::new());
        }
        self.lifecycle.emit(&mut self.meta, false);
        let published = test_fault(SidecarStep::RunningMeta.as_str())
            .map_err(|e| e.to_string())
            .and_then(|()| self.write_meta().map_err(|e| e.to_string()));
        if let Err(e) = published {
            return Err(self.fail(SidecarStep::RunningMeta, e));
        }

        // Recover: readiness is a courtesy to the client (#71).
        self.step = SidecarStep::Readiness;
        self.signal_readiness();
        test_abort_point("after_running");

        // Recover: a ready check that cannot run is a warning, never a failed
        // run. Started once `Running` is on disk, which its record patches,
        // and before capture, so it sees every output line.
        if let Some(spec) = self.meta.launch_spec().ready.clone() {
            match ReadyCheck::start(&spec, self.lifecycle.with_fresh_writer(), dir.clone()) {
                Ok(check) => self.ready_check = Some(check),
                Err(warning) => {
                    self.meta.add_warning(warning);
                    let _ = self.write_meta();
                }
            }
        }

        if let Some(timeout_s) = self.meta.launch_spec().timeout_s {
            self.timed_out = setup_timeout(
                self.kill_handle.clone(),
                timeout_s,
                Arc::clone(&self.watch_cancel),
                self.stops.clone(),
            );
        }
        setup_kill_watcher(
            &dir,
            self.kill_handle.clone(),
            self.meta.run_id(),
            Arc::clone(&self.watch_cancel),
            self.stops.clone(),
        );
        if self.adopts_orphans {
            setup_orphan_reaper(
                self.identity,
                Arc::clone(&self.watch_cancel),
                self.stops.clone(),
            );
        }
        Ok(())
    }

    /// Start a PTY session's effects thread, its recorder (whose stop report
    /// goes through that thread), its single input writer (which owns the
    /// PTY's write half and records applied sizes) and the attach listener on
    /// the socket bound before spawn. Every fallible step comes first, so a
    /// failure leaves nothing running.
    fn start_pty(&mut self, endpoint: AttachEndpoint) -> io::Result<(StartedPty, PtyInput)> {
        test_fault(SidecarStep::AttachBind.as_str())?;
        // Take the resizer before the write half is taken.
        let resize = Current::pty_resizer(&self.child);
        let writer = self
            .child
            .take_pty_writer()
            .ok_or_else(|| io::Error::other("PTY write half unavailable"))?;

        let AttachEndpoint { socket, cleanup } = endpoint;
        let sink: AttachSink = Arc::default();
        let registry = ConnectionRegistry::default();
        let control = Arc::new(Mutex::new(PtyControl::AgentControl));
        let effects = RunEffects::spawn(
            self.session_dir().to_path_buf(),
            self.lifecycle.with_fresh_writer(),
            Arc::clone(&control),
        );
        let recording = start_pty_recording(
            self.session.path(),
            self.meta.run_id(),
            self.meta.launch_spec(),
            recorder_limits(),
            effects.sender(),
        );
        let hooks = SidecarControlHooks {
            effects: effects.sender(),
            registry: registry.clone(),
            attach_sink: Arc::clone(&sink),
            retire_waits: RetireWaits::default(),
        };
        let input = PtyInput {
            writer: crate::pty_input::InputWriter::spawn(
                self.meta.run_id(),
                PtyDevice {
                    writer,
                    resize,
                    recorder: recording.as_ref().map(|r| r.thread.recorder()),
                    record_input: recording.as_ref().is_some_and(|r| r.input_recorded),
                    full_marker: super::pty_full_marker(),
                },
                hooks,
            ),
        };
        {
            let (writer, registry, sink, run_id) = (
                input.writer.clone(),
                registry.clone(),
                Arc::clone(&sink),
                self.meta.run_id(),
            );
            std::thread::spawn(move || {
                run_attach_listener(
                    &socket.listener,
                    run_id,
                    &writer,
                    &registry,
                    &sink,
                    &AttachPools::default(),
                );
            });
        }
        let started = StartedPty {
            _socket: cleanup,
            sink: Arc::clone(&sink),
            control,
            teardown: PtyTeardown {
                registry,
                effects,
                sink,
            },
        };
        self.recording = recording;
        Ok((started, input))
    }

    /// Persist meta, serialized with the sidecar's other `meta.json` writers
    /// ([`META_WRITE`]: control flips and recording stops patch it from other
    /// threads) and with the live control owner and the recording's current
    /// state folded in, so this whole-meta write never reverts either. A
    /// recording that already stopped has reported, or will report under this
    /// lock after this write: either way `meta.json` ends up `Stopped`.
    fn write_meta(&mut self) -> Result<(), session::SessionError> {
        let _serialized = lock(&META_WRITE);
        if let Some(outcome) = self.ready_check.as_ref().and_then(ReadyCheck::outcome) {
            self.meta.set_ready(outcome);
        }
        if let Some(PtySide::Started(pty)) = &self.pty {
            self.meta.set_pty_control(lock(&pty.control).clone());
        }
        if let Some(run) = &self.recording {
            let state = run
                .thread
                .recorder()
                .stopped()
                .map_or(RecordingState::Recording, |stopped| {
                    stopped_state(stopped, None)
                });
            self.meta.set_pty_recording(run.meta(state));
        }
        session::write_meta_atomic(&self.session, &self.meta)
    }

    /// Deliver readiness if it is still owed, and persist a lost delivery as a
    /// session warning (see [`super::signal_readiness`]), through
    /// [`Self::write_meta`].
    fn signal_readiness(&mut self) {
        if deliver_ready(&mut self.ready, &self.meta).record(&mut self.meta) {
            let _ = test_fault("ready_rewrite")
                .map_err(|e| e.to_string())
                .and_then(|()| self.write_meta().map_err(|e| e.to_string()));
        }
    }

    /// A recording that stopped while the run ran is a warning on the run's
    /// terminal record, as before the close moved after it. One that stops
    /// in the close is warned of by [`Self::close_recording`].
    fn warn_of_recording_stop(&mut self) {
        if self.stop_warned {
            return;
        }
        if let Some(stopped) = self
            .recording
            .as_ref()
            .and_then(|run| run.thread.recorder().stopped())
        {
            self.meta.add_warning(recording_stop_warning(stopped));
            self.stop_warned = true;
        }
    }

    /// Write the run's terminal record to `meta.json`, once more if the
    /// first write fails: viewers are told the run ended only if it landed.
    /// `fault` is the test fault point of the write: `TENDR_TEST_FAIL` and
    /// `TENDR_TEST_PANIC` apply to both tries, `TENDR_TEST_FAIL_ONCE` to the
    /// first only (which leaves a marker, see [`test_fault_once`]).
    fn write_record(&mut self, fault: &str) -> Result<(), String> {
        let mut first = true;
        let mut write = || {
            let injected =
                std::mem::take(&mut first) && test_fault_once(fault, self.session.path());
            if injected {
                return Err(format!("injected one-off fault at {fault}"));
            }
            test_fault(fault)
                .map_err(|e| e.to_string())
                .and_then(|()| self.write_meta().map_err(|e| e.to_string()))
        };
        write().or_else(|_| write())
    }

    /// Close the run's PTY recording at what it holds, after the run's
    /// terminal record: the recording is the one thing a run still has open
    /// when it has ended. Bounded by the recorder's close cap
    /// ([`crate::recorder::DEFAULT_CLOSE_CAP`]): it waits while storage makes
    /// progress, so on a slow disk this can take that long. It then writes
    /// the recording's end to `meta.json`, still holding the session lock,
    /// as a second write that changes nothing the terminal record said but
    /// the recording's entry (an in-run stop's `last_synced_sequence`, which
    /// the terminal write did not know, is filled in here) and the warning of
    /// a stop in the close. If the terminal write failed, this write also
    /// carries the terminal record, so reconciliation need not heal it. A
    /// recording that
    /// stops during the close is reported there only: the run's terminal
    /// event is its last, so no `recording.stopped` event follows it.
    /// Returns whether that write landed.
    fn close_recording(&mut self) -> bool {
        let Some(run) = self.recording.take() else {
            return false;
        };
        let input_recorded = run.input_recorded;
        let (state, warning) = finished_recording(run.thread.finish());
        self.meta.set_pty_recording(PtyRecording {
            dir: run.dir,
            input_recorded,
            state,
            deleted_at: None,
        });
        if let Some(warning) = warning.filter(|_| !self.stop_warned) {
            self.meta.add_warning(warning);
        }
        let written = test_fault("recording_meta")
            .map_err(|e| e.to_string())
            .and_then(|()| self.write_meta().map_err(|e| e.to_string()));
        if let Err(e) = &written {
            // `meta.json` keeps `Recording`, which a reader finding no
            // sidecar reads as `sidecar_lost`.
            eprintln!("tendr sidecar: the recording's end was not written to meta: {e}");
        }
        written.is_ok()
    }

    fn supervise(&mut self) -> Result<ExitReason, SidecarFailure> {
        // Recover: without output.log the run still has an exit worth
        // recording, but the child's output must still be read, or it blocks
        // on a full pipe. Drain it.
        self.step = SidecarStep::OutputLog;
        let opened = test_fault(SidecarStep::OutputLog.as_str())
            .and_then(|()| crate::log_files::LogWriter::open(self.session_dir()));
        let log: Box<dyn crate::log_files::LogSink> = match opened {
            Ok(file) => Box::new(file),
            Err(e) => {
                self.meta.add_warning(format!(
                    "output not captured: cannot open output.log ({e}); output was drained"
                ));
                // Best effort, so the warning is visible while the run lasts;
                // the terminal write carries it regardless.
                let _ = self.write_meta();
                Box::new(io::sink())
            }
        };
        self.capture_output(log);
        // A PTY child's capture may have ended at the holder grace, with the
        // child exited and other processes still holding its terminal.
        #[cfg(unix)]
        if let Some(warning) = self.child.terminal_holders_warning() {
            self.meta.add_warning(warning);
        }

        // End: an exit that cannot be observed cannot be classified.
        self.step = SidecarStep::ChildWait;
        let status = match test_fault(SidecarStep::ChildWait.as_str())
            .and_then(|()| Current::child_wait(&mut self.child))
        {
            Ok(status) => status,
            Err(e) => {
                return Err(self.fail(
                    SidecarStep::ChildWait,
                    format!("cannot observe the child's exit: {e}"),
                ));
            }
        };
        Ok(match status.code() {
            Some(0) => ExitReason::ExitedOk,
            Some(code) => ExitReason::ExitedError {
                code: NonZeroI32::new(code).expect("zero is matched above"),
            },
            None => ExitReason::Killed,
        })
    }

    /// Capture stdout/stderr into `log` until the child closes them. Capture
    /// errors never fail supervision: the child's exit status is still
    /// meaningful. A failed `output.log` write becomes a meta warning while the
    /// run is live, once per stream.
    fn capture_output(&mut self, log: Box<dyn crate::log_files::LogSink>) {
        let log = Mutex::new(log);
        let stdout = Current::child_stdout(&mut self.child);
        let stderr = Current::child_stderr(&mut self.child); // None for PTY sessions
        let (attach_sink, recorder) = match &self.pty {
            Some(PtySide::Started(pty)) => (
                Some(Arc::clone(&pty.sink)),
                self.recording.as_ref().map(|r| r.thread.recorder()),
            ),
            _ => (None, None),
        };
        let recorder = recorder.as_ref();
        // One matcher per stream: a PTY's assembles its own lines.
        let matcher = || {
            self.ready_check
                .as_ref()
                .and_then(ReadyCheck::output_matcher)
        };
        let (stdout_ready, stderr_ready) = (matcher(), matcher());
        let delimiter = self.meta.launch_spec().log_delimiter;
        // A pipe session publishes what its reader holds (`reader.json`).
        let telemetry = attach_sink
            .is_none()
            .then(|| (Telemetry::new(), self.session_dir().to_path_buf()));
        let (stop_publishing, publish_stop) = std::sync::mpsc::channel::<()>();

        let log_ref = &log;
        let unpublished = Telemetry::new(); // a PTY session's reader holds nothing
        let reader = telemetry.as_ref().map_or(&unpublished, |(t, _)| t);
        let (failed, failures) = std::sync::mpsc::channel();
        let panicked = std::thread::scope(|scope| {
            if let Some((telemetry, dir)) = &telemetry {
                scope.spawn(move || {
                    telemetry.publish(dir, false);
                    while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                        publish_stop.recv_timeout(PUBLISH_INTERVAL)
                    {
                        telemetry.publish(dir, false);
                    }
                    telemetry.publish(dir, true);
                });
            }
            let stdout_failed = failed.clone();
            let stdout_handle = stdout.map(|s| match attach_sink {
                Some(sink) => scope.spawn(move || {
                    test_pty_read_delay();
                    capture_stream_with_tee(
                        s,
                        'O',
                        log_ref,
                        &stdout_failed,
                        &sink,
                        recorder,
                        stdout_ready,
                    );
                }),
                None => scope.spawn(move || {
                    capture_stream(
                        s,
                        'O',
                        log_ref,
                        &stdout_failed,
                        stdout_ready,
                        delimiter,
                        reader,
                    );
                }),
            });
            let stderr_handle = stderr.map(|s| {
                scope.spawn(move || {
                    capture_stream(s, 'E', log_ref, &failed, stderr_ready, delimiter, reader);
                })
            });
            // Ends once both capture threads have dropped their senders.
            for warning in failures {
                self.meta.add_warning(warning);
                // Best effort; the terminal write carries the warning regardless.
                let _ = self.write_meta();
            }
            let panicked = [(stdout_handle, "stdout"), (stderr_handle, "stderr")]
                .into_iter()
                .filter_map(|(handle, name)| handle?.join().is_err().then_some(name))
                .collect::<Vec<_>>();
            drop(stop_publishing); // capture ended: publish the final values
            panicked
        });
        for name in panicked {
            self.meta
                .add_warning(format!("log capture: {name} capture thread panicked"));
        }
    }

    fn finish(&mut self, how: ExitReason) -> anyhow::Result<()> {
        self.ended = true;
        // The ready outcome is final before the terminal record: nothing is
        // recorded after the run's end.
        if let Some(check) = &self.ready_check {
            check.close();
        }
        self.watch_cancel.store(true, Ordering::Relaxed);
        // A stop under way ends every process the run started before the
        // end is recorded.
        for warning in self.stops.close() {
            self.meta.add_warning(warning);
        }
        let dir = self.session_dir().to_path_buf();

        // How the run ended is decided before anything else can change it:
        // a `kill --force` landing meanwhile must not relabel a run that
        // already ended on its own. The control files it reads are removed
        // only afterwards.
        let how = self.classify(how);
        // End the attach side but for the viewers still connected, who get the
        // run's end once its terminal record is written.
        self.clean_up_control_files();
        self.warn_of_recording_stop();
        // Breadcrumb no longer needed: meta carries the child identity.
        let _ = std::fs::remove_file(dir.join("child_pid"));
        for warning in collect_warnings(&self.stdin_errors) {
            self.meta.add_warning(warning);
        }

        // WAL order: the durable terminal event precedes the terminal meta
        // write, so terminal meta always implies a logged terminal event
        // (spec §3.6).
        if let Err(e) = self.meta.transition_exited(how, EpochTimestamp::now()) {
            self.meta
                .add_warning(format!("terminal transition refused: {e}"));
        }
        test_terminal_gate();
        test_abort_point("before_terminal_event");
        self.lifecycle.emit(&mut self.meta, true);
        test_abort_point("before_terminal_meta");
        let recorded = self.write_record("terminal_meta");
        if let Err(e) = &recorded {
            // The child has already exited: nothing to stop. The durable event
            // lets reconciliation heal meta; keep an independent copy too.
            self.lifecycle.salvage_unrecorded(&self.meta, e);
        }

        // The run is final: its viewers now see its end, and can rely on the
        // terminal record being on disk. Then, capture having drained the PTY,
        // close the recording at what it holds, still holding the session lock, so a reader sees
        // the run ended and the recording closing until the lock is released.
        // The close's end is written even after a terminal write that failed.
        self.end_viewers(recorded.is_ok());
        test_abort_point("before_recording_close");
        let carried = self.close_recording();

        // Release the lock: the session is available for --replace.
        test_unlock_gate();
        self.lock.take();
        run_on_exit_hooks(&self.meta, &dir, &mut self.lifecycle);
        // A close's write that landed carried the terminal record too.
        if carried {
            return Ok(());
        }
        recorded.map_err(|e| anyhow::anyhow!("terminal meta not written: {e}"))
    }

    /// Final exit reason. Priority: TimedOut > KilledForced > Killed (from
    /// `kill_acted`) > the raw exit.
    fn classify(&self, how: ExitReason) -> ExitReason {
        let dir = self.session_dir();
        if self.timed_out.load(Ordering::Relaxed) {
            ExitReason::TimedOut
        } else if dir.join("kill_forced").exists() {
            ExitReason::KilledForced
        } else if dir.join("kill_acted").exists() {
            // Sidecar-mediated graceful kill (force=false). The child may
            // report ExitedError on Windows (TerminateJobObject after the
            // grace period), but the user requested a kill.
            ExitReason::Killed
        } else {
            how
        }
    }

    /// End the viewers still connected: they are sent the run's last output
    /// and its end, which is only after the terminal record is written.
    ///
    /// Only when the terminal record is on disk (`recorded`): a viewer told the
    /// run ended must find it ended. Otherwise the connections are cut as a
    /// lost sidecar's are, with no end notice for any viewer.
    fn end_viewers(&mut self, recorded: bool) {
        if let Some(viewers) = self.viewers.take() {
            if recorded {
                viewers.end_viewers();
            } else {
                viewers.interrupt_viewers();
            }
        }
    }

    /// Remove the run's control files and transports, including a PTY
    /// session's attach socket and its breadcrumb.
    fn clean_up_control_files(&mut self) {
        let dir = self.session_dir();
        for name in ["kill_forced", "kill_acted", "kill_request"] {
            let _ = std::fs::remove_file(dir.join(name));
        }
        Current::remove_stdin_transport(dir);
        // Taking the side drops it here, started or only bound, which removes
        // the socket.
        if let Some(PtySide::Started(pty)) = self.pty.take() {
            self.viewers = Some(end_attach_side(pty, &mut self.meta));
        }
    }

    /// The failure path: stop the child first, then record
    /// `SidecarFailed { step }`, tell a waiting client, release the lock and
    /// run the hooks. Never claims a record it did not make.
    fn end_failed(&mut self, step: SidecarStep, error: &str) {
        if self.ended {
            return;
        }
        self.ended = true;
        self.step = step;
        if let Some(check) = &self.ready_check {
            check.close();
        }
        self.watch_cancel.store(true, Ordering::Relaxed);

        let stopped = terminate_and_reap(&mut self.child, &self.kill_handle, &self.identity);
        for warning in self.stops.close() {
            self.meta.add_warning(warning);
        }

        let dir = self.session_dir().to_path_buf();
        self.meta
            .add_warning(format!("sidecar failed at {step}: {error}"));
        for note in &stopped.notes {
            self.meta.add_warning(note.clone());
        }
        self.clean_up_control_files();
        self.warn_of_recording_stop();
        for warning in collect_warnings(&self.stdin_errors) {
            self.meta.add_warning(warning);
        }

        if let Err(e) =
            self.meta
                .transition_sidecar_failed(self.identity, step, EpochTimestamp::now())
        {
            self.meta
                .add_warning(format!("SidecarFailed transition refused: {e}"));
        }
        self.lifecycle.emit(&mut self.meta, true);
        let recorded = self.write_record("failure_record");

        match &recorded {
            Ok(()) => {
                if stopped.gone {
                    let _ = std::fs::remove_file(dir.join("child_pid"));
                }
                // A client still waiting gets the terminal snapshot.
                self.signal_readiness();
            }
            Err(record_error) => {
                // Loud on every channel still open. The child_pid breadcrumb
                // stays, so a `start` client keeps the directory and later
                // recovery can still find the child.
                let message = format!(
                    "sidecar failed at {step}: {error}; {}; recording the failure also failed: {record_error}",
                    stopped.summary()
                );
                self.lifecycle.salvage_unrecorded(&self.meta, record_error);
                eprintln!("tendr sidecar: {message}");
                if let Some(writer) = self.ready.take() {
                    let _ = Current::write_ready_signal(writer, &format!("ERROR:{message}\n"));
                }
            }
        }

        // The run is final: its viewers see its end, then the recording's
        // close follows it, under the lock.
        self.end_viewers(recorded.is_ok());
        let _ = self.close_recording();

        test_unlock_gate();
        self.lock.take();
        run_on_exit_hooks(&self.meta, &dir, &mut self.lifecycle);
    }
}

impl Drop for RunCore {
    /// Reached only when the run was abandoned: an early return, a `?`, or a
    /// panic unwinding through the guard.
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        let step = self.step;
        let error = if std::thread::panicking() {
            format!("panicked: {}", super::last_panic_message())
        } else {
            "supervision ended without an outcome".to_owned()
        };
        if std::thread::panicking() {
            // A second panic here would abort; end_failed does not panic.
            self.end_failed(step, &error);
        } else {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| self.end_failed(step, &error)));
        }
    }
}

/// What stopping the child achieved.
struct Stopped {
    /// The child has exited (reaped, or verifiably gone).
    gone: bool,
    /// Warnings for meta: kill errors, or a child that would not die.
    notes: Vec<String>,
}

impl Stopped {
    fn summary(&self) -> &'static str {
        if self.gone {
            "the child was stopped"
        } else {
            "the child may still be running"
        }
    }
}

/// Stop the run through the platform kill path (process group on Unix, Job
/// Object on Windows), and then the rest of its tree: graceful first, forced
/// after the grace period. The graceful stop runs on its own thread while
/// this one reaps, because on Unix an unreaped child stays a zombie that the
/// kill's liveness probe still sees. Panic-free: this runs from `Drop`
/// during unwinding, where a second panic would abort before the child is
/// stopped. If no thread can be created, the run is force-stopped inline
/// instead.
fn terminate_and_reap(
    child: &mut SupervisedChild,
    handle: &ChildKillHandle,
    identity: &ProcessIdentity,
) -> Stopped {
    let graceful = handle.clone();
    let killer = std::thread::Builder::new()
        .name("tendr-stop-child".to_owned())
        .spawn(move || Current::stop_run(&graceful, false));
    let mut notes = Vec::new();
    let killer = match killer {
        Ok(killer) => Some(killer),
        Err(e) => {
            notes.push(format!(
                "no thread for a graceful stop ({e}); force-killing"
            ));
            if let Err(e) = Current::stop_run(handle, true) {
                notes.push(format!("force-killing the child failed: {e}"));
            }
            None
        }
    };

    let mut gone = wait_gone(child, identity, stop_grace());
    if !gone {
        if let Err(e) = Current::kill_child(handle, true) {
            notes.push(format!("force-killing the child failed: {e}"));
        }
        gone = wait_gone(child, identity, Duration::from_secs(2));
    }
    match killer.map(std::thread::JoinHandle::join) {
        None | Some(Ok(Ok(()))) => {}
        Some(Ok(Err(e))) => notes.push(format!("stopping the child failed: {e}")),
        Some(Err(_)) => notes.push("stopping the child panicked".to_owned()),
    }
    if !gone {
        notes.push(format!(
            "child pid {} may still be running: it outlived a forced kill",
            identity.pid
        ));
    }
    Stopped { gone, notes }
}

/// How long [`terminate_and_reap`] waits for the graceful stop before it
/// force-kills the child itself.
const STOP_GRACE: Duration = Duration::from_secs(10);

/// [`STOP_GRACE`]. Debug builds accept `TENDR_TEST_STOP_GRACE_MS` so tests
/// can tell a child the graceful stop ended from one the forced fallback
/// did.
fn stop_grace() -> Duration {
    crate::test_timer::or_env("TENDR_TEST_STOP_GRACE_MS", STOP_GRACE)
}

/// Reap the child, or confirm it is gone, within `timeout`.
fn wait_gone(child: &mut SupervisedChild, identity: &ProcessIdentity, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match Current::child_try_wait(child) {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            // Cannot reap (e.g. wait itself is failing): fall back to probing.
            Err(_) => {
                if matches!(
                    Current::process_status(identity),
                    ProcessStatus::Missing | ProcessStatus::IdentityMismatch
                ) {
                    return true;
                }
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
