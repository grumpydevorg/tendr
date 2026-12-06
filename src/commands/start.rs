use crate::remote_op::StartRequest;
use anyhow::Context;
use tendr::environment::{self, SidecarEnvironment};
use tendr::model::boundary::BoundaryContext;
use tendr::model::ids::{Namespace, SessionName};
use tendr::model::spec::{
    DependencyBinding, ExecTarget, IoMode, LaunchSpec, RecordingPolicy, StdinMode,
};
use tendr::platform::{Current, Platform, SessionLifetime};
use tendr::session::{self, SessionRoot};

pub fn cmd_start(request: StartRequest) -> anyhow::Result<()> {
    let (meta, _session) = launch_session(request, SessionLifetime::Detached)?;

    let json = serde_json::to_string_pretty(&meta)?;
    outln!("{json}");

    // Exit non-zero if the run already ended in failure — agents branch on
    // exit code (the same codes as `wait`).
    match meta.status() {
        tendr::model::state::RunStatus::SpawnFailed { .. } => std::process::exit(2),
        tendr::model::state::RunStatus::Exited {
            how: tendr::model::state::ExitReason::SidecarFailed { .. },
            ..
        } => std::process::exit(5),
        _ => {}
    }

    Ok(())
}

/// Launch a session: create directory, spawn sidecar, wait for readiness.
///
/// Returns the Meta snapshot and SessionDir. For new sessions, the Meta comes
/// from the sidecar's ready signal. For idempotent starts (already running with
/// the same spec), it re-reads the existing meta from disk.
///
/// Does not print to stdout or call process::exit — callers decide what to do.
pub(crate) fn launch_session(
    request: StartRequest,
    lifetime: SessionLifetime,
) -> anyhow::Result<(tendr::model::meta::Meta, session::SessionDir)> {
    let namespace = crate::resolve_namespace(request.namespace.clone())?;
    let ready = request.ready_check().map_err(anyhow::Error::msg)?;
    let sidecar_environment = environment::resolve(request.env_mode, &request.pass_env)?;
    let pass_env = environment::canonical_names(&request.pass_env);
    let StartRequest {
        session: name,
        argv: cmd,
        stdin,
        replace,
        timeout,
        cwd,
        env: env_vars,
        unset_env,
        on_exit,
        after,
        any_exit,
        pty,
        exec_target,
        boundary,
        boundary_parent,
        record_input,
        no_record,
        after_ready,
        log_delimiter,
        env_mode,
        ..
    } = request;
    let boundary = boundary.map(|current| BoundaryContext {
        current,
        parents: boundary_parent,
    });
    let recording = if no_record {
        RecordingPolicy::Off
    } else if record_input {
        RecordingPolicy::OutputAndInput
    } else {
        RecordingPolicy::Output
    };
    let session_name = SessionName::new(&name)?;
    let root = SessionRoot::default_path()?;

    // Handle --replace before session creation
    let next_generation = if replace {
        // A launch the platform will refuse must not replace the running
        // session first.
        Current::check_launch(lifetime)?;
        handle_replace(&root, &namespace, &session_name)?
    } else {
        None
    };

    // Build launch spec
    let mut launch_spec = LaunchSpec::new(cmd)?;
    launch_spec.stdin_mode = if stdin {
        StdinMode::Pipe
    } else {
        StdinMode::None
    };
    launch_spec.timeout_s = timeout;
    launch_spec.namespace = Some(namespace.as_str().to_string());
    launch_spec.cwd = cwd;
    launch_spec.env_mode = env_mode;
    launch_spec.pass_env = pass_env;
    for entry in &env_vars {
        let (key, value) = parse_env_entry(entry)?;
        launch_spec.env.insert(key.to_string(), value.to_string());
    }
    for name in &unset_env {
        check_unset_env_name(name)?;
        launch_spec.unset_env.insert(name.clone());
    }
    launch_spec.on_exit = on_exit;
    launch_spec.boundary = boundary;
    launch_spec.recording = recording;
    launch_spec.ready = ready;
    launch_spec.log_delimiter = log_delimiter;
    if pty {
        launch_spec.io_mode = IoMode::Pty;
    }
    launch_spec.exec_target =
        exec_target.unwrap_or_else(|| infer_exec_target(&launch_spec.argv()[0]));

    // Resolve --after and --after-ready: capture each dependency's run_id at
    // bind time.
    for dep_name in &after {
        let (binding, _) = bind_dependency(&root, &namespace, dep_name, "--after")?;
        launch_spec.after.push(binding);
    }
    launch_spec.after_any_exit = !after.is_empty() && any_exit;
    for dep_name in &after_ready {
        let (binding, dep_meta) = bind_dependency(&root, &namespace, dep_name, "--after-ready")?;
        if dep_meta.launch_spec().ready.is_none() {
            anyhow::bail!(
                "--after-ready: session {dep_name} has no ready condition \
                 (start it with --ready-when-output or --ready-when-port)"
            );
        }
        launch_spec.after_ready.push(binding);
    }

    // Create session directory (with idempotent handling)
    let session = match session::create(&root, &namespace, &session_name) {
        Ok(s) => s,
        Err(session::SessionError::AlreadyExists(_)) => {
            match try_idempotent_start(&root, &namespace, &session_name, &launch_spec)? {
                None => {
                    // Idempotent: already running with same spec.
                    // Re-open and return existing meta.
                    let existing =
                        session::open(&root, &namespace, &session_name)?.ok_or_else(|| {
                            anyhow::anyhow!("session vanished during idempotent check")
                        })?;
                    let meta = session::read_meta(&existing)?;
                    return Ok((meta, existing));
                }
                Some(s) => s, // orphan cleaned, session re-created
            }
        }
        Err(e) => return Err(e.into()),
    };

    // Write generation hint for sidecar to pick up
    if let Some(next_gen) = next_generation {
        let _ = std::fs::write(
            session.path().join("generation"),
            next_gen.as_u64().to_string(),
        );
    }

    let meta = spawn_and_wait_ready_inner(&session, &launch_spec, &sidecar_environment, lifetime)?;
    Ok((meta, session))
}

/// Bind dependency `dep_name` to its current run, for `flag`.
fn bind_dependency(
    root: &SessionRoot,
    namespace: &Namespace,
    dep_name: &str,
    flag: &str,
) -> anyhow::Result<(DependencyBinding, tendr::model::meta::Meta)> {
    let session_name = SessionName::new(dep_name)?;
    let dep_session = session::open(root, namespace, &session_name)?
        .ok_or_else(|| anyhow::anyhow!("{flag}: session not found: {dep_name}"))?;
    let dep_meta = session::read_meta(&dep_session)?;
    let binding = DependencyBinding {
        session: session_name,
        run_id: dep_meta.run_id(),
    };
    Ok((binding, dep_meta))
}

/// Split a `--env` entry into its key and value. The rule `start` applies
/// at launch, and the remote frame before anything runs.
pub(crate) fn parse_env_entry(entry: &str) -> anyhow::Result<(&str, &str)> {
    let (key, value) = entry
        .split_once('=')
        .with_context(|| format!("invalid --env format: expected KEY=VALUE, got: {entry}"))?;
    anyhow::ensure!(
        !key.is_empty(),
        "invalid --env format: key cannot be empty, got: {entry}"
    );
    Ok((key, value))
}

/// Check a `--unset-env` name, as [`parse_env_entry`] checks `--env`.
pub(crate) fn check_unset_env_name(name: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !name.is_empty(),
        "invalid --unset-env: name cannot be empty"
    );
    anyhow::ensure!(
        !name.contains('='),
        "invalid --unset-env: name cannot contain '=', got: {name}"
    );
    Ok(())
}

/// Handle `--replace`: kill any existing session and remove its directory.
/// Returns `Some(next_generation)` when an existing session was replaced,
/// `None` when no session existed or only an orphan was cleaned.
fn handle_replace(
    root: &SessionRoot,
    namespace: &Namespace,
    session_name: &SessionName,
) -> anyhow::Result<Option<tendr::model::ids::Generation>> {
    let session_path = root
        .path()
        .join(namespace.as_str())
        .join(session_name.as_str());
    if session_path.exists() {
        // A starting run is replaced like any other, once it is recorded.
        if let Ok(dir) = session::open_raw(root, namespace, session_name) {
            super::kill::await_record(&dir, session_name.as_str(), "start --replace")?;
        }
        if !session_path.join("meta.json").exists() {
            // Orphan dir -- just clean up, no generation to read
            super::status::cleanup_orphan_dir(root, namespace, session_name)?;
        } else if let Some(existing) = session::open(root, namespace, session_name)? {
            let existing_meta = session::read_meta(&existing)?;
            let prev_generation = existing_meta.generation();

            if !existing_meta.status().is_terminal() {
                // Kill the child
                if let Some(child) = existing_meta.status().child() {
                    let _ = Current::kill_orphan(child, true);
                }
            }
            // Wait for the sidecar to write terminal state AND release the lock,
            // also when meta is already terminal: the sidecar writes it just
            // before releasing, and on Windows a directory it still holds open
            // cannot be removed (#91).
            //
            // The run is final at its terminal state, but a PTY run's sidecar
            // holds the lock for as long as it closes the recording, which on a
            // slow disk can take the recorder's close cap. A replacement does
            // not wait for that: the old session is removed whole, recording
            // included. Once the replacer has seen the session held for the
            // release grace after a terminal state with a recording, the
            // sidecar is closing it, and is killed.
            let within = replace_wait();
            let deadline = std::time::Instant::now() + within;
            let name = session_name.as_str();
            let mut closing_since = None;
            let mut sidecar_stopped = false;
            loop {
                if let Ok(m) = session::read_meta(&existing) {
                    let terminal = m.status().is_terminal();
                    let step = replace_step(
                        terminal,
                        terminal && session::is_locked(&existing).unwrap_or(true),
                        m.has_recording(),
                        &mut closing_since,
                        std::time::Instant::now(),
                        session::release_grace(),
                        sidecar_stopped,
                        || session::is_locked(&existing).unwrap_or(false),
                    );
                    match step {
                        ReplaceStep::Remove => break, // Terminal + unlocked: safe to remove
                        ReplaceStep::StopSidecar => {
                            // A sidecar already gone or recycled needs no stop.
                            let _ = Current::kill_orphan(m.sidecar(), true);
                            sidecar_stopped = true;
                        }
                        ReplaceStep::Wait => {}
                    }
                }
                if std::time::Instant::now() >= deadline {
                    anyhow::bail!(
                        "replace timed out: old sidecar for {name} did not exit within {}s",
                        within.as_secs()
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            // Safe to remove -- sidecar has exited or timed out
            session::remove(&existing)?;
            return Ok(Some(prev_generation.next()));
        }
    }
    Ok(None)
}

/// What `start --replace` does next about the old session.
#[derive(Debug, PartialEq, Eq)]
enum ReplaceStep {
    /// The run ended and nothing holds the session: remove it.
    Remove,
    /// Check again shortly.
    Wait,
    /// A sidecar has held an ended run's session, with a recording, for the
    /// release grace: it is closing the recording. Stop it.
    StopSidecar,
}

/// The decision of [`handle_replace`]'s wait, from what it just saw, apart
/// from how it sees it, so it holds on every platform.
///
/// `closing_since` is when the session was first seen held by a sidecar after
/// the run ended, with a recording; it is set here. A sidecar is stopped only
/// once, and only if `still_locked`, a probe made just before the stop, shows
/// it has not released the session since: one that has is running its hooks.
#[allow(clippy::too_many_arguments)] // one decision's inputs
fn replace_step(
    terminal: bool,
    locked: bool,
    has_recording: bool,
    closing_since: &mut Option<std::time::Instant>,
    now: std::time::Instant,
    grace: std::time::Duration,
    already_stopped: bool,
    still_locked: impl FnOnce() -> bool,
) -> ReplaceStep {
    if !terminal {
        return ReplaceStep::Wait;
    }
    if !locked {
        return ReplaceStep::Remove;
    }
    if !has_recording || already_stopped {
        return ReplaceStep::Wait;
    }
    let since = *closing_since.get_or_insert(now);
    if now.saturating_duration_since(since) >= grace && still_locked() {
        ReplaceStep::StopSidecar
    } else {
        ReplaceStep::Wait
    }
}

/// How long `start --replace` waits for the old sidecar to record its end
/// and release the session.
const REPLACE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// [`REPLACE_WAIT`]. Debug builds accept `TENDR_TEST_REPLACE_WAIT_MS` so
/// tests can hold the old session past it however slow the machine.
fn replace_wait() -> std::time::Duration {
    tendr::test_timer::or_env("TENDR_TEST_REPLACE_WAIT_MS", REPLACE_WAIT)
}

/// Handle `AlreadyExists` when creating a session.
///
/// Returns:
/// - `Ok(None)` if idempotent return was already printed (caller should `return Ok(())`)
/// - `Ok(Some(session))` if orphan was cleaned and session was re-created
/// - `Err` for conflicts, terminal state, or Starting state
fn try_idempotent_start(
    root: &SessionRoot,
    namespace: &Namespace,
    session_name: &SessionName,
    launch_spec: &LaunchSpec,
) -> anyhow::Result<Option<session::SessionDir>> {
    let session_path = root
        .path()
        .join(namespace.as_str())
        .join(session_name.as_str());
    let name = session_name.as_str();

    // Orphan dir check: no meta.json means sidecar crashed before writing
    // state, unless one still holds the session (starting: an error).
    if !session_path.join("meta.json").exists() {
        super::status::cleanup_orphan_dir(root, namespace, session_name)?;
        let session = session::create(root, namespace, session_name)?;
        return Ok(Some(session));
    }

    let existing = session::open(root, namespace, session_name)?
        .ok_or_else(|| anyhow::anyhow!("session exists but not openable"))?;
    let existing_meta = session::read_meta(&existing)?;

    if matches!(
        existing_meta.status(),
        tendr::model::state::RunStatus::Running { .. }
    ) {
        // Running -- check spec match for idempotent return
        if existing_meta.launch_spec_hash() == launch_spec.canonical_hash() {
            Ok(None)
        } else {
            anyhow::bail!(
                "session conflict: {name} is running with a different launch spec (use --replace to override)"
            );
        }
    } else if existing_meta.status().is_terminal() {
        anyhow::bail!(
            "session already exists in terminal state: {name} (use --replace to restart)"
        );
    } else if matches!(
        existing_meta.status(),
        tendr::model::state::RunStatus::Starting
    ) {
        // Starting state: sidecar may be in dependency wait or still initializing.
        if session::is_locked(&existing).unwrap_or(false) {
            // Sidecar alive — check spec match for idempotent return
            if existing_meta.launch_spec_hash() == launch_spec.canonical_hash() {
                Ok(None) // Idempotent
            } else {
                anyhow::bail!(
                    "session conflict: {name} is starting with a different launch spec (use --replace to override)"
                );
            }
        } else {
            // Starting + unlocked = orphan
            super::status::cleanup_orphan_dir(root, namespace, session_name)?;
            let session = session::create(root, namespace, session_name)?;
            Ok(Some(session))
        }
    } else {
        // Unreachable — all RunStatus variants covered above
        anyhow::bail!("session {name} is in unexpected state")
    }
}

/// Write launch spec, spawn sidecar, wait for readiness, return meta.
fn spawn_and_wait_ready_inner(
    session: &session::SessionDir,
    launch_spec: &LaunchSpec,
    environment: &SidecarEnvironment,
    lifetime: SessionLifetime,
) -> anyhow::Result<tendr::model::meta::Meta> {
    // Write launch spec for sidecar to read
    let spec_json = serde_json::to_string_pretty(launch_spec)?;
    std::fs::write(session.path().join("launch_spec.json"), &spec_json)?;

    // Create readiness pipe
    let (read_end, write_end) = Current::ready_channel()?;

    // Spawn detached sidecar
    let tendr_bin = std::env::current_exe()?;
    let sidecar_result = Current::spawn_sidecar(
        &tendr_bin,
        session.path(),
        &write_end,
        environment,
        lifetime,
    );

    // Close write end in parent -- we only read
    drop(write_end);

    if let Err(e) = sidecar_result {
        // Sidecar failed to spawn -- clean up session dir so start is retryable
        let _ = session::remove(session);
        anyhow::bail!("failed to spawn sidecar: {e}");
    }

    // Block until sidecar signals readiness
    let signal = match Current::read_ready_signal(read_end) {
        Ok(s) => s,
        Err(e) => {
            cleanup_failed_start(session);
            anyhow::bail!("sidecar startup failed: {e}");
        }
    };

    if signal.starts_with("ERROR:") {
        let err_msg = signal.trim_start_matches("ERROR:").trim();
        cleanup_failed_start(session);
        anyhow::bail!("sidecar failed: {err_msg}");
    }

    // Sidecar sends "OK:<json>\n" -- parse the meta snapshot directly from pipe.
    let meta_json = signal
        .strip_prefix("OK:")
        .ok_or_else(|| anyhow::anyhow!("unexpected readiness signal: {signal}"))?
        .trim();

    let meta: tendr::model::meta::Meta = serde_json::from_str(meta_json)?;
    Ok(meta)
}

/// A lost readiness reply does not undo a published run. Its child may already
/// have exited and retired child_pid, while meta and history remain recoverable.
fn cleanup_failed_start(session: &session::SessionDir) {
    if matches!(session.meta_path().try_exists(), Ok(false))
        && matches!(session.path().join("child_pid").try_exists(), Ok(false))
    {
        let _ = session::remove(session);
    }
}

/// Infer exec target from argv[0] when --exec-target is not specified.
fn infer_exec_target(argv0: &str) -> ExecTarget {
    let name = std::path::Path::new(argv0)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(argv0);
    let lower = name.to_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    match stem {
        "bash" | "sh" | "zsh" | "dash" | "ash" => ExecTarget::PosixShell,
        "pwsh" | "powershell" => ExecTarget::PowerShell,
        "python" | "python3" | "ipython" | "py" => ExecTarget::PythonRepl,
        "duckdb" => ExecTarget::DuckDb,
        _ => ExecTarget::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU32;
    use tendr::model::ids::{EpochTimestamp, Generation, ProcessIdentity, RunId};
    use tendr::model::meta::Meta;
    use tendr::model::state::ExitReason;

    #[test]
    fn failed_readiness_preserves_published_terminal_run() {
        let home = tempfile::tempdir().unwrap();
        let root = SessionRoot::new(home.path().to_path_buf());
        let name = SessionName::new("finished").unwrap();
        let dir = session::create(&root, &Namespace::default_namespace(), &name).unwrap();
        let identity = ProcessIdentity {
            pid: NonZeroU32::new(100).unwrap(),
            start_time_ns: 1000,
        };
        let mut meta = Meta::new_starting(
            name,
            RunId::new(),
            Generation::first(),
            LaunchSpec::new(vec!["true".into()]).unwrap(),
            identity,
            EpochTimestamp::now(),
        );
        meta.transition_running(identity).unwrap();
        meta.transition_exited(ExitReason::ExitedOk, EpochTimestamp::now())
            .unwrap();
        session::write_meta_atomic(&dir, &meta).unwrap();
        std::fs::write(dir.path().join("output.log"), b"finished\n").unwrap();

        // The sidecar retires child_pid before the start client handles EOF.
        cleanup_failed_start(&dir);

        let saved = session::read_meta(&dir).expect("published run survives lost readiness");
        assert_eq!(saved.run_id(), meta.run_id());
        assert_eq!(saved.status(), meta.status());
        assert_eq!(
            std::fs::read(dir.path().join("output.log")).unwrap(),
            b"finished\n"
        );
    }

    const GRACE: std::time::Duration = std::time::Duration::from_secs(2);

    /// `replace_step` for a session seen at `now`; `still_locked` is the
    /// re-probe's answer, and whether it was asked comes back with the step.
    #[allow(clippy::too_many_arguments)]
    fn step(
        (terminal, locked, has_recording): (bool, bool, bool),
        closing_since: &mut Option<std::time::Instant>,
        now: std::time::Instant,
        already_stopped: bool,
        still_locked: bool,
    ) -> (ReplaceStep, bool) {
        let probed = std::cell::Cell::new(false);
        let step = replace_step(
            terminal,
            locked,
            has_recording,
            closing_since,
            now,
            GRACE,
            already_stopped,
            || {
                probed.set(true);
                still_locked
            },
        );
        (step, probed.get())
    }

    #[test]
    fn a_run_that_has_not_ended_is_waited_for() {
        let now = std::time::Instant::now();
        let mut since = None;
        assert_eq!(
            step((false, true, true), &mut since, now, false, true),
            (ReplaceStep::Wait, false)
        );
        assert_eq!(since, None, "no close is under way");
    }

    #[test]
    fn an_ended_run_nobody_holds_is_removed_whatever_its_recording() {
        let now = std::time::Instant::now();
        for has_recording in [false, true] {
            let mut since = None;
            assert_eq!(
                step((true, false, has_recording), &mut since, now, false, true),
                (ReplaceStep::Remove, false)
            );
        }
    }

    #[test]
    fn an_ended_run_held_without_a_recording_is_waited_for_however_long() {
        let now = std::time::Instant::now();
        let mut since = None;
        assert_eq!(
            step(
                (true, true, false),
                &mut since,
                now + GRACE * 100,
                false,
                true
            ),
            (ReplaceStep::Wait, false),
            "a pipe run's sidecar is never stopped"
        );
    }

    #[test]
    fn a_close_is_given_the_grace_before_its_sidecar_is_stopped() {
        let start = std::time::Instant::now();
        let mut since = None;
        assert_eq!(
            step((true, true, true), &mut since, start, false, true),
            (ReplaceStep::Wait, false)
        );
        assert_eq!(since, Some(start), "the close is first seen now");
        let almost = start + GRACE - std::time::Duration::from_millis(1);
        assert_eq!(
            step((true, true, true), &mut since, almost, false, true),
            (ReplaceStep::Wait, false)
        );
        assert_eq!(since, Some(start), "the first sight is kept");
        assert_eq!(
            step((true, true, true), &mut since, start + GRACE, false, true),
            (ReplaceStep::StopSidecar, true),
            "stopped after the grace, once the lock is probed again"
        );
    }

    #[test]
    fn a_sidecar_that_released_since_the_grace_ran_out_is_not_stopped() {
        let start = std::time::Instant::now();
        let mut since = Some(start);
        assert_eq!(
            step(
                (true, true, true),
                &mut since,
                start + GRACE * 2,
                false,
                false
            ),
            (ReplaceStep::Wait, true),
            "the probe found it released: it is running its hooks"
        );
    }

    #[test]
    fn a_sidecar_already_stopped_is_not_stopped_again() {
        let start = std::time::Instant::now();
        let mut since = Some(start);
        assert_eq!(
            step(
                (true, true, true),
                &mut since,
                start + GRACE * 2,
                true,
                true
            ),
            (ReplaceStep::Wait, false)
        );
    }
}
