# Live terminal stream, protocol version 1

Canonical contract for the live terminal WebSocket pair (owner: aq-server task
e0a93124, worker counterpart: aq-worker task ba8ac577). It covers every pane
that uses the fenced byte stream of `aq-manual-sessions`:

| Pane | Viewer socket (dashboard) | Producer socket (worker side) |
| --- | --- | --- |
| Manual agent | `GET /api/manual-agents/{id}/terminal/live` | `GET /v1/worker/manual-agents/{id}/terminal-stream` |
| Worker host shell | `GET /api/worker-terminals/shells/{id}/terminal/live` | `GET /v1/worker/host-terminals/{id}/terminal-stream` |
| Queued attempt | `GET /api/attempt-terminals/{id}/terminal/live` | `GET /v1/worker/attempt-terminals/{id}/terminal-stream` |
| Persistent supervisor | `GET /api/supervisors/{id}/terminal/live` (read-only) | `GET /v1/supervisor/{id}/terminal-stream` (`aq-supervisor-host`) |

Version: **`1`**. The constant is `aq_manual_sessions::terminal_stream::VERSION`.
Connect, lease and origin rules are unchanged
(`docs/operations/terminal-resize.md`, `protocol/supervisors/v1/README.md`).

## Compatibility rules

- Every text frame is a JSON object with a `kind`. Every frame defined here
  carries `"version":1`.
- Receivers ignore unknown fields. The server ignores producer text frames of an
  unknown `kind`; viewers ignore server text frames of an unknown `kind`.
- A frame without `version` is a legacy (pre-v1) frame. The server still accepts
  legacy producer `ready` frames (see "Legacy producers").
- Fields that existed before v1 (`kind`, `server_time_ms`, `columns`, `rows`
  on the viewer `ready`) keep their meaning.
- A later incompatible change gets a new version number and a new directory.

## Server → producer

`attach` gains `"protocol":1`, the highest stream version the server speaks. A
producer that sees it may use every v1 frame below; without it the producer
must stay on the legacy behaviour.

```json
{"kind":"attach","protocol":1,"generation":3,"connection_id":"<uuid>","read_only":false}
```

`input`, `escape`, `repaint`, `resize` and `detach` are unchanged. Input bytes
never contain the terminal replies listed under "Viewer → server".

## Producer → server

### `ready`

```json
{"kind":"ready","version":1,"connection_id":"<uuid>","columns":120,"rows":40}
```

- `columns` `2..=500`, `rows` `1..=300`: the pane's **exact** current size, which
  is also the size of the tmux client the producer attached for this viewer.
- Sent after every attach and re-attach (including the answer to `repaint`), and
  **whenever the pane size changes** for any reason, including as the answer to
  an applied `resize`. After a `ready` the producer restarts the byte stream
  from a full redraw (re-attaches its client at the new size).
- A ready for another `connection_id`, or with out-of-range geometry, is dropped.

### `snapshot` (watch start)

```json
{"kind":"snapshot","version":1,"connection_id":"<uuid>","columns":120,"rows":40,
 "cursor":{"column":4,"row":17},"alternate_screen":true,"truncated":false,
 "content":"G1szMW1oZWxsbxtbbQo="}
```

- Sent at most once after each `ready`, before any binary output of that attach.
- `columns`/`rows` equal the preceding `ready`.
- `content`: standard base64 (with padding) of
  `tmux capture-pane -p -e -t <pane>`, i.e. the visible screen only, one line per
  row, each line terminated by `\n`, SGR escapes kept. Decoded size at most
  `aq_manual_sessions::terminal_stream::SNAPSHOT_MAX_BYTES` (65536). A larger
  capture drops whole leading lines until it fits and sets `"truncated":true`.
- `cursor`: zero-based `column < columns`, `row < rows` (tmux `#{cursor_x}`,
  `#{cursor_y}`).
- `alternate_screen`: tmux `#{alternate_on}`; the content is that of the
  alternate screen when true.

### Binary output

Unchanged: the 16 connection id bytes followed by 1..=16384 pane bytes.

## Server → viewer

A viewer that understands snapshot frames sets `snapshots=true` on the live
WebSocket URL. If omitted or false, the relay sends ready frames and live
binary output only. Existing dashboard versions treat every text frame as
ready and disconnect on unknown text frames.

### `ready`

```json
{"kind":"ready","version":1,"server_time_ms":1790000000000,
 "columns":120,"rows":40,"repaint":true,"reason":"resize"}
```

- `columns`/`rows` are present for every pane kind (manual panes included).
  The viewer renders at **exactly** this size: it must not fit, shrink or grow
  its terminal grid to its element; it scrolls or letterboxes instead.
- `repaint` is always `true` in v1: the viewer resets its terminal (clears both
  screens and scrollback of the live view, leaves the alternate screen, homes the
  cursor), resizes to `columns`×`rows`, then draws the bytes that follow.
- `reason`: `attach` (first ready of this socket), `resize` (size differs from
  the previous ready) or `repaint` (same size, fresh redraw).
- The server sends a new `ready` every time the size changes, so a viewer never
  keeps drawing at a stale size.

### `snapshot`

```json
{"kind":"snapshot","version":1,"columns":120,"rows":40,
 "cursor":{"column":4,"row":17},"alternate_screen":true,"truncated":false,
 "content":"G1szMW1oZWxsbxtbbQo="}
```

The producer's snapshot, relayed at watch start (after the `ready` it belongs
to, before live bytes) when it is valid: matching connection, `version` 1,
geometry equal to that ready, cursor in bounds, `alternate_screen` a boolean,
`content` valid base64 within the cap. Any other snapshot, a second one for the
same ready, or one after live bytes, is dropped and the stream continues; the
viewer then relies on the tmux redraw alone. The connection id is never relayed.

To paint it the viewer: if `alternate_screen`, enters the alternate screen
(`CSI ?1049h`); for each decoded line `i` writes `CSI i+1;1H`, `CSI 2K` and the
line; then `CSI 0m` and moves the cursor to `CSI row+1;column+1H`.

## Viewer → server

Text frames (`resize`, `repaint`, `escape`) are unchanged.

Binary frames are keyboard input. Before forwarding, the server **removes
terminal replies** the viewer's emulator produced in answer to queries in the
pane output. Only complete 7-bit sequences are removed:

| Reply | Form |
| --- | --- |
| DA1 | `ESC [ ? Ps(;Ps)* c` |
| DA2 | `ESC [ > Ps(;Ps)* c` |
| XTVERSION | `ESC P > \| text ESC \` |
| DECRQM (DECRPM) | `ESC [ ? Ps ; Pm $ y` and `ESC [ Ps ; Pm $ y` |
| DECRQSS | `ESC P 0 $ r ESC \` and `ESC P 1 $ r text ESC \` |
| OSC 10 / OSC 11 | `ESC ] 10 ; text (BEL \| ESC \)` and `ESC ] 11 ; ...` |

Everything else passes unchanged, including keys, modified keys, mouse reports,
focus events and the contents of a bracketed paste (`ESC [200~ ... ESC [201~`).
A frame that held only replies is dropped without being charged to the input
budget, also for a read-only viewer (which is otherwise disconnected by any
binary frame). A reply split across two frames is not recognised.

## Legacy producers

A producer `ready` without `version` is still relayed in the v1 viewer form. A
legacy manual-pane ready without geometry uses the size the viewer last asked
for. A legacy producer does not answer `resize` with `ready`, so after the
server forwards an accepted `resize` to it the server itself sends the viewer a
`ready` with the requested size and `"reason":"resize"`. A v1 producer is
trusted to send that ready itself.

## Implementation and tests

- Server relay: `crates/aq-manual-sessions/src/stream.rs`,
  `stream/worker.rs`, `stream/browser.rs`, reply filter `stream/replies.rs`.
- Supervisor producer: `crates/aq-supervisor-host/src/session/stream.rs`
  (snapshot at attach, re-attach and new ready when the pane size changes).
- Unit tests: `cargo test -p aq-manual-sessions --lib stream::` and
  `cargo test -p aq-supervisor-host --lib session::stream::`.
