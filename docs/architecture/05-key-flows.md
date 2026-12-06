# Key Flows

These are the main command sequences. Each shows where the CLI exits, where
the sidecar takes over, and which boundaries use files, pipes or sockets.

## `start`

```mermaid
sequenceDiagram
    participant Caller
    participant CLI as tendr start
    participant Session as session dir
    participant Sidecar as tendr _sidecar
    participant Child

    Caller->>CLI: start <session> -- <cmd...>
    CLI->>CLI: validate and resolve environment policy on executing host
    CLI->>Session: create dir
    CLI->>Session: write launch_spec.json
    CLI->>CLI: create ready pipe
    CLI->>Sidecar: spawn detached sidecar with ready fd
    Sidecar->>Session: acquire lock
    Sidecar->>Session: read + delete launch_spec.json
    Sidecar->>Child: spawn child or PTY child
    Sidecar->>Session: write meta.json
    Sidecar-->>CLI: OK:<meta snapshot> over ready pipe
    CLI-->>Caller: print meta and exit
    Sidecar->>Session: supervise child until terminal
```

Notes:

- With `--after` or `--after-ready`, the sidecar writes `Starting`, scans
  every dependency once, and only then signals readiness. See
  [03-run-lifecycle.md](03-run-lifecycle.md#dependency-wait-start---after---after-ready).
- If spawn fails, the sidecar sends a `SpawnFailed` snapshot over the ready
  pipe and the CLI exits non-zero.
- On Unix, the sidecar inherits only stdio (on `/dev/null`) and the ready
  fd. Before exec, `spawn_sidecar` marks every other fd above 2
  close-on-exec: one `close_range(CLOSE_RANGE_CLOEXEC)` on Linux 5.11 and
  later, else the fds listed in `/dev/fd` before the fork, else every fd
  below the soft `RLIMIT_NOFILE`. So a descriptor the caller leaked
  reaches neither the sidecar nor the child, whose spawn inherits only the
  sidecar's own fds, all opened close-on-exec.
- Environment selection precedes sidecar creation. In inherited mode the
  normal process environment is preserved; clean mode applies a finite
  platform baseline and selected `--pass-env` values at spawn. Only the mode
  and names enter the launch specification. Resolved values travel in the
  process environment, not the readiness pipe, metadata or event log.
- Readiness only informs the CLI; the run never depends on it. If the CLI
  is gone before the sidecar signals (killed, or its terminal closed), the
  write fails. The sidecar records a `readiness not delivered` warning in
  meta and carries on.
- If the sidecar itself fails after spawn and before readiness, it stops the
  child, records `SidecarFailed`, and sends that snapshot. The CLI exits 5
  (see [03-run-lifecycle.md](03-run-lifecycle.md#the-lifecycle-guard)).

## `exec`

```mermaid
sequenceDiagram
    participant Caller
    participant CLI as tendr exec
    participant Session as session dir
    participant FIFO as stdin.pipe
    participant Shell as running shell / repl
    participant Log as output.log

    Caller->>CLI: exec <session> -- <cmd...>
    CLI->>Session: read meta.json
    CLI->>Session: acquire exec.lock
    CLI->>Session: check exec.pending.json (earlier frame finished?)
    CLI->>Session: append exec.started event
    CLI->>CLI: frame command for exec_target
    CLI->>Session: write exec.pending.json
    CLI->>FIFO: write framed command
    FIFO->>Shell: inject command via stdin transport
    Shell->>Log: stdout/stderr or side-channel result
    CLI->>Log: wait for sentinel or result file
    CLI->>Session: remove exec.pending.json, then result file (both kept on timeout or error)
    CLI->>Session: append exec.result event
    CLI->>Log: append exec annotation
    CLI-->>Caller: print structured ExecResult
```

`exec` requires a running session started with `--stdin` and an exec target.
On a PTY session only the `python-repl` target is allowed; DuckDB and NDJSON
need a pipe session.

### How `exec` finds the result

The exec target decides how the command is framed and how the result comes
back (`src/exec_frame.rs`, `src/commands/exec.rs`):

| Exec target | Result channel | Completion signal |
|---|---|---|
| POSIX shell, DuckDB | `output.log` | stderr end marker `__TENDR_EXEC_ERR__ <token>`, then stdout sentinel `__TENDR_EXEC__ <token> <exit> <cwd>` |
| Python REPL | `exec-results/<token>.json` | the result file appears |
| PowerShell | `exec-results/<token>.json` | the result file appears |
| NDJSON | `output.log` | a stdout line that is a JSON object with `"id": "<token>"`, then 20 ms for trailing stderr |

- **Sentinel framing (POSIX shell, DuckDB).** The frame prints a sentinel
  line with the token after the command. `exec` scans the session's log from
  the position it recorded before sending, across rotations
  ([02-session-storage.md](02-session-storage.md#limits)).
  - The sidecar logs stdout and stderr from separate threads. So `exec`
    waits for both markers: each pipe is logged in order, so once both are
    in, so is everything the command wrote before them. A shell's stderr
    can be redirected, so if its marker never comes, `exec` gives up one
    second after the sentinel and says stderr may be incomplete. No SQL can
    redirect DuckDB's stderr, so its marker is waited for however long it
    takes, up to the exec's `--timeout`.
  - The DuckDB frame prints its stderr marker with `.output stderr`, which
    names the stream, not a file, then `.output` to print the sentinel on
    stdout again. This also undoes a `.output` to a file in the SQL, which
    used to send the sentinel there and leave the exec waiting.
  - DuckDB in safe mode refuses `.output`, and has no other way to write to
    stderr. A session started with DuckDB's `-safe` option (one dash or two)
    gets a frame without the marker, and `exec` waits one second after the
    sentinel for stderr, without the warning: such an exec takes a second
    longer. A session put in safe mode with `.safe_mode` refuses the frame's
    two `.output`s, printing `.output/.once/.excel cannot be used in -safe
    mode` twice, as the last lines of its stderr; `exec` drops those two, and
    since the marker then comes on stdout, where it says nothing about
    stderr, waits the second too. A refusal of the SQL's own `.output`,
    `.once` or `.excel` stays an error. With `-bail` that first refusal ends
    the session: start such a session with `-safe` instead.
  - Either marker may end a line rather than start one, when the command's
    last output has no newline. The bytes before the marker are command
    output.
  - The POSIX frame exports `TENDR_BLOCK_ID` for the command only, then
    unsets it.
  - DuckDB's sentinel always reports exit code 0, because SQL has no exit
    status. `exec` sets the exit code to 1 if any stderr was captured.
- **Side-channel result file (Python REPL, PowerShell).** The frame
  base64-encodes the code and the result path. It runs the code, captures
  stdout, stderr, exit code and working directory, and writes them as JSON
  to `exec-results/<token>.json` (temporary file, then rename). `exec` polls
  for the file and reads it; the file is removed with the exec's record (see
  [Timeouts](#timeouts)). A Python traceback is appended to stderr. The
  PowerShell frame dot-sources the code in the session's scope, so its
  variables and functions persist, and exports `TENDR_BLOCK_ID` for the
  code only.
- **Request id (NDJSON).** The command is one JSON object; `exec` adds
  `"id": "<token>"` and writes it as one line. A request that is not one
  object, or already has an `id`, exits 2 before the exec lock or any event.
  `exec` scans the log from the position it recorded before sending. The
  first stdout line that parses as a JSON object with that `id` is the
  reply; every other stdout line goes to `unmatched`, and stderr lines to
  `stderr`. A reply with `"ok": false` or a non-null `error` sets the exit
  code to 1. The result's `request_id` is the token, on every NDJSON result
  including a timeout. The `exec.result` event carries `unmatched` and
  `request_id` too.

### Timeouts

A timed-out exec prints its result and exits 124 at its deadline and frees
`exec.lock`. The shell or REPL may still be running the frame. Sending the
next frame then would put it on the stdin of a command that may read it as
its own input (`read`, `cat`, `input()`, `Read-Host`, a nested REPL), and,
for the sentinel targets, log the old command's late output after the next
exec's offset. So no target but NDJSON lets a later exec send until the
earlier frame is known to have finished.

`exec.pending.json` carries that across processes. Just before sending a
frame, `exec` writes it (temporary file, then rename) with the token, start
time, a shortened command and the log position. Once it has the
result, it removes the record and then the result file. The result file is
the side-channel completion signal, so a client that dies between the two
leaves no record rather than a record nothing can satisfy. A timeout keeps
the record, as does an error after sending (the frame may still be running)
or a client that dies while waiting.

The next exec reads it under `exec.lock`, before any event or framing:

| Exec target | The earlier frame has finished when |
|---|---|
| POSIX shell, DuckDB | its stdout sentinel and stderr end marker are in the log after its position; with the sentinel but no marker, after one more second. If retention deleted the file its position is in, `exec` refuses with an error saying to `tendr kill` the session |
| Python REPL, PowerShell | `exec-results/<token>.json` exists |

If it has finished, the exec removes the record (and result file) and runs as
usual, taking its own offset after the old output. If not, it exits 1
without sending anything, naming the earlier exec's token, start time and
command, and saying to wait or run `tendr kill`. A frame that never finishes
therefore never wedges the session silently: each later exec says why it was
refused and how to recover.

A concurrent exec that finds `exec.lock` held fails at once, naming the
running exec from `exec.pending.json` when that is already written. The
message carries no OS error code.

NDJSON is the exception: it writes no record, so the next exec may send its
request while the program is still on the timed-out one. Matching by `id`
keeps the two replies apart: a late reply logged while the next exec waits
lands in that exec's `unmatched`.

### Events and annotation

`exec` appends `exec.started` and `exec.result` events with a fresh
`block_id` ([07-event-protocol.md](07-event-protocol.md)). It then appends
one `A` line (`source: agent.exec`) to `output.log`. That line carries
`event_id` and `block_id`, so it links to the `exec.result` event.

An annotation line is at most 4096 bytes. `write_exec_annotation` tries
each form in turn and writes the first that fits:

1. The full record: command, stdout, stderr, exit code, `cwd_after`.
2. The same record with stdout and stderr each cut to 3000 bytes, marked
   `truncated: true`.
3. A breadcrumb (`event: exec_truncated`) with the command, the stdout and
   stderr lengths and SHA-256 digests, exit code, and `cwd_after` cut to 512
   bytes.
4. The same breadcrumb without the command. Every remaining field has a
   fixed or bounded size, so this form always fits.

Falling back is silent: there is no stderr warning. The JSON result printed
by `exec`, and its exit code, are never affected.

## `kill`

```mermaid
sequenceDiagram
    participant Caller
    participant CLI as tendr kill
    participant Session as session dir
    participant Sidecar
    participant OS as platform kill path

    Caller->>CLI: kill <session> [--force]
    CLI->>Session: read meta.json
    CLI->>Session: check lock held?
    alt sidecar alive
        CLI->>Session: write kill_request with run_id
        Sidecar->>Session: consume kill_request
        Sidecar->>OS: kill child tree via live kill handle
        Sidecar->>Session: write terminal meta.json
        CLI->>Session: poll meta.json until terminal
    else sidecar gone or unresponsive
        CLI->>OS: kill orphan by persisted ProcessIdentity
        CLI->>Session: poll meta.json, reconciling once the lock is free
    end
    CLI-->>Caller: print terminal meta, or fail if the run has not ended
```

Notes:

- Kill requests carry the `run_id`. The sidecar ignores a request left over
  from a previous run.
- `kill --force` writes `kill_forced` before it signals. The sidecar writes
  `kill_acted` when it acts on a graceful request. The sidecar classifies the
  exit as `TimedOut`, `KilledForced` or `Killed` from its timeout state and
  these two files.
- The CLI waits up to 11 s for a live sidecar: up to 1 s for a PTY child's
  hangup, 5 s of graceful stop, up to 2 s of a PTY's holder grace (capture
  ends at most 2 s after the child exits while another process holds the
  terminal), and 3 s to write terminal state. If the sidecar does not act in
  time, the CLI kills the child itself and waits up to 5 s more. Once no
  sidecar holds the session, it records the end as `SidecarLost`, as
  `status` would. A run that is still live after that fails the `kill`
  (exit 1).
- `kill` returns at the run's terminal record plus the release grace (2 s), not at the close of a PTY run's recording, which its sidecar closes after that record and which can
  take up to 30 s on a slow disk
  ([03-run-lifecycle.md](03-run-lifecycle.md#the-run-and-its-recording)).
  The printed meta then has `pty.recording.state: Recording`, and the
  session stays locked until the close ends; neither is waited for or
  warned about. `wait` likewise returns at the terminal record. Foreground `run` waits
  for the close, as `export` does, saying so on stderr.
- `start --replace` waits up to 10 s for the old sidecar to record its end
  and release the session, but not for a recording close: once it has seen the old sidecar hold the session for 2 s with the run ended
  and a recording entry, `--replace` stops it and removes the session. The
  old sidecar's `--on-exit` hooks, which run after it releases the lock, are
  skipped or cut short then. Foreground `run` waits for the close, as
  `export` does.
- `export` of a recording being closed waits for the close (up to the
  close cap and a margin), then exports it.
- A run still in `Starting` (waiting on `--after`) has no child. `kill` sends
  the sidecar a request, and the dependency wait ends as
  `DependencyFailed`. If the sidecar does not act within 8 s, `kill` fails
  (exit 1). If no sidecar holds the session, `kill` records `SidecarLost`
  at once, stopping any child in the `child_pid` breadcrumb.
- A sidecar holds the session before it writes `meta.json`, which it does
  once the child is spawned (or at `Starting`, for a run with `--after`). A
  session with the lock held and no `meta.json` is starting. `kill` and
  `start --replace` say so, wait up to 11 s for the record, and then proceed
  as for a recorded run; past that, they fail with "still starting". A
  second `start` and `status` fail with "session … is starting" and leave
  the session alone; the orphan-directory cleanup never removes it.

## `attach` (local and remote)

```mermaid
sequenceDiagram
    participant Human
    participant CLI as tendr attach
    participant SSH as ssh -T
    participant Bridge as remote tendr _remote
    participant Socket as attach socket
    participant Sidecar
    participant PTY as PTY master

    alt local
        Human->>CLI: attach <session>
        CLI->>Socket: connect using a.sock.path, MSG_HELLO (mode attach)
    else remote (Unix or Windows client)
        Human->>CLI: tendr --host box attach <session>
        CLI->>SSH: remote frame (attach request), MSG_HELLO
        SSH->>Bridge: the same bytes on stdin
        Bridge->>Socket: connect using a.sock.path, MSG_HELLO
    end
    Sidecar->>Sidecar: switch PTY control to HumanControl
    Sidecar->>Socket: MSG_ACCEPTED
    CLI->>Socket: MSG_RESIZE / MSG_REPAINT / MSG_DATA / MSG_DETACH (via the bridge when remote)
    Sidecar->>PTY: relay input and resize
    PTY->>Sidecar: terminal output
    Sidecar->>Socket: MSG_DATA back to attached client
    CLI-->>Human: raw terminal session
```

Notes:

- Remote attach still talks to the sidecar on the far host. The terminal
  stays local, a Unix terminal or a Windows console: ssh carries the attach
  protocol, and the remote tendr only bridges it to the socket
  ([06-transport-boundaries.md](06-transport-boundaries.md#the-attach-bridge)).
- Handshake, refusals and exit codes: [04-pty-lane.md](04-pty-lane.md).

## `run`

`run <name> [launch options] -- <command> [args]` is the foreground form of
the same launch path:

- `start` and `run` share one argument structure and one unresolved
  `StartRequest`; the executing host resolves it once.
- The executable, argv and session name are explicit. Payload scripts have
  no tendr configuration language or interpreter/name inference.
- `run` follows `output.log` until the run is terminal, then exits with the
  child's original code from `meta.json`. It does not attach to a PTY.
- `start` instead returns JSON metadata immediately. Neither command makes
  the work's lifetime independent of enclosing OS containment.

## `wrap`

`wrap` runs a command inside a supervised process and records it:

- It needs `TENDR_RUN_ID`, so it must run inside a tendr-supervised process.
- It spawns the wrapped command directly and captures its stdin, stdout and
  stderr.
- With a valid `--event` kind, it appends an event and an `A` line linked by
  `event_id`. With a name that is not a valid kind, it appends only the `A`
  line. See [07-event-protocol.md](07-event-protocol.md#6-write-surface).
- If `wrap` itself is asked to stop (SIGTERM on Unix, a console control event
  on Windows), it stops the wrapped command the same way `kill` stops a child:
  gracefully first, then forcibly. It still records the result.
- It exits with the wrapped command's exit code.
