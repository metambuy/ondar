---
paths:
  - "src-tauri/crates/ondar-audio/**"
  - "src-tauri/src/commands/audio.rs"
---

# Audio engine rules

```
HTTP (stream-download, bounded; on_progress → Arrivals) → ClockedReader → IcyReader
  → [AdtsReader: HTTP audio/aac*, audio/x-aac*] → rodio::Decoder (Symphonia)   [decode thread]
  → rtrb ring (RING_SECONDS = 2) → UniformSourceIterator (to the output's format)
  → Equalizer (10 × biquad peaking + soft-clip) → Player → MixerDeviceSink
```

Threads: the engine on its own thread (a `std::sync::mpsc` channel and a 100 ms tick); tokio only
for HTTP; decode on a per-session thread. Commands never block on audio. Each invariant's reason is
in ONDAR.md under the section named.

1. **One `AudioEngine`**, created once at startup. Switching stations tears down the session and
   keeps the device. **A `Player` per attach** (0.1.2, F1): the decode thread connects a new one
   to the output's mixer at each attach, and a session's end drops it. **Never
   `Player::clear()`**: it waits without a timeout for the output to pull (the F1 wedge); pinned
   by `no_player_clear_scan` (`ondar-audio/src/lib.rs`). **One output, owned by UID** (beta item 1,
   merge A, 2026-11-19; `output.rs`): opened **pinned** (`device_by_id` + `from_device`, cpal's
   `HalOutput` unit, never `from_default_device()`, whose own follow leaves the process silent on
   the jack's codec: F9), the default watched by the owner's thread (`WatchHandle`, the
   thread `ondar-output-watch`, `WATCH_PERIOD` 100 ms, over the pure `WatchState::observe`, run
   from the first open to the idle close, seeded with the UID just opened so a default that moved
   during the open is its first report), every transition through the pure `decide_output`
   (`output::owner`, the sibling of rule 13). **A switch** = release the old output → its drop
   thread reports `Dropped` → wait 3 s **only for the built-in jack** (`BuiltInHeadphoneOutputDevice`,
   `needs_power_up_wait`) when it appeared at the change, none for any other device (D5,
   2026-11-23: F9's window was measured on the jack's codec alone; Bluetooth and AirPlay had none,
   and the AirPlay route device a Control Centre pick creates, fresh at every pick, was silenced
   for every client by the 3 s gap before the open, 0 of 3) → open the new default by UID; the
   old unit is always gone before the new one is created. Debug builds take
   `ONDAR_TEST_FRESH_WAIT_MS` for the wait; a release build reads nothing.
   **`Playing` requires the session to be attached to the output that is open now** (F6b,
   2026-11-23): the slot carries the open's generation, the session records the one it attached
   at (`SessionCtx::attached`), and the three writers of `Playing` (the attach arm through
   `Shared::write_attached`, `resume`, `decide_tick`'s `unattached`) compare it with
   `Shared::open_generation`, which is 0 while the owner is not `Open`; otherwise `Buffering`.
   No flag says "re-attach": the decode thread does it when the two generations differ. The
   engine zeroes the generation before a release's actions, publishes it under the slot's lock
   before the slot, and lowers `output_pending` only after the slot is filled; do not reorder
   them. **The session re-attaches** on the new output without a
   reconnect: its `Player` dropped, a new ring at the new output's format, the stream and its
   buffered bytes kept, so the audio falls behind live by at most the time away at each switch
   (the discarded ring was unplayed audio and moves it forward: not added, F6c); past 30 s
   (`MAX_LAG`) the next switch reconnects live. **A failed start** (`PlayError`, which blocks the
   engine thread ~1.5 s, measured 7 of 7 2026-11-11; commands queue meanwhile) is retried once after
   1 s, then `Error { code: Device }` naming the device, never `Playing`; no output device at all is
   that Error once it has held for 300 ms (`Seeking`, `NO_DEFAULT_HOLD`, F6a: one read of "no
   default" is never believed, by the watcher or by the owner, which asks again on its `Tick`).
   **A release whose drop does not return in 5 s is given up** (`RELEASE_LIMIT`: the dispose is
   three HAL calls with no timeout): a WARN, and `Error { code: Device }` if a session was waiting
   for the open. **A lost device pauses** (merge B): cpal's `DeviceNotAvailable`
   on the pinned stream, or a default change with the device held or wanted gone from the list
   (`Host::present`; one still there is a switch). The output is released and nothing opens it again
   but Resume or a play, not the device's return. Resume opens the current default and reconnects
   live, with no second `Started`. `Releasing` ignores `DeviceNotAvailable`: a device left by hand
   may go away just after the switch (`AirPlay`, ~0.3 s).
   `StreamInvalidated` (a nominal-rate change; cpal pauses the stream) reopens the same device.
   7d's stall WARN (5 s `Playing` with nothing pulled) still reopens, once per episode
   (`stall_reopen`'s latch, cleared only by a pull), through the same path. **Closed after 30 s
   with no session** (`Idle`, `Error`; `OUTPUT_IDLE_CLOSE`, elapsed time, not ticks), the watcher
   stopped with it, and stopped on the same limit when it is all that is left (the owner `Closed`
   after a failed switch; F6c), so an idle Ondar holds no sleep assertion and polls nothing; the
   next play reopens it. **A session `Paused` for 30 s is ended** (`cancel_session` before the slot empties)
   and its `Play` parked; it stays `Paused`, and Resume replays it as a fresh session
   (`Connecting` → `Buffering` → `Playing`); Stop or a play forgets it. The close writes no state.
   A session's end closes its connection even with the 256 KB buffer full: `stream::Reader`'s drop
   cancels and then reads until the download task has seen it (`stream-download` 0.24.4 parks there
   without looking at its cancellation; re-check at each release).
   (M5e1; "Beta item 1 A: the output owner")
2. **Ondar owns all reconnects** (own `Backoff` + a fresh `stream::open()`): stream-download's
   internal reconnect splices byte 0 onto a live mount. The one bounded exception: it stays live
   during the decoder build. ("Reconnect ownership and stream timeouts")
3. **HTTP path: `read_timeout` > `retry_timeout`, strictly** (20 s / 5 s), or the download loop
   spins; `stream.rs` clamps and warns. **HLS sets `retry_timeout` above `read_timeout` on
   purpose** (`hls::retry_timeout_for`): `HlsSource` never yields `Err`. Overrides:
   `ONDAR_READ_TIMEOUT_SECS`, `ONDAR_RETRY_TIMEOUT_SECS`, `ONDAR_PREFETCH_BYTES`.
4. **Backoff** 1/2/4/8/16 s, 5 attempts, reset after 30 s stable, then `Error` with the last code;
   each delay stretched to `Retry-After` (cap 30 s). **By cause:** a terminal open error (a non-HTTP
   answer, 401/403/404/410) fails at once only while the session has never opened;
   `UnrecognizedFormat` is terminal only while it has never produced audio.
5. Absent ICY metadata is normal, not an error.
6. **EQ:** 10 ISO bands, Q 1.414, ±12 dB; gains are atomics read every 64 frames; new coefficients
   keep the filter state (no click). No makeup gain; the soft-clip (identity below 0.95, ceiling
   1.0) is the last operation inside `Equalizer` and cannot be bypassed.
7. **The click endpoint, once per session**, on the first `Playing` of the session a `play` began
   (`EngineEvent::Started`). A resume's replay after a paused close begins with `started` as
   the ended session left it (`Parked`): no second `Started` for one that had played, the one it
   still owes for one paused before it ever played. Write, liveness and flag are decided under one lock. **Every session
   event goes through `SessionCtx::emit` → `Shared::emit_from`** (generation-gated); a new event
   must choose, and an event from the audio path (a spectrum, were one ever built; M5d was dropped
   2026-12-13) must **not** take that lock.
8. **Prefetch from bitrate** (`stream::prefetch_for`): the knee `RING_SECONDS × bitrate / 8`,
   floored at one decoder read, capped at half of `BUFFER_BYTES`.
9. **One output format per process:** every session converts to the sink's format before the EQ
   (`output_chain`). Never give `RingSource` a finite span. ("Defect A")
10. **The decoder build is bounded from its first byte, on network arrival** (`build.rs`):
    `no_bytes` = max(60 s, the prefetch at 10 kbit/s × 1.1); `format` = max(20 s,
    3 × `retry_timeout`) after the first byte → `Starved` if a reconnect completed or the longest
    gap reached `retry_timeout`, else `Format`. One compare-and-swap from the word read to a
    `BOUND_*` phase. ("Defect B")
11. **The ADTS front end** applies to HTTP `audio/aac*` / `audio/x-aac*` only, chosen by
    `OpenedStream::kind`, after `IcyReader`. It realigns to three chained headers below 16 KiB,
    never refuses, and never passes through after an alignment.
12. **HLS is ADTS media playlists only.** MPEG-TS, fMP4, encrypted, byte-range, video-only masters
    and plain M3U are refused terminally as `unsupported_format` after one chain of requests.
    Shoutcast v1 (`ICY 200 OK`) surfaces as `http`.
13. **State changes go through `decide_tick`** (pure, at the bottom of `engine.rs`); do not route
    transitions around it. Buffering supervision lives on the engine thread, never the decode loop.
    **The output's transitions go through `decide_output`** (pure, `output::owner`), the same way.
    **`Paused` holds** (merge B, 2026-12-29): while the user has paused, a session's own
    `Buffering`, `Playing` and `Reconnecting` land as `Paused`, decided inside
    `Shared::write_with` under the session lock and only for writes that carry a generation;
    `Error` lands. A Resume then shows what the session has: no ring, `Connecting`; a ring,
    `Buffering` or `Playing` by the invariant in 1, and an empty ring is `Buffering` with the `Player`
    held (its underrun is already counted, so nothing would correct a `Playing`). `resume` asks for
    `Paused` before it lowers the flag, and leaves an `Error`. A session is attached to nothing (`attached`
    0) from its stream's end to the reconnect's attach.
14. **The per-sample DSP path** (`ring.rs`, `eq.rs`) has no allocation, lock, log or panic shape
    outside `#[cfg(test)]`.
15. **No `log::` / `tracing::` call site in the Source chain the audio callback pulls** (ring
    consumer, EQ adapter, converter): both log sinks (stderr and the daily file) write synchronously.
    Pinned by the source scan `callback_log_scan::the_callback_chain_has_no_log_call_site`
    (`ondar-audio/src/lib.rs`): `ring.rs`, `eq.rs` and `engine.rs::output_chain` outside tests.

**Testing this crate.** The session tests run real sockets on 127.0.0.1 and read every state off
the event stream, in order, never a sample; `ONDAR_TEST_POLL_DELAY_MS`, `ONDAR_TEST_SERVER_DELAY_MS`,
`ONDAR_TEST_LATE_REQUEST_DELAY_MS` and `ONDAR_TEST_TICK_DELAY_MS` stand in for a slow CI runner —
run them before claiming a timing test is sound. Examples: `cargo run -p ondar-audio --example
stall_bench` against `scripts/stall-server.py`; `eq_headroom_sweep` cross-checks the soft-clip.
