# Session Storage

Tendr keeps its state under `~/.tendr/`, where `~` is `HOME`, or on Windows,
when `HOME` is unset (Windows itself does not set it), `USERPROFILE`. Each session
has one directory, `~/.tendr/sessions/<namespace>/<session>/`. Some files are
the durable record. Others are short-lived control files, or exist only for
one kind of session.

```mermaid
flowchart TD
    Root["~/.tendr/"] --> Sessions["sessions/"]
    Root --> Callbacks["callbacks/<run_id>.json\n--on-exit results"]
    Root --> Sockets["sockets/<hash>.sock\nPTY attach sockets"]
    Root --> LostFound["lost+found/events.jsonl\nEvents with no session dir"]

    Sessions --> Namespace["<namespace>/"]
    Namespace --> Session["<session>/"]

    Session --> Meta["meta.json\nCurrent run snapshot"]
    Session --> Lock["lock\nSession ownership"]
    Session --> Log["output.log\nJSONL stdout/stderr/annotations"]
    Session --> Events["events/<uuidv7>.jsonl\nLifecycle and provenance history"]
    Session --> EventBlobs["events/blobs/<sha256>\nSpilled event payloads"]
    Session --> EventLock["events/append.lock\nAppend lock (Unix)"]
    Session --> Recording["recording/<run_id>/seg-<index>.tndrrec\nPTY recording"]

    Session --> Launch["launch_spec.json\nCLI to sidecar handoff"]
    Session --> Generation["generation\nReplace hint"]
    Session --> ChildPid["child_pid\nOrphan breadcrumb"]

    Session --> Stdin["stdin.pipe\nOnly with --stdin (Unix FIFO)"]
    Session --> ExecLock["exec.lock\nExec serialization"]
    Session --> ExecPending["exec.pending.json\nExec frame not yet seen to finish"]
    Session --> ExecResults["exec-results/<token>.json\nPython REPL and PowerShell exec"]

    Session --> KillReq["kill_request\nKill control file"]
    Session --> KillMarks["kill_forced / kill_acted\nKill classification"]

    Session --> AttachPath["a.sock.path\nPTY only: path of the attach socket"]
```

Each fact has one home (rule 4 in
[../design.md](../design.md#4-durable-truth-derived-views)):

- `meta.json` is the current run snapshot.
- `output.log` is the child-output record.
- `events/*.jsonl` is lifecycle and provenance history.

`status`, `list`, `log`, `watch`, `events` and `query` read these files. They
create no state of their own.

## Durable files

| Path | Written by | Notes |
|---|---|---|
| `meta.json` | sidecar; CLI reconciliation | Written to `meta.json.tmp`, then renamed. |
| `output.log` | sidecar; `wrap`; `exec` | Append-only JSONL. See tags below. Rotates; see [Limits](#limits). |
| `output.log.<n>` | sidecar (rename); rarely `wrap`, `exec` | A rotated `output.log`, `n` counting up from 1 for the session's life. Never renamed again; the sidecar writes nothing more to it, though an annotation line racing the rename can land in it ([Limits](#limits)). |
| `events/<uuidv7>.jsonl` | sidecar; `emit`; `exec`; `wrap`; reconciliation | Append-only segments, never renamed. Format: [07-event-protocol.md](07-event-protocol.md). |
| `events/blobs/<sha256>` | any event writer | Payloads over 16 KiB, keyed by SHA-256. |
| `recording/<run_id>/seg-<index:08>.tndrrec` | sidecar (PTY sessions) | Directories `0700`, segments `0600` on Unix. Format: [08-pty-recording-format.md](08-pty-recording-format.md). |
| `~/.tendr/callbacks/<run_id>.json` | sidecar | `--on-exit` results. Outside the session dir, so it survives `--replace`. |
| `~/.tendr/lost+found/events.jsonl` | `emit`; sidecar | Events whose session dir was gone or whose event log was unwritable. |

`output.log` line tags:

| Tag | Content |
|---|---|
| `O` | stdout, or the merged PTY output |
| `E` | stderr (pipe sessions only) |
| `A` | annotations written by `wrap` and `exec` |

Each line is `{"ts": <epoch seconds>, "tag": …, "content": …}`. A pipe
session's `O`/`E` record also has `terminator` when it did not end at a line
feed: `cr` (a carriage return under `--log-delimiter newline-or-cr`),
`fragment` (it reached 16 KiB, and the next record of that stream continues
it) or `eof` (the stream closed). LF records and records written before 0.8.0
have none. Readers' collapse of `cr` runs: [guide](../guide.md#partial-lines-and-progress-output).

## Limits

What bounds each growing file, and what removes it. Nothing is removed by
time alone: removal is `prune` or `start --replace`.

| File | Limit | Removed by |
|---|---|---|
| `output.log` | Rotates once it holds 64 MiB, between two records: the sidecar renames it to `output.log.<n>` and starts a new one. The newest 3 archives are kept, so a session normally holds at most 256 MiB of output; older ones are deleted at the next rotation. If the rename fails (on Windows, another program holding the file open without delete sharing), the sidecar keeps appending, warns once in the run's meta, and tries again after another 64 MiB, so the log can then grow past the limit. | Archives older than the newest 3: the next rotation. The rest: `prune` or `--replace`, with the session. |
| `events/<uuidv7>.jsonl` | A new segment starts once the newest reaches 64 MiB, with a `segment.opened` event ([07-event-protocol.md §3.3](07-event-protocol.md#33-segments)). No cap on the number of segments. | `prune` or `--replace`, with the session. |
| `events/blobs/<sha256>` | One file per distinct payload over 16 KiB; not rotated. | `prune` or `--replace`, with the session. |
| `recording/<run_id>/` | 64 MiB segments; recording stops at 1 GiB and the session keeps running ([08-pty-recording-format.md](08-pty-recording-format.md)). | `prune` or `--replace`, with the session. |
| `~/.tendr/lost+found/events.jsonl` | None. | `prune --older-than <d>`: events whose `ts` is older than `<d>` ([07-event-protocol.md §7](07-event-protocol.md#7-orphan-emitters-lostfound)). |
| `~/.tendr/callbacks/<run_id>.json` | One small file per run with `--on-exit`. | `prune --older-than <d>`: files last written more than `<d>` ago. |

With `--namespace`, `prune --older-than` removes only that namespace's
lost+found events and callback files.

`log` (with `--since`, `--tail` and `-f`), `watch --logs`, `events
--include-logs` and `exec` read the archives and `output.log` as one log,
oldest first. A reader's position names the archive count and an offset
(`tendr::log_files::LogCursor`), and archives are never renamed, so a
follower keeps its place across a rotation. A follower that falls more than
three files behind skips what retention deleted; a pending `exec` whose
position was deleted cannot see its end, and the next `exec` says to `tendr
kill` the session. An annotation line that `wrap` or `exec` appended while the
file was being renamed lands in the archive, and a follower already past that
file does not see it.

## Control files

These files carry one request or hint between processes. Most are removed
once used.

| Path | Purpose | Lifetime |
|---|---|---|
| `lock` | Held by the sidecar for the whole run, and for the close of a PTY run's recording after it; reconciliation takes it once the sidecar is gone. | Stays; only the lock matters. |
| `launch_spec.json` | The launch request from `start` to the sidecar. | The sidecar deletes it after reading. |
| `generation` | The next generation number after `--replace`. | The sidecar deletes it after reading. |
| `child_pid` | Child identity, written right after spawn, for crash recovery. | Removed once the exit is recorded. |
| `kill_request` (via `kill_request.tmp`) | A kill request with `force` and `run_id`. | Removed when the run ends. |
| `kill_forced` | Written by `kill --force` before it signals. | Removed when the run ends. |
| `kill_acted` | Written by the sidecar when it acts on a graceful kill. | Removed when the run ends. |
| `stdin.pipe` | Unix FIFO for `push` and `exec`. Windows uses a named pipe outside the session dir. | Removed when the run ends. |
| `exec.lock` | Serializes `exec` calls on one session. | Stays; only the lock matters. |
| `exec.pending.json` (via `exec.pending.json.tmp`) | The exec whose frame was sent and not yet seen to finish. A later exec refuses to send until that frame finishes ([05-key-flows.md](05-key-flows.md#timeouts)). | `exec` removes it once it has the result; otherwise kept until the next exec sees the frame finish. |
| `exec-results/<token>.json` | Result file for a Python REPL or PowerShell exec. | Removed with `exec.pending.json`. |
| `events/append.lock` | Unix advisory lock for event appends. | Stays; only the lock matters. |
| `~/.tendr/lost+found/append.lock` | Lock that lost+found appends and `prune` take, on every platform. | Stays; only the lock matters. |
| `a.sock.path` (via `a.sock.path.tmp`) | Path of the PTY attach socket. | Removed with the socket when the run ends. |
| `reader.json` (via `reader.json.tmp`) | A pipe session's reader telemetry for `status`: `pending_partial_bytes`, `last_record_at`, `as_of`, `ended`. Rewritten by the sidecar at most once a second while the values change, and once when capture ends. | Stays; replaced by the next run's. |

## PTY attach socket

The attach socket is not in the session dir. It is
`~/.tendr/sockets/<name>.sock`, where `<name>` is 12 hex characters of a
SHA-256 over the session path and run ID (`src/attach_socket.rs`). The
`sockets/` directory is owner-only (`0700`) and the socket is `0600`. On
Windows it is a named pipe, `\\.\pipe\tendr-attach-<name>`, which is not on
disk ([attach socket](04-pty-lane.md#the-attach-socket)).

One state root serves one account. `~/.tendr` must be owned by the user who
runs tendr, and only that user may write it: binding an attach socket refuses a
root owned by anyone else, and removes group and other write permission from
the user's own root, with a run warning. Sharing a state root between accounts
is not supported.
`a.sock.path` in the session dir holds the socket's full path.

Covered elsewhere:

- the run state machine inside `meta.json`: [03-run-lifecycle.md](03-run-lifecycle.md)
- how `stdin.pipe`, `kill_request` and the attach socket are used:
  [05-key-flows.md](05-key-flows.md) and [04-pty-lane.md](04-pty-lane.md)
