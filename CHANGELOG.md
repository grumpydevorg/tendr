# Changelog

## v0.9.1 — Sidecar and recording lifecycle fixes

### Changed

- **A viewer's end now implies the run's end is recorded.** A PTY session ends
  its viewers (their last output and end notice) after it writes the run's
  terminal event and meta, not before, so `tendr attach …; tendr status` or
  `tendr export` right after a viewer exits no longer finds the run still
  `Running`. The terminal write is retried once. If it still fails, the
  a viewer that keeps reading still gets all of the run's output, its last
  bytes included, within the 2 s flush, but no end of it, and is cut off, as
  a lost sidecar's is: a watcher exits 84, while a controller's attach still
  exits 0, as after a lost sidecar. New connections are refused from the moment the
  run starts to end. The run's recording may still be closing; `export` waits
  for that.
- **A PTY run's terminal `meta.json` no longer means its recording is
  final.** The sidecar now closes the recording after it writes the run's
  terminal event and terminal meta, not before, still holding the session
  lock, and then writes the recording's end (`Complete`, or `Stopped` with
  its sequences) in a second meta write. Until then a run that has ended
  shows `pty.recording.state: Recording`, and with the session lock held
  that means the recording is closing, which on a slow disk can take up to
  30 s. Anything that read a PTY run's recording as final the moment its
  run was terminal must now wait for `Complete` or `Stopped`. The event log
  is unchanged: the terminal event is still the run's last, and a recording
  that stops in its close has no `recording.stopped` event, only `meta.json`.
- `kill` and `wait` return when the run has ended, not when its recording
  has closed, and `start --replace` no longer waits for a recording close:
  once it has seen the old sidecar hold the session for 2 s with the run ended and
  a recording, it stops that sidecar and replaces the session (the old sidecar's
  `--on-exit` hooks are skipped or cut short then).
- `tendr export` of a recording whose run has ended but is still being
  closed waits for the close (up to 35 s), then exports it, and exits 1
  saying the recording is still closing if that wait runs out.
- A sidecar that dies while closing the recording leaves the run as it
  ended and the recording `Recording` with no lock held. The first of
  `status`, `kill`, `export` or `prune` to see that marks the recording
  `Stopped` with reason `sidecar_lost`, in `meta.json` only (also `wait`, foreground
  `run`, and `prune` for a recording it deletes). Healing a run from its terminal
  event marks the recording `sidecar_lost` too, where it marked `end_unrecorded`,
  which is no longer written (it still reads); so a 0.9.0 sidecar that died in
  the write-ahead window is now labelled `sidecar_lost`.
- Foreground `run` waits for the close (up to 35 s), as `export` does, since its
  sidecar may not outlive it. `wait` and `kill` still wait the 2 s release grace
  and then return without a warning while a recording is closing. A recording
  that stopped during the run gets its `last_synced_sequence` in the second write.
- Read a PTY run's state through `tendr status`, not raw `meta.json`: `Recording`
  on an ended run is a close in progress or, with no lock held, a lost sidecar
  that the next `tendr` reader settles. With a 0.9.0 client against a new sidecar,
  `export` can export an unclosed recording and `--replace` can time out on a long
  close.

### Fixed

- **A slow disk no longer loses a PTY recording's tail at the end of a
  run.** When the run ended, the recording waited a fixed 5 s for storage to
  write and sync what was queued, and declared it `stalled` if storage was
  not done, even when it was working and only slow, as a network volume can
  be. It now waits while any append or sync keeps
  completing, and declares `stalled` when none completes for 5 s, or when
  closing has taken 30 s in all.

## v0.9.0 — Windows PTY sessions and attach

### Added

- **Windows: `--pty` sessions and `attach` on a Windows host.** A PTY
  session runs its child under a pseudoconsole (ConPTY), and `attach`,
  `push` and `attach --host` reach it over an owner-only named pipe, with
  the same frames and exit codes as on Unix. Resizes reach the child,
  Ctrl-C reaches it as a console Ctrl-C, and a stop closes its console
  first. The run is recorded as on Unix, and `tendr export` writes it as
  asciicast. Over `--host` this needs a remote `tendr` 0.9.0 or newer.

### Changed

- **Windows: `start` over SSH fails when the session could not outlive the
  connection.** Inside a job that forbids breakaway, as an SSH connection's
  job may, the sidecar stayed in that job and could die with the
  connection after `start` had reported success. `start` now exits 1 and
  says why, and `start --replace` leaves the running session alone. tendr
  knows it runs over SSH by `SSH_CONNECTION`, which every process started
  from an SSH login inherits. A foreground `run` is not refused: it lasts
  as long as its caller anyway. A run's own job lets nothing leave, so a
  `tendr start` inside a run started over SSH is refused too, and says the
  session would end with the run, unless the run was started with
  `--env-mode clean` without `--pass-env SSH_CONNECTION`. Outside SSH
  (Cargo, an IDE, a run), the session stays in such a job as before. Over
  `--host` this needs a remote `tendr` 0.9.0 or newer; 0.8.0 and older
  start the session inside the job.

### Fixed

- **Windows: a stop reaches what a child starts at once.** The child was
  started and then put in its Job Object, so a process it started in that
  moment could land outside the job, where no stop reached it. The child
  now starts suspended, is put in the job, and only then runs.
- **Windows: `kill` without a working sidecar stops the whole run, gently
  first.** It used to terminate the child alone. It now finds the run by
  its Job Object (or, from another Windows session, such as an SSH login
  for a desktop's run, by the child's process tree), sends CTRL_BREAK,
  waits up to 5 s and ends what is left. It still refuses a PID that now
  names another process.
- **Windows: a batch script whose path holds `^` or `%` is refused.** cmd
  would expand them in the script's own path, which cannot be escaped, so
  the start fails with an error, as upstream std does after 1.100.
- A lost startup readiness reply no longer deletes an already-published run
  after its child exits. Metadata and output history survive even when the
  sidecar has already retired the child breadcrumb.

## v0.8.0 — explicit standalone launches

### Added

- **Clean launch environments:** `start` and `run` accept
  `--env-mode inherit|clean` and repeatable `--pass-env NAME`. Clean mode
  selects a platform baseline before the sidecar starts, and passed values
  remain ephemeral: metadata and launch identity contain only mode/names.
  Missing variables are usage errors before replacement; remote values
  resolve on the remote host, under frame version 3 so older readers reject
  rather than ignore the policy. Inherited mode remains the default.
- **`tendr export <path> --format asciicast` writes a PTY recording as
  asciicast v2**, without opening a terminal. Output, recorded input and
  applied resizes are preserved; split UTF-8 characters are joined, while
  corruption and invalid UTF-8 are refused before writing a partial export.
- **`tendr start --pty --record-input` records typed input too, and
  `--no-record` records nothing.** Input written to the terminal, by an
  attach or a `push`, becomes `INPUT` records ahead of the echo it causes.
  Over `--host` both need the remote `tendr` to be 0.8.0 or newer; an older
  one refuses the request (exit 2) instead of ignoring the option.
- **`tendr prune --recordings-older-than <duration>` and
  `--recordings-max <size>` delete old PTY recordings.** Only finished
  runs' recordings go, oldest first for the cap, and each one deleted is
  reported; the sessions stay, and `status` shows when the recording was
  deleted. Nothing expires unless you run it.
- **Event logs start a new segment every 64 MiB.** A session's
  `events/*.jsonl` grew in one file for as long as the session existed. Once
  the newest segment reaches 64 MiB, the next append starts a new one that
  opens with a `segment.opened` event naming the full segment. Segments
  are never renamed and are kept until the session is pruned, so cursors
  taken before a rotation stay valid, and `events`, `events --follow`,
  `watch` and `query` read across them. Mixed versions: an older `tendr`
  writing into the same session appends to the newest segment and never
  starts one, which is harmless.
- **`prune --older-than` sweeps `~/.tendr/lost+found` and
  `~/.tendr/callbacks`.** Both grew for ever. With `--older-than <d>`, prune
  now also removes lost+found events stamped more than `<d>` ago and
  `--on-exit` result files written more than `<d>` ago, only in
  `--namespace` when one is given, and reports them as `lost_found_removed`
  and `callbacks_removed` in its summary line (their bytes count in
  `bytes_reclaimed`). The lost+found rewrite holds the lock appenders now
  take before opening the file, so a concurrent `emit` never loses an event;
  an `emit` from an older `tendr` takes the lock after opening and can.
- **A reconnected `attach --host` says how much of your typing arrived.**
  After a dropped link you could not tell whether the last thing you typed
  reached the program. As it reconnects, tendr now says how many of the
  bytes it sent before the drop reached the session and how many did not,
  and repeats it when the attach ends. Those that did not are never sent
  again: keystrokes that arrive late to a program that has moved on can do
  harm. This is attach protocol version 4, and needs 0.8.0 or newer on both
  hosts and a session started by 0.8.0; with an older remote or session
  the attach reconnects as before and says nothing of the input.
- **`start` can say when a server is ready, and `wait --ready` waits for
  it.** A server is `Running` as soon as it spawns, so agents polled
  `tendr log` or `curl` in loops of their own, and one stuck before it
  listened looked healthy. Give `start` one condition:
  `--ready-when-output <regex>` (a line of its output, stdout or stderr, or
  for a PTY session the terminal's, matches) or `--ready-when-port <port>`
  (a TCP connection to that port on the session's host succeeds), and
  optionally `--ready-within <duration>`. The sidecar checks it, so it works
  detached and over `--host`, and records a `run.ready` event and
  `meta.json` `ready` with the time; past the deadline it records
  `run.ready_missed` and leaves the child running. `tendr wait --ready`
  returns 0 once the sessions are ready and 43 if one missed its deadline or
  ended first, and `start --after-ready <session>` starts a client once its
  server is ready, failing as a failed dependency (4) if it will not be.
  Over `--host` these need 0.8.0 on the remote host: such a request goes as
  remote frame version 2 (or 3 with environment policy), which an older
  remote refuses (exit 2) rather than ignoring the flags. Requests without
  versioned features still use version 1.

- **`tendr events --follow` can end on a match.** `--max-count N` exits 0
  once N events are printed, `--timeout <duration>` exits 124 if it passes
  first, and `--data key=value` keeps only events whose data has that
  top-level field. A caller can now wait for an application-defined event
  with one command and a deadline, where a follow piped into `grep -m1`
  never ended while the producer was silent. `--data` cannot match the
  fields of a payload over 16 KiB: project payloads with `jq` first.
- **`tendr guide events`** documents generic published-event waiting,
  correlation, replay, deadlines and trust limits without prescribing an
  interactive agent's hooks or permission workflow.
- **`tendr start --log-delimiter newline-or-cr` logs progress updates as they
  happen.** A pipe session's child that redraws a progress meter with carriage
  returns (`rsync --info=progress2`) showed nothing in `output.log` until it
  wrote a newline or exited, which looked like a hang. With the new option a
  carriage return ends a record at once (`"terminator": "cr"`); CRLF stays one
  record. Every update is stored, and `tendr log` and `events --include-logs`
  show only the last of each run unless given `--all-updates`; `log -f`,
  `watch --logs` and `events --follow` show every update. Works on Windows
  pipes too. Over `--host` it needs the remote at 0.8.0; an older one refuses
  the request (exit 2) instead of starting without it. The default stays
  `newline`.
- **`tendr status` says what a pipe session's reader is holding.**
  `pipe_reader.pending_partial_bytes` counts output waiting for a newline and
  `last_record_age_s` the time since the last record, so a child buffering
  progress is told apart from a silent one. `live` turns false, and the values
  stop changing, once capture ends or the sidecar is gone. See `tendr guide
  pty`.

### Changed

- **Foreground execution is explicit:** `tendr run <name> -- <command>
  [args]` shares all launch options and the launch path with `start`, streams
  output and returns the child's code. Script directives, interpreter/name
  inference and the script-specific launch flags are removed.
- **Lifecycle watch reads persisted event history only.** The metadata-diff
  fallback is removed; missing or unusable history produces an actionable
  error. Logs-only and annotations-only views remain available.
- **Recording playback is external.** The built-in player, geometry prompts,
  playback timing and playback command are removed; recording, export,
  retention and generic live attach remain.
- **Harness, Herdr Core and tendr have explicit ownership boundaries.**
  The harness owns task policy, hc hosts interactive agent terminals, and
  tendr is the primary supervisor of its work processes and durable records.
  `guide herdr` replaces the old pane/session notification recipe with this
  contract and the measured hc cleanup-scope limit: detached tendr work
  started inside hc must not be assumed to survive its terminal. No implicit
  scope-metadata removal is added. Generic PTY, event and arbitrary-executable
  support remain; the vendor-specific agent-turn tutorial and its topic go.
- **PowerShell `exec` keeps variables and functions between calls.** Each
  `exec` ran its code in a scope of its own, so `$x = 42` or
  `function f {}` was gone by the next call unless written as `$global:`.
  The code now runs in the session's own scope, as if typed at its prompt,
  under both Windows PowerShell 5.1 and pwsh 7, and the frame removes its
  own variables afterwards. The PowerShell frame also exports
  `TENDR_BLOCK_ID` while the code runs, as the POSIX shell frame does, so a
  `tendr emit` inside it chains to the exec. Over `--host` this needs the
  remote `tendr` to be 0.8.0 or later.
- **`output.log` rotates at 64 MiB and keeps the newest four files.** A
  session's log grew without limit for as long as the session existed. It
  now rotates into `output.log.<n>` and keeps about 256 MiB per session;
  `log` (`--since`, `--tail`, `-f`), `watch --logs`, `events --include-logs`
  and `exec` read across the rotated files, and a follower keeps its place.
- **No `output.log` record holds more than 16 KiB.** A stretch of output
  without a terminator was held in the sidecar's memory until one came, with
  no limit, and landed as one record too large for `--tail` or a JSON reader.
  It is now logged in records of at most 16 KiB marked
  `"terminator": "fragment"`, cut between characters, whose contents join to
  the original; a record cut short by the stream's end is marked `"eof"`.
  Line-feed records are unchanged.

### Fixed

- **Commands no longer miss or delete a run that is still starting, once
  its sidecar holds the session.** A sidecar holds its session before it
  records the run, until the child is spawned. The window is widest on
  Windows, where starting a process is slow. Commands that landed in it,
  for example right after interrupting `tendr run` or `tendr start` while
  it waited for the run to start, went wrong in two ways:
  - `kill` failed with "meta.json not found", and the run started anyway.
    `kill` and `start --replace` now say the run is starting, wait for the
    sidecar to record it (up to 11 s), and then stop or replace it. Past
    that, they fail with "still starting".
  - A second `start`, or `status`, took the session for an orphan: it
    killed the child and deleted the directory under the live sidecar, so
    two sidecars could end up sharing one session path. They now leave the
    session alone and fail with "session … is starting".

  A client interrupted before its sidecar took the session still leaves a
  directory that looks orphaned, and those commands still treat it as one.
- **A `start` no longer fails with "session is locked" because another
  command looked at the session.** `status`, `kill`, `start` and `prune`
  check whether a sidecar is alive by taking the session lock for a moment.
  One landing just as a new sidecar took the lock made that sidecar give up.
  The sidecar now retries for up to 100 ms.

## v0.7.2 — attach, push and exec fixes

No protocol change: works with 0.7.1, 0.7.0, 0.6.0 and 0.5.0 exactly as 0.7.1
does.

### Fixed

- **Keystrokes typed with the detach escape reach the session.** Text that
  arrived in the same keyboard read as `Ctrl-\ d` was lost: the detach was
  sent ahead of it, and the session dropped any input it had not yet written
  as the attach left. The detach now goes after the keystrokes typed before
  it, and the session writes them before it lets go, waiting at most a
  second for a program that is not reading. Over `--host` this needs the
  remote `tendr`, and the session, to be this version too; an older one
  still drops them.
- **`prune` no longer hangs on a live attach socket with a full backlog.**
  To tell an orphaned socket from a live one, `prune` connects to it, and on
  Linux a blocking connect to a listener whose backlog is full waits until
  the listener accepts, which a listener no session names may never do (for
  example, a session directory removed by hand under a running sidecar).
  The connect is now nonblocking: on Linux a full backlog counts as
  listening, and the socket is kept. (macOS refuses a connect to a full
  backlog, so there such a socket is still removed, as before.)
- **A `push` taken over after its last frame reports at once.** It no
  longer waits for its end of input to be served behind the new holder's
  input, which a PTY the child is not reading could hold up indefinitely:
  a superseded push has nothing left to release.
- **A DuckDB exec no longer misses an error on a loaded machine.** DuckDB's
  error and the exec's sentinel come through different pipes, and `exec`
  waited only 100 ms past the sentinel for the error, so on a busy machine
  a failed statement could be reported as a success. The DuckDB frame now
  ends its stderr with a marker, as the shell frame does, and `exec` waits
  for both: the marker for as long as it takes, up to `--timeout`, since no
  SQL can redirect DuckDB's stderr. A DuckDB started with `-safe` cannot
  print the marker: there `exec` waits a second after the sentinel instead,
  so each exec takes a second longer.
- **A slow session no longer fails an attach or push with exit 80.** The
  client gave a session 10 s to answer its hello, so a sidecar slowed by
  load could fail it as if it spoke another protocol. Now only a session
  started by a `tendr` older than 0.4.0, which never answers, gets that
  deadline; any other is waited for until it answers or closes the
  connection. So a session that is alive but not answering (stopped, or
  wedged) now holds the attach or push until it is interrupted, where 0.7.1
  failed it with 80 after 10 s.

## v0.7.1 — attach fixes

No protocol change: works with 0.7.0, 0.6.0 and 0.5.0 exactly as 0.7.0 does.

### Fixed

- **An attach shows all of a session's last output before it ends.** When
  the session ended a connection, `attach` could end before the last of its
  output reached the terminal, if a keystroke or resize found the session's
  side already closed: a controlling `attach --host` whose remote answered
  and exited at once lost the end of that output, and so could a local
  attach whose run ended while the terminal was slow. Now the attach acts on
  the session's end only once everything it was sent is on the terminal,
  whether it then exits with the remote's code, reconnects, or reports a
  takeover. The escape and the signals still leave at once.
- **A watcher's read-only note no longer stays on screen after it leaves.**
  `tendr: read-only attach; typed input is dropped` is now part of the
  status line: it stays while attached, comes back after a reconnect, and
  its row is erased when the attach ends. Output that scrolled the note up
  is not followed: the row erased is then the session's latest line.
- **A paste over 4 KiB reaches the session whole.** On Linux, a paste that
  arrived faster than `attach` read it could stop after its first 4,096
  bytes, with the rest held until the next keystroke: the client read the
  keyboard through a buffer its wait for input could not see. It now reads
  the terminal directly. (A macOS terminal read returns at most about 1 KiB,
  so it never filled that buffer.)
- **The Nix package builds on macOS again.** Building it runs the test
  suite, which at 0.7.0 failed in the macOS sandbox: one test needed `lsof`,
  which the sandbox lacked, and two judged whether a process was alive from
  `ps`, which a `ps` without setuid answers there with no state. The package
  now brings `lsof`, and the tests ask the kernel.

## v0.7.0 — read-only viewers, Windows console attach

Works with 0.6.0 and 0.5.0 in both directions over `--host` for everything
those versions do: an attach to a session started by an older `tendr` steps
down to the attach protocol that session speaks. Watching (`--read-only`)
needs 0.7.0 on both hosts and a session started by 0.7.0; anything older
refuses it with 80, or 81 when an older remote finds someone attached, and
never attaches it. Reconnecting still needs 0.6.0 on the remote and for the
session. `tendr guide remote` lists each minimum.

### Added

- **`attach --read-only` watches a PTY session without control.** Up to
  eight read-only viewers can watch a session beside whoever holds its
  terminal, a human included. Keystrokes are dropped, with one note at the
  first; `Ctrl-\ d` detaches. A watcher sends no window size, so a
  full-screen program shows nothing new until it redraws, at the
  controlling terminal's size. A takeover leaves watchers attached, and
  watching never changes who holds the terminal. A session started by an
  older `tendr` refuses it (80).
- **Windows clients attach over the attach bridge.** `tendr --host <host>
  attach` from Windows now keeps the console on your machine, as from macOS
  and Linux: raw input, window resizes, the detach escape, mouse reporting,
  the status line, and reconnecting after a dropped connection. It needs
  Windows Terminal or a conhost window on Windows 10 1809 or later; a
  console without virtual terminal support ("Use legacy console") and
  mintty are refused before ssh starts. Closing the console window,
  Ctrl-Break, or a Ctrl-C event another program raises, ends it with exit
  1, even when it ended ssh too; Ctrl-C typed at the keyboard goes to the
  session. ssh.exe ended by Windows (an NTSTATUS exit such as `0xC000013A`)
  or killed (exit 1 without the remote's exit code) is a dropped connection,
  and the attach reconnects. The remote host needs the attach bridge (0.5.0
  or newer; 0.6.0 to reconnect).

- **`attach --read-only` streams to a pipe.** With no terminal, it writes
  the session's output to stdout and every notice to stderr, never reads
  stdin, and exits 0 when the run ends, 84 when cut off, and 1 when its
  reader goes away, so an agent can watch a PTY session live.

- **`attach --host --read-only` watches a remote session, and reconnects.**
  A dropped connection resumes where the watcher stopped, with no gap and
  no duplicate, and never touches who holds the terminal. Without a
  terminal it streams to stdout as locally, with the reconnect's status on
  stderr, and exits 0 when the run ends or 84 when the session cut it off.
  An older remote `tendr` or session refuses it (80, or 81 when an old
  remote's own check finds a human attached), and never attaches it.

### Changed

- **`attach --host` from Windows takes any session name.** The `ssh -t`
  path it used, and with it the rule that its session and namespace be
  plain names (exit 2 otherwise), is gone: names travel as data in the
  request, as from macOS and Linux.
- **Connections stalled before their hello no longer starve attaches.** A
  sidecar now admits at most five connections waiting for their hello,
  apart from the eight attaches, takeovers, resumes and pushes it serves: four
  stalled connections no longer stop an attach, and five refuse new ones for
  at most the 5 s hello deadline.

### Fixed

- **An `attach --host` answer is read even when the remote ends at once.**
  A remote that said hello, answered and exited before tendr looked (a
  session whose run ended just then, a resume answered gone with the last
  output) could be taken as a remote that ended without answering: exit 84,
  or its own code with the answer unread. tendr now reads the answer
  whenever the remote said hello.
- **A signal that also ends ssh leaves `attach --host` as a signal does.**
  SIGINT, SIGTERM or SIGHUP sent to the whole process group ends ssh too;
  the attach could report ssh's end, or the end of a reconnect that end
  started, instead of `attach ended by <signal>` with exit 1.
- **On Windows, `tendr query` no longer lends DuckDB your pipes.** DuckDB,
  and anything it started that outlived it, held all of the stdin, stdout
  and stderr tendr was given, as `ssh` did before 0.5.0: Windows hands a
  child every inheritable handle. `query --version` passed all three, and a
  query passed your stdin though tendr sends the SQL through a pipe of its
  own. tendr now starts DuckDB as it starts ssh, giving it only what it
  means to: its stdout and stderr for a query, all three for `--shell`.

- **A client behind when the run ends gets the run's last output.** The
  session closed every connection as soon as the run ended, so a client
  still behind, a pipe consumer of `attach --read-only` included, could miss
  the last bytes. It now sends every client everything first, waiting up to
  2 s for one that is slow to read.

- **`attach --read-only` cut off at the run's end exits 84, not 0.** A
  watcher still not reading the run's last output when the session stopped
  waiting for it (2 s) was cut off short, yet exited 0 because the run had
  ended. The session now tells each viewer where the run's output ends
  (attach protocol version 3), and a watcher exits 0 only once it has all
  of it; otherwise 84, saying on stderr how many bytes it had, locally with
  or without a terminal and over `--host`. A session or remote `tendr` from
  before this says nothing of the end: a watcher then goes by whether the
  run ended, as before.

- **`--host` states the oldest remote it works with.** The `--host` help
  and the guide said the remote `tendr` must be this version or newer, and
  a remote too old for the remote frame was told to upgrade to this
  version. Every `--host` command works with a remote from 0.5.0 on;
  reconnecting needs 0.6.0 on the remote and for the session, and watching
  needs 0.7.0 on both hosts and for the session. The guide's remote section
  now says so in one place, and the upgrade message names 0.5.0.

- **A watcher refused by an older remote says why.** A remote `tendr` from
  before 0.7.0 refuses `attach --read-only --host` in its own words: an
  internal error about the attach hello (80), or, when a human is attached,
  `session is already under human control (use --takeover to take it
  over)` (81), whose hint would take the terminal from that human. tendr
  now adds a line after either: that watching needs 0.7.0 or newer on the
  host and a session started by it, or that the remote is older than 0.7.0
  and cannot serve watchers, and `--takeover` would take the terminal from
  whoever holds it. The exit codes are unchanged.

## v0.6.0 — `attach --host` survives dropped connections

Works with 0.5.0 in both directions over `--host`: an attach between a 0.6.0
host and a 0.5.0 one uses attach protocol version 1 and does not reconnect.
Reconnecting needs 0.6.0 on both hosts and a session started by 0.6.0.

### Added

- **`attach --host` survives dropped connections.** When the link drops,
  tendr reconnects by itself, keeps your terminal as it was, and shows every
  byte of output it missed, once, as if nothing had happened; then the
  program redraws. A status line at the bottom says it is reconnecting, with
  ssh's latest error (such as its timeout) below it;
  what ssh says while you are attached never lands in the session's screen.
  It tries again after 1, 2, 4, 8 and 16 s, then every 30 s, until it gets
  through, the remote refuses, or you leave with `Ctrl-\ d` or a signal.
  Reconnects never prompt (`ssh -o BatchMode=yes`), and input is never
  resent: what you type while it reconnects is discarded. If more than the
  session's 32 MiB of output went by, a notice says how much you missed, and
  the terminal modes are reset and set again. It exits 81 if someone took
  the terminal meanwhile or the run ended. Both hosts must run this version.

### Changed

- **An attached viewer can now fall 32 MiB behind, up from 8 MiB**, before
  the sidecar disconnects it and it loses control.
- **The attach socket speaks protocol version 2 beside version 1.** A
  version 2 viewer is told where in the run's output it starts and gets each
  chunk with its byte offset. `attach --host` uses it when both hosts run
  this version, and falls back to version 1 for a 0.5.0 remote tendr or a
  session started by one, which do not reconnect. One new failure: `attach
  --host` exits 80 if the remote sends output that does not follow on from
  the last.
- **`--host` commands notice a dead link.** ssh now runs with
  `ServerAliveInterval=5` and `ServerAliveCountMax=3`, so a call whose
  network dies ends with ssh's failure within about 15 to 20 s instead of
  hanging. Over a shared ssh connection (`ControlMaster`) the master's
  checks apply instead.
- **`attach --host` makes its own ssh connection**, even where the ssh
  config shares one (`-o ControlMaster=no -o ControlPath=none`). Riding a
  master with `ServerAliveInterval 60`, it took 240 s to notice a dead link
  instead of 20.

## v0.5.0 — framed `--host`, NDJSON exec, attach bridge

Breaking over `--host`: a 0.5.0 client needs 0.5.0 or newer on the remote
host for every `--host` command, and for `attach` from macOS or Linux. An
older remote is named in the error, with the version to upgrade it to. A
timed-out `exec` now returns at its deadline (see Fixed).

### Security

- **`--host` no longer passes your values through the remote login shell.**
  Before, `start`, `status`, `list`, `log`, `push`, `kill`, `wait` and `watch`
  rebuilt their arguments into a POSIX-quoted command line for the remote
  shell. A Windows host whose ssh shell is `cmd.exe` or PowerShell does not
  honour POSIX quoting, so a session name, namespace, `--cwd`, `--env` value,
  `--on-exit` callback, child argument, `--boundary` label or `log --since`
  value such as `x&calc` could run a command there. Now the remote command
  line is always `tendr [--hello] --exit-trailer _remote`, and the request
  travels on ssh's stdin as a length-prefixed JSON frame, so values arrive as
  data on any shell. A `push` body follows the frame on the same stdin, byte
  for byte.
  The remote tendr checks a request before it does anything; one it refuses
  exits 2 with `tendr _remote:` and the reason. A `--cwd` that is not UTF-8
  is refused before `ssh` starts. `attach` from macOS or Linux travels the
  same way (below); from Windows it still needs `ssh -t`, so there it takes
  only plain names (`[A-Za-z][A-Za-z0-9_-]{0,254}`) and exits 2 on any other.
- **Exit codes survive a PowerShell login shell.** Windows PowerShell 5.1 and
  PowerShell 7 as the ssh login shell report any failure as ssh exit 1. The
  remote tendr now runs under `--exit-trailer`: it writes its exit code as
  its last stderr line, `tendr-exit <code>`, and the client exits with that
  code and does not show the line. This also tells a remote exit of 255 from
  ssh failing to connect, which ssh's own status cannot.
- **Compatibility.** A client from this version needs this version or newer
  on the remote host for every `--host` command, `exec` included: `exec`
  keeps its frame but now also runs under `--exit-trailer`. An older remote
  fails with clap's `unrecognized subcommand '_remote'`,
  `unexpected argument '--exit-trailer' found` or, older still,
  `unexpected argument '--hello' found`, and the client says to upgrade it.
  With `TENDR_SSH_CONNECT_TIMEOUT=0`, `exec`'s stderr is now relayed rather
  than inherited, so its interleaving with stdout is no longer exact. Older
  clients still work against a remote of this version. The printed fallback
  for a local-only command is now labelled `try (POSIX shell):`.

### Added

- **`attach --host` keeps your terminal local.** From macOS or Linux it now
  runs `ssh -T` with the same constant command line as every other `--host`
  command: the attach request travels in the frame, then the attach protocol
  runs over ssh's stdin and stdout, and the remote tendr bridges it to the
  session's attach socket. Raw mode, window resizes and the `Ctrl-\ d`
  escape run on your machine; the remote session still decides who holds
  the terminal and keeps the recording. Any session name works, the exit
  codes are those of a local attach (80, 81, 84, 85), and the connect
  deadline (exit 82) now covers `attach` too. A client whose terminal or
  connection stops reading no longer holds up its own detach or resize, nor
  another client's `--takeover`; once it reads again it exits 81. The remote
  tendr must be this version or newer. Windows clients still attach under
  `ssh -t` until they have a local console frontend.
- **`--unset-env NAME` removes an inherited variable from the child.** It is
  repeatable and works on `start` and `run`. An agent's shell exports `CI`,
  and Claude Code turns colour off for any `CI` value, even an empty one, so
  `--env CI=` cannot undo it. `--env` of the same name still sets it, and on
  `run` the flag also drops a `#tendr: env=` directive of that name. A PTY
  child started with `--unset-env TERM` gets `xterm-256color`. A spec without
  the flag hashes as before, so idempotent starts still match runs from older
  versions. Using it over `--host` needs this version on the remote host; a
  `run` over `--host` goes through the printed `ssh` fallback.
- **`--exec-target ndjson` drives a line-oriented JSON process.** `exec`
  takes one JSON object, adds a fresh string `id`, and writes it as one line
  to the child's stdin. The stdout line whose `id` matches is the result's
  `stdout`; every other stdout line seen meanwhile, such as a late reply to an
  `exec` that timed out, is listed in a new `unmatched` field. A new
  `request_id` field reports the `id` tendr added, even on a timeout, so a
  caller can cancel a timed-out request with the program's own cancel
  request. A reply with `"ok": false` or a non-null `error` exits 1. A
  request that is not one object, or that has its own `id`, exits 2 and
  sends nothing. A timed-out NDJSON `exec` exits 124 at once and the next
  one can start, since replies are matched by `id`. The target is never
  inferred and needs a pipe session (`--stdin`); `exec` refuses it on a PTY
  session. `tendr guide ndjson` covers it. Other targets' `exec` results are
  unchanged. Using it over `--host` needs this version on the remote host.

### Changed

- **`--timeout` now stops a run gracefully, like `kill`.** Before, it sent
  SIGKILL to the process group at once. Now a PTY run is hung up first and a
  pipe run gets SIGTERM, with SIGKILL after 5 s if the child is still alive.
  So a child can clean up, and a shell hangs up its background jobs. Claude
  Code and a shell cleaned up their children after a hangup but not after
  SIGKILL. A timed-out child can now exit up to about 6 s after the deadline.
  The run is still recorded as `TimedOut`, and the rest of the run is
  stopped after it (next entry).
- **A stop ends every process the run started.** Before, `kill`,
  `kill --force` and `--timeout` reached only the child's process group, and
  on a Linux VM
  ([`scripts/pty-vm`](scripts/pty-vm/README.md#what-survives-a-stop)) most of
  what an interactive shell or Claude Code had started survived: `setsid`,
  `nohup`, `(cmd &)` and `disown` jobs, a shell's jobs after SIGKILL, and
  Claude Code's tool shells, which run in
  sessions of their own. After stopping the child, the sidecar now finds the
  rest of the run. On Linux it adopts every process the run orphans, reaps
  them while the run lasts, and searches its descendants. On macOS it
  searches the same user's processes in the run's session, below the
  sidecar, or holding the run's terminal, listed before the child is
  signalled and again after. `kill` and `--timeout` send each SIGTERM and
  give it up to 1 s; then each one left is stopped and killed, at once for
  `kill --force`. The run's end is recorded after that, so a stopped PTY
  run no longer ends with a warning about processes still holding its
  terminal, and a stopped pipe run no longer waits for a process that holds
  its output. A tendr session started from inside the run is left running.
  A stop still cannot reach processes started through another manager
  (`systemd-run --user`, `at`, an already running `tmux` server) or
  anything left after the sidecar itself died, nor end a setuid program; a
  run warning names processes it could not end. On macOS it also misses a
  process that left the session, lost its parent and holds no terminal
  descriptor, such as `(setsid cmd >/dev/null 2>&1 &)`.

### Fixed

- **A timed-out `exec` returns at its deadline and no longer wedges the
  session silently.** Before, a POSIX shell, DuckDB, Python REPL or
  PowerShell `exec` that passed `--timeout` held the session's exec lock
  until the command finished, and returned only then. Any other `exec`
  meanwhile failed with a bare "another exec is already running on this
  session" (`(os error 33)` on Windows), and a command that never finished
  blocked the session until it was killed. An `exec` whose client was
  killed released the lock at once instead, so the next `exec` was sent
  into the busy shell and got the old command's output as its own.
  Now `exec` records its frame in the session dir before sending it, and a
  timed-out `exec` prints its result and exits 124 at the deadline. Until
  that frame finishes, a later `exec` sends nothing and fails (exit 1)
  naming the earlier exec's token, start time and command, and saying to
  wait or run `tendr kill`. Once it has finished, the next `exec` runs
  normally and gets only its own output. NDJSON sessions are unchanged.

- **On Windows, a ProxyCommand no longer holds your pipes after a `--host`
  call returns.** Windows hands a child every inheritable handle, so `ssh`,
  and anything it starts, held all of the stdin, stdout and stderr tendr was
  given, not just the ones tendr passed it. A ProxyCommand that outlived ssh
  kept, for example, a script reading tendr's stderr waiting until it
  exited. tendr now keeps its own stdio from being inherited and gives ssh
  only what it means to: stdout on every call, stdin too for
  `exec --frame-from-stdin`, and all three for `attach`. An ssh that lets its
  ProxyCommand inherit its own stdio still passes those on.

- **Windows PowerShell sessions no longer load pwsh 7's modules.** pwsh 7
  adds its own module directories to `PSModulePath`, so a `powershell`
  session started under pwsh 7 (a pwsh 7 prompt or ssh login shell) loaded
  pwsh 7's modules in place of Windows PowerShell's own. On Windows ARM64
  that usually lost the first line sent to the session: its first `exec`
  never ran, and the exec held the session's exec lock until the session
  ended, so every later `exec` failed with "another exec is already running".
  Tendr now removes pwsh 7's directories from a `powershell` child's
  `PSModulePath`, as pwsh 7 does when it starts `powershell.exe` itself.
  `--env PSModulePath=…` or `--unset-env PSModulePath` still decides.

- **On Windows, tendr works without `HOME`.** It needed `HOME` for its
  state root and for `skill install --global`, and failed with `HOME not
  set` where it was unset. Windows itself does not set `HOME` (Windows
  OpenSSH sessions do). With `HOME` unset it now uses `USERPROFILE`.

- **A PTY run healed from its terminal event no longer shows a live
  recording.** When a sidecar died after logging the run's end but before
  writing `meta.json`, reconciliation healed the run but left
  `pty.recording.state` as `Recording`. It now marks it `Stopped` with the
  new reason `end_unrecorded`: the recording on disk is complete, only its
  end was not written. No `recording.stopped` event is logged, since it
  would follow the run's terminal event.

- **A descriptor leaked into `tendr start` or `tendr run` no longer reaches
  the run.**
  exe.dev's init leaks two terminal masters into every SSH command, and tendr
  passed them on to the sidecar and the child, keeping those terminals open
  for the run's life. The sidecar now inherits only stdio and its ready pipe.
- **The attach socket's parent directory is checked too.** Before, only
  `~/.tendr/sockets` was checked. Another user who could write `~/.tendr`
  could rename `sockets/` away and make the owner's attach and next start
  fail. A PTY start now refuses a `~/.tendr` owned by another user. It removes
  group and other write permission from one the user owns, and records the
  change as a run warning.
- **Piping into a reader that exits early no longer panics.** `tendr status
  x | head -c1` crashed with "Broken pipe". Now `status`, `list`, `log`,
  `wait`, `kill`, `start`, `prune` and the other commands drop the rest of
  their output quietly and keep their exit code, as `events` and `watch`
  already did.
- **A socket bind failure no longer looks like a failed spawn.** When a PTY
  session's attach socket cannot be bound, the run still ends `SpawnFailed`,
  but its evidence is now `attach_socket_failed`, not `spawn_failed_syscall`.
  Nothing was spawned.
- **A lost sidecar no longer leaves its recording "Recording".** When
  reconciliation finds a PTY run's sidecar gone, it now marks the recording
  `Stopped` with reason `sidecar_lost` and logs `recording.stopped` before
  `run.sidecar_lost`.
- **Detaching gives your terminal back.** When you detach, or the attach ends
  for any other reason, `tendr attach` now turns off the terminal modes the
  session turned on: among them the alternate screen, mouse reports, focus
  events, bracketed paste, a hidden cursor, kitty keyboard flags and
  `modifyOtherKeys`. Before, after detaching from Claude Code in Ghostty,
  mouse moves typed escape sequences into the shell and `Ctrl-C` did not
  interrupt. Attaching turns the session's modes on again before any output,
  so a session started detached gets the mouse and keyboard modes it asked
  for. Works with older versions on either side.
- **Reattaching redraws the screen.** Claude Code draws nothing when a
  terminal reattaches at the size it already has, so the screen stayed blank
  or stale. `tendr attach` now asks for a repaint: the session is shrunk by
  one row and restored once its output goes quiet, both recorded as `REPAINT`
  resizes. An attach at a new size already redraws and gets no repaint. An
  older sidecar ignores the request.
- **A paste no longer detaches.** A bracketed paste containing `Ctrl-\ d`
  used to detach `tendr attach` mid-paste and lose the rest of it. While the
  program in the session has bracketed paste on, as shells and Claude Code
  do, bytes inside a paste are now sent to it as pasted.
- **A PTY run ends when its child does.** A process the child left in another
  session, such as a `setsid` job or a tool shell started by Claude Code or
  omp, kept the terminal open. On Linux the run then stayed `Running`, with
  the child an unreaped zombie, until that process exited. Now capture reads
  its output for at most 2 s after the child has exited, then the child's
  exit is recorded, with a run warning that names the pids still holding the
  terminal. The process is left running; its later writes to the terminal
  fail once the sidecar has exited.
- **`kill` no longer reports success for a run that did not end.** It used to
  print `kill_sent` and exit 0 when the run was still `Running`. Now it exits 1
  with an error. The same goes for a `Starting` run (waiting on `--after`)
  whose sidecar does not act on the kill: `kill` used to print `no_child` and
  exit 0. When the sidecar is gone, `kill` records the run as `SidecarLost`,
  as `status` would, for a `Running` or a `Starting` run.
- **A client taken over while it was not reading exits 81.** An attach whose
  terminal had stopped reading during heavy output, and was then taken over,
  exited 0 with no message once it read again. It never got the takeover
  notice, which was queued behind its output. It now finds the takeover in
  the session's event log and exits 81 with `tendr: another client took over
  this session`. `pty.control_changed` events now carry the controller
  `epoch`. A client frozen at the takeover still stays alive until it runs
  again. Both sides need this version.

## v0.4.1 — capture fixes

No breaking changes: a 0.4.1 host works with a 0.4.0 one over `--host` and
attach.

### Changed

- **The documentation is rewritten and reorganized.** Each kind of fact has
  one place: the guide says how to use tendr, `docs/architecture/` how it
  works, the new `docs/design.md` the rules for judging a change and the
  reasons behind past choices, and `docs/plans/` holds open work only. The
  plans folder is its own index; there is no separate roadmap. Finished plans
  and old design specs are removed; Git keeps them. The event-log and
  PTY-recording formats move to `docs/architecture/`. The repository's copy of
  the `using-tendr` skill and its `install.sh` are removed: `tendr skill
  install` and the Nix package install the skill from the file the binary
  embeds.
- **Documentation drift fails the tests.** `tests/docs.rs` checks that every
  command, flag and guide topic the current docs show exists, and that
  `docs/plans/` holds only open plans, each with a status line under its
  title.
- The crate description is now "Keep shells, REPLs and long-running jobs
  alive between tool calls, locally or over SSH".
- A GitHub release is now a draft until every platform's binary is uploaded.
  v0.4.0 was public with no binaries for about 2.5 minutes; a failed build
  lane would have left it incomplete.
- The guide no longer has a "Tendr and Boo" section, and tendr no longer plans
  screen reads. Exit code 83 stays reserved and unused.

### Fixed

- **A failed `output.log` write no longer stops output capture.** The sidecar
  adds one warning per stream to `meta.json` while the run is live, then keeps
  reading and discards the rest, so the child does not die or block, and its
  real exit is still recorded. PTY recordings and attached viewers keep
  receiving output. `capture_errors.log` is gone; capture warnings go straight
  to `meta.json`.
- **A line of child output that is not valid UTF-8 no longer ends capture.**
  It is logged with the invalid bytes replaced, and the lines after it are
  logged too.
- **A short-lived PTY child's output is no longer lost on a busy macOS
  host.** When a child such as `echo` wrote and exited before the sidecar read
  the PTY, macOS discarded the unread output after about 0.65 s, leaving an
  empty log and recording for a run recorded as `ExitedOk`. Under heavy load
  this lost about one run in five. The sidecar now keeps the terminal open
  until it has read everything the child left, then lets it close; a graceful
  `kill` keeps it too. A forced stop (`kill --force`, `--timeout`, or a
  sidecar failure before capture starts) gives the terminal up at once, so
  the child's exit never waits on output nothing will read; there its last
  unread output can still be lost under load. Linux kept such output and is
  unaffected.
- **`kill` ends a PTY session whose output was stopped with `^S` on macOS.**
  A shell that wrote and exited while its output was stopped could not finish
  exiting, and even `kill --force` left the session `Running`. A stop now
  restarts the output first.
- **A PTY child no longer inherits the PTY master descriptor.**

## v0.4.0 — PTY control, connect deadline

Breaking: attaching needs the new attach protocol, PTY `attach`/`push` exit
80–85, and a `--host` call needs a remote `tendr` of this version (or
`TENDR_SSH_CONNECT_TIMEOUT=0`). Upgrade both ends together.

### Added

- **`--host` calls have a connect deadline** ([#119](https://github.com/grumpydevorg/tendr/pull/119)).
  If `ssh` has not authenticated and started the remote `tendr` within 30 s,
  it is stopped and the call exits 82 naming the host, instead of hanging: a
  lapsed Tailscale SSH check-mode approval stalls about 30 minutes with no
  prompt. The remote `tendr` signals that it started, so once it has, `wait`
  and `log -f` run as long as they need. `TENDR_SSH_CONNECT_TIMEOUT` sets the
  limit; `0` turns it off. `attach` is not covered. **The remote `tendr` must
  be upgraded too:** an older one rejects the hidden `--hello` flag and the
  error says so; with `TENDR_SSH_CONNECT_TIMEOUT=0` it is reached as before.

- **PTY sessions have one input owner, attach takeover and an exact recording**
  ([#68](https://github.com/grumpydevorg/tendr/pull/68)). The sidecar decides who
  may write to a PTY: one human (`tendr attach`) or one agent (`tendr push`,
  `exec`) at a time. `tendr attach --takeover` supersedes the current holder,
  whose queued input is revoked. A slow viewer is disconnected instead of
  stalling capture. Every PTY session records its output and applied resizes
  exactly under `<session>/recording/<run_id>/` (up to 1 GiB per run; there is
  no opt-out yet). Attach sockets move to `~/.tendr/sockets` and both ends check
  the peer's user id.

- **`tendr prune NAME…` deletes finished sessions by name** ([#70](https://github.com/grumpydevorg/tendr/issues/70)).
  Names resolve in `--namespace`, or in `default`. Each goes through the same
  checks as `--all`, so a running or locked session is skipped, never deleted.
  A name that doesn't exist is reported as `not_found` and makes the command
  exit 1. Names can't be combined with `--all` or `--older-than`.

### Changed

- **Attaching to a PTY session needs the new attach protocol** ([#68](https://github.com/grumpydevorg/tendr/pull/68)).
  An older `tendr` cannot attach to a session started by this version, and this
  version reports a session started by an older sidecar instead of attaching.
- **`tendr push` to a PTY session is acknowledged.** It exits non-zero, with
  byte counts, when it is refused or its bytes are not all written; a second
  concurrent push is refused instead of interleaving. Pipe sessions are unchanged.
- **`tendr push` to a PTY session no longer needs `--stdin`.** The push goes
  over the session's attach socket, which every PTY session has; it used to be
  refused with exit 1 for want of the stdin pipe it does not use. `--stdin` on a
  PTY session now only adds the pipe PTY `exec` needs.
- **`tendr attach` and `tendr push` to a PTY session exit 80–85 instead of 1
  when refused or cut off.** 80: the session speaks another attach protocol
  version. 81: another client holds the terminal, or took it over, or the
  session is not running; a `tendr attach` retired by another client's
  `--takeover` now exits 81, not 0.
  84: the attach socket is missing or unreachable, or a push ended with bytes
  unwritten. 85: the socket's listener or client is another user. 82 and 83 are
  reserved. Other failures, and an attach ended by a signal, still exit 1;
  `docs/guide.md` has the command-scoped table. The sidecar's refusal frame now
  carries a class byte ahead of its reason, so clients read the reason for a
  refusal from the class instead of its text.
- **In `tendr attach`, `Ctrl-\` is an escape prefix:** `Ctrl-\ d` detaches and
  `Ctrl-\ Ctrl-\` sends one. `--escape none` turns it off.
- **PTY children start at 24×80** instead of 0×0, and a resize with a zero
  dimension is ignored.
- **A PTY child gets `TERM=xterm-256color` when started without a usable
  `TERM`.** `tendr start --pty` from an agent's tool shell (`TERM=dumb`) or over
  `ssh -T` (no `TERM`) told the child its real terminal could not draw: no
  colour, no cursor addressing. An unset, empty or `dumb` `TERM` is now replaced
  for PTY sessions, and recorded as such; a real `TERM` is passed through and
  `--env TERM=…` always wins. Pipe sessions and every other variable are
  unchanged.
- **`prune` removes orphaned attach sockets** left by a sidecar that was killed
  outright, and its summary gains `sockets_removed`.

### Fixed

- **Killing a PTY session ends an interactive shell's background jobs.** A job
  started with `&` sits in its own process group, outside the group kill, and
  an interactive shell ignores SIGTERM, so it was SIGKILLed without passing a
  hangup on and its jobs kept running. `kill` now sends a PTY session SIGHUP
  first and gives it up to a second, as when a terminal window closes.
  `kill --force` and `--timeout`, which send SIGKILL at once, are unchanged.
- **`tendr attach` detaches when the session's program changes the keyboard
  encoding.** A child that enables the kitty keyboard protocol (as Claude Code
  can in Ghostty, kitty, WezTerm and foot) or xterm's `modifyOtherKeys` makes the
  terminal send `Ctrl-\` as an escape sequence rather than the `0x1c` byte, so
  `Ctrl-\ d` reached the child instead of detaching. Both encodings are now
  recognised, key releases, auto-repeat and modifier keys no longer interrupt
  the escape, and
  a doubled `Ctrl-\` is forwarded in the encoding typed.
- **`tendr attach` ended by a signal restores the terminal.** SIGHUP, SIGTERM
  and SIGINT now detach, restore the terminal and exit 1 with
  `tendr: attach ended by SIG…`, instead of leaving it in raw mode. Window
  resizes are forwarded on SIGWINCH as well as by the 100 ms size check.
- **`wait`, `kill` and `start --replace` report a session done only once its
  sidecar has released it** ([#91](https://github.com/grumpydevorg/tendr/issues/91)).
  The sidecar writes its final state just before releasing the session lock, so
  `prune` or `start --replace` run straight after `wait` or `kill` could find the
  session still locked (prune skipped it as `locked`). They now wait up to 2 s
  for the release. If it hasn't happened by then they warn on stderr and report
  the session anyway; exit codes are unchanged. `start --replace` of a session
  that had already finished did not wait for the release at all.
- **`exec` no longer hangs when a command's output doesn't end in a newline**
  ([#95](https://github.com/grumpydevorg/tendr/issues/95)). `exec shell -- printf foo`
  never returned, even with `--timeout`, and held the session's exec lock until
  the session died. The completion marker is now recognised at the end of a line.
- **`exec` on a POSIX shell no longer drops stderr written just before the command
  ends** ([#92](https://github.com/grumpydevorg/tendr/issues/92)). The frame now also
  prints a stderr end marker, and exec returns only once both it and the stdout
  sentinel are logged. If the session shell's stderr no longer reaches tendr
  (for example after `exec 2>/dev/null` was pushed to it), exec returns after
  one second with a warning that stderr may be incomplete. `tendr log` shows
  one extra `E` marker line per exec.

## v0.3.0 — Renamed to `tendr`

### Breaking changes

The project, crate and binary are renamed from Tender / `agenttender` /
`tender` to **`tendr`**. Nothing reads the old names, so this is a clean break:

- **Crate and binary:** `cargo install tendr` installs the `tendr` binary. The
  library is `tendr` (`use tendr::…`). Release archives are
  `tendr-<target>.tar.gz`. The `agenttender` crate stops at 0.2.1.
- **Repository:** `grumpydevorg/agenttender` is now `grumpydevorg/tendr`.
  GitHub redirects the old URL.
- **State root:** `~/.tender` → `~/.tendr` (sessions, callbacks, `lost+found`).
  There is no automatic migration and no fallback read of the old path.
- **Environment variables:** every `TENDER_*` variable is now `TENDR_*`
  (`TENDR_SESSION`, `TENDR_NAMESPACE`, `TENDR_RUN_ID`, `TENDR_GENERATION`,
  `TENDR_EXIT_REASON`, `TENDR_SESSION_DIR`, `TENDR_BLOCK_ID`,
  `TENDR_PARENT_EVENT_ID`, and the internal ready-pipe variables).
- **Script directives:** `#tender: key=value` is now `#tendr: key=value`.
- **Events:** internal sources are `tendr.sidecar`, `tendr.exec` and
  `tendr.cli`, and `tendr.` is the reserved source and kind prefix. Event logs
  written before the rename keep their `tender.*` sources.
- **Exec framing:** the in-band sentinels are `__TENDR_EXEC__` / `TENDR_EXEC_`,
  so `tendr exec` cannot drive a session started by the old binary.
- **Agent skill:** `using-tender` is now `using-tendr`; `tendr skill install`
  writes `.claude/skills/using-tendr/SKILL.md`, and the Nix package installs
  `share/agent-skills/using-tendr/SKILL.md`.
- **Nix:** the flake's package and check are `tendr` (`nix build .#tendr`).

### Cutover

Live sidecars from the old binary hold absolute paths into `~/.tender`, so move
the state root only once none are running:

1. Stop every session the old binary supervises (`tender kill <session>`), or
   let them finish.
2. `mv ~/.tender ~/.tendr`
3. Install `tendr`, remove `tender`, and update scripts, shebangs and callbacks
   that use `tender`, `TENDER_*` or `#tender:`.

### Added

- **`SidecarFailed`: the sidecar says when its own supervision failed.** A new
  exit reason (`"reason":"SidecarFailed","step":"<step>"`), a durable
  `run.sidecar_failed` event, exit code **5** from `wait`, `run` and `start`,
  and `TENDR_EXIT_REASON=SidecarFailed` for `--on-exit` hooks, which run for it.
  Exit code 3 (`SidecarLost`) still means the child may be running.

### Fixed

- **`tendr attach` on Windows says it is unsupported.** It failed with
  "attach socket not found", because only the Unix sidecar publishes the socket;
  it now reports "attach is only supported on Unix", as intended.
- **No spawned child is left running unsupervised.** Besides the lost `start`
  client fixed below, a failure after spawning could still end the sidecar with
  the child running: the `--stdin` transport, writing `Running`, the readiness
  meta rewrite, opening `output.log`, waiting for the exit, or a panic. Now a
  guard owns the child from spawn: steps that do not threaten the run recover
  with a warning (a failed `output.log` open drains the output so the child
  cannot block), and the rest stop the child and record `SidecarFailed`. A PTY
  session's attach socket is bound before the child is spawned, so a bind
  failure is `SpawnFailed` and a PTY session never runs without its listener.
- **Reconciliation kills a lost sidecar's orphan.** After a true crash
  (SIGKILL, OOM), `status`, `wait` and `run` found `SidecarLost` but left the
  child running forever. They now kill it, only after verifying its identity,
  and record `orphan_killed`. On the `--after` path the child is found through
  its `child_pid` breadcrumb. The cleanup of a session directory left without
  meta follows the same rule, so it no longer kills a process whose identity it
  cannot verify. Reconciliation now holds the session lock and re-reads meta, so
  it can no longer overwrite a record the sidecar wrote a moment earlier.

- **The sidecar survives losing its `start` client** ([#71](https://github.com/grumpydevorg/tendr/issues/71)).
  If the `tendr start` client died between the sidecar spawning the child and
  reading the readiness message (a closed pane, a killed tool call, Ctrl-C),
  the failed readiness write ended the sidecar and left the child running
  unsupervised: `status` later showed `SidecarLost`, with no `run.exited`, no
  further output and no `--on-exit` hooks. A failed readiness write is now a
  session warning (`readiness not delivered: start client gone`), and the run
  carries on to its normal terminal state.
- **A PTY session's `pty.control` no longer reverts to `AgentControl` while a
  human holds it.** Attaching flipped `meta.json` to `HumanControl`, but the
  sidecar's own later meta writes (a failed `output.log` open, the readiness
  rewrite, the terminal record) wrote back the `AgentControl` it started with,
  so `status` misreported the owner and `push` and `attach` skipped their early
  refusal (the sidecar still arbitrated the input itself). Those writes now
  carry the live owner.

## v0.2.1 — Security: reject option-shaped `--host` destinations

### Security

- **`--host` destination hardening.** The SSH destination is a bare positional
  argument to the local `ssh` binary, so an empty or option-shaped value (e.g.
  `--host '-oProxyCommand=<cmd>'`) could be parsed by the local ssh as an option,
  enabling **local command execution** when an untrusted value reaches `--host`.
  Tender now rejects empty or `-`-prefixed destinations at the CLI boundary
  (exit 2) and re-checks inside `exec_ssh` / `exec_ssh_frame` so no non-CLI
  caller can bypass it. Valid forms (`user@host`, ssh aliases, IPv4, bracketed
  IPv6) are unaffected. The vector was present in `v0.2.0` on both the general
  `--host` path and the `exec` frame path; exploitation requires an untrusted
  value reaching `--host`, so `v0.2.0` is not yanked.

## v0.2.0 — Agent Terminal Integration

The minimum credible release for reactive process supervision consumers like terminal UIs and agent orchestrators.

### New features

- **`--cwd` and `--env` on start** — child processes launch in the requested working directory with environment overrides. Inherited environment is preserved; overrides are additive.

- **`--namespace` on all commands** — sessions are grouped by namespace (`~/.tender/sessions/<namespace>/<session>/`). Default namespace is `"default"` when omitted. Two sessions with the same name can coexist in different namespaces.

- **`--on-exit` callbacks** — repeatable flag on `start`. Callbacks execute after terminal state is durable and the session lock is released. Callback results stored in `~/.tender/callbacks/<run_id>.json`, keyed by run_id (survives `--replace`). Six `TENDER_*` environment variables exported to callbacks.

- **`tender watch`** — multiplexed NDJSON event stream. Emits `run` and `log` events using the canonical event envelope. Flags: `--namespace`, `--events`, `--logs`, `--from-now`. Polling-based (100ms). Incremental log tailing. Status dedup. Broken pipe = clean exit.

### Architecture

- **Two state machines:** Run lifecycle ends at terminal meta.json write. Callbacks are a separate post-exit workflow, running after the session lock is released. `--replace` is no longer blocked by slow callbacks.

- **Canonical event envelope:** Frozen schema with fields `ts`, `namespace`, `session`, `run_id`, `source`, `kind`, `name`, `data`. Phase 2B emits `run` and `log` kinds from `tender.sidecar` source.

- **Platform trait extended:** `spawn_child` now accepts `cwd` and `env`. Windows skeleton compiles with the new signature.

### Tests

218 tests (up from 178 in v0.1.0). New coverage for namespace isolation, on-exit callbacks, watch event stream, boundary validation, env inheritance, and idempotency with cwd/env/namespace.

### Known limitations

- Watch is polling-based (100ms). Native filesystem backends (kqueue, inotify, ReadDirectoryChangesW) are a future optimization seam.
- Windows backend is signature-compatible but stub-only. Integration tests fail at spawn_child. 4 pre-existing session_fs test failures on Windows.
- No annotation events or `tender wrap` yet (planned for next release).
- No `tender prune` yet (planned for next release).
- Callback timeout is not enforced — a hung callback keeps the sidecar process alive.

## v0.1.0 — Core Local Supervision

Initial release. 8 CLI commands, Unix process supervision, crash recovery, idempotent start, log capture, stdin push, timeout enforcement.
