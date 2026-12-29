//! The audio engine.
//!
//! Threads:
//!
//! * **engine thread** (`ondar-audio`): owns the output device (through an
//!   [`OutputOpener`]; its `Mixer` and the guard that closes it) and the Tokio runtime that
//!   `stream-download` needs. Each attach of a session makes its own `Player` on that mixer
//!   (0.1.2, F1): no call on this thread waits on the output. It receives
//!   [`AudioCommand`]s over a channel, polling on a short timeout so it can also supervise
//!   ring buffering (see [`Engine::tick`]) — it never blocks on network or decoding itself.
//! * **one decode thread per session** (`ondar-decode`): opens the HTTP stream, probes it with
//!   Symphonia, decodes into the ring buffer, and exits when its session is cancelled. It no
//!   longer drives buffering/reconnect *state* — it only reports ring occupancy — because it
//!   can be blocked for many seconds inside a network read (see `stream::build_client`'s
//!   `read_timeout`) and must not be the sole thing detecting starvation.
//! * **audio callback** (cpal, owned by rodio): pulls from `Equalizer<RingSource>`. Never
//!   blocks, never allocates.
//!
//! The UI only ever sees [`EngineEvent`]s and the [`PlaybackState`] snapshot.

use std::collections::VecDeque;
use std::io::{Read, Seek};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rodio::decoder::{DecoderBuilder, DecoderError};
use rodio::mixer::Mixer;
use rodio::source::UniformSourceIterator;
use rodio::{ChannelCount, Player, SampleRate, Source};
use rtrb::PushError;
use tokio_util::sync::CancellationToken;

use crate::adts::AdtsReader;
use crate::build::{
    self, Arrivals, Bounded, BuildBounds, BuildCause, BuildClock, BuildInputs, ClockedReader,
};
use crate::eq::{EqGains, Equalizer};
use crate::icy::IcyReader;
use crate::output::owner::{Action, Env, OutputState, decide_output};
use crate::output::{
    DeviceOpener, OpenError, Opened, OutputEvent, OutputMsg, OutputOpener, OutputSignal,
};
use crate::reconnect::{Backoff, STABLE_AFTER};
use crate::ring::{self, RingSource, RingStats};
use crate::stream;
use crate::sync::lock;
use crate::types::{EngineEvent, ErrorCode, IcyMetadata, PlaybackState, ReconnectInfo, StreamInfo};

/// How often the engine thread wakes up (absent a command) to run [`Engine::tick`].
const TICK_INTERVAL: Duration = Duration::from_millis(100);

/// Ticks in `Playing` with the output pulling nothing before one WARN (F1 instrument 7d, 0.1.1):
/// 5 s. A live callback advances `RingStats::pulled` every [`ring::PULL_STRIDE`] calls, 11–23 ms
/// at 48–22.05 kHz stereo, so one frozen tick already means no callback; 5 s stands above the
/// gaps of an output route change or `CoreAudio` restarting IO after wake (a process suspended by
/// sleep runs no ticks at all), and well inside a listener's patience. Observed trigger: the
/// output device lost (Bluetooth headphones disconnected, `_handover/feedback/`, F1 "Repro
/// results"); cpal then stops the stream silently and the state stays `Playing`. Since 0.1.2 the
/// WARN also reopens the output, once per stall episode ([`stall_reopen`]): the fallback for a stop
/// cpal does not report.
const OUTPUT_STALL_TICKS: u32 = 50;

/// How long the output stays open with no session before the engine closes it (M5e1). An open
/// output holds a `PreventUserIdleSystemSleep` assertion from `coreaudiod` for the process
/// (measured on 0.1.2, 2026-11-04: held from the first play until quit, across Stop and Pause),
/// so an idle Ondar kept the Mac awake. 30 s keeps a quick replay on the open output; the next
/// `play` reopens it through the first-play path. Elapsed time, not ticks: the engine also wakes
/// on every command, and a volume drag must not shorten it. See [`output_close`].
const OUTPUT_IDLE_CLOSE: Duration = Duration::from_secs(30);

/// How far behind live a session may drift through output switches before the next switch
/// reconnects it live instead of re-attaching (plan §3, review R6; beta item 1). Each re-attach
/// keeps every byte buffered while the output was away (`stream-download`'s 256 KiB: 16 s at
/// 128 kbit/s, 6.5 s at 320 kbit/s), so the audio falls further behind by at most the time
/// away; past this the user is better served live. The old ring's ≤ 2 s are discarded unplayed,
/// which moves the session **forward**: they are not added (F6c, OCR finding 9; until then the
/// estimate grew ~2.3 s per switch with no drift, and 13 quick switches reconnected a session a
/// few seconds behind at most, 2026-11-23), and not credited either, so the estimate is an
/// upper bound.
const MAX_LAG: Duration = Duration::from_secs(30);

/// `ONDAR_TEST_FRESH_WAIT_MS`: the owner's fresh-device wait, **debug builds only** (the by-hand
/// controls of 2026-11-23 could not tell the wait from the release-then-open for want of it,
/// C7). A release build reads nothing. `None` when unset or unparsable.
#[cfg(debug_assertions)]
fn fresh_wait_override() -> Option<Duration> {
    parse_fresh_wait_ms(std::env::var("ONDAR_TEST_FRESH_WAIT_MS").ok().as_deref())
}

#[cfg(not(debug_assertions))]
fn fresh_wait_override() -> Option<Duration> {
    None
}

/// The override's value: whole milliseconds, nothing else.
#[cfg(debug_assertions)]
fn parse_fresh_wait_ms(value: Option<&str>) -> Option<Duration> {
    value?.trim().parse::<u64>().ok().map(Duration::from_millis)
}

#[derive(Debug, Clone, PartialEq)]
pub enum AudioCommand {
    /// `bitrate_kbps`: the station record's, for the prefetch (M3b commit 6); `None` when the
    /// record has none (the floor applies).
    Play {
        url: String,
        station_id: String,
        bitrate_kbps: Option<u32>,
    },
    Pause,
    Resume,
    /// Resume if `Paused`, pause in any other state with a session, nothing in `Idle` and `Error`:
    /// decided on the engine thread
    /// against its own state ([`toggle_action`]), so a media key's toggle cannot act on a stale
    /// snapshot (M5e1, decision 4).
    TogglePlayPause,
    Stop,
    SetVolume(f32),
}

/// Handle held by the application. Cheap to clone.
#[derive(Clone)]
pub struct AudioEngine {
    tx: Sender<AudioCommand>,
    shared: Shared,
}

impl AudioEngine {
    /// Spawn the engine thread. `user_agent` goes on every HTTP request (`Ondar/<version>`).
    pub fn start(user_agent: String) -> (AudioEngine, Receiver<EngineEvent>) {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let shared = Shared {
            state: Arc::new(Mutex::new(PlaybackState::Idle)),
            events: ev_tx,
            session: Arc::new(Mutex::new(Session::default())),
            gains: EqGains::default(),
            paused: Arc::new(AtomicBool::new(false)),
            open_generation: Arc::new(AtomicU64::new(0)),
            output_pending: Arc::new(AtomicBool::new(false)),
        };
        let engine_shared = shared.clone();
        // The OS refused a thread: the app cannot run (.claude/rules/rust.md, the exemption).
        #[allow(
            clippy::expect_used,
            reason = "thread spawn at startup; the app cannot run without it"
        )]
        let _engine = thread::Builder::new()
            .name("ondar-audio".into())
            .spawn(move || Engine::new(engine_shared, &user_agent).run(&cmd_rx))
            .expect("spawn audio engine thread");
        (AudioEngine { tx: cmd_tx, shared }, ev_rx)
    }

    pub fn send(&self, cmd: AudioCommand) {
        // A send error means the engine thread is gone; there is nothing useful to do.
        let _ = self.tx.send(cmd);
    }

    pub fn state(&self) -> PlaybackState {
        lock(&self.shared.state).clone()
    }

    pub fn eq(&self) -> &EqGains {
        &self.shared.gains
    }
}

/// State shared between the engine thread, decode threads, and the public handle.
#[derive(Clone)]
struct Shared {
    state: Arc<Mutex<PlaybackState>>,
    events: Sender<EngineEvent>,
    gains: EqGains,
    paused: Arc<AtomicBool>,
    /// The generation of the output that is open now ([`Engine::output_generation`] of that
    /// open), 0 while the owner is anything but `Open` (F6b, 2026-11-23). **The invariant:
    /// `Playing` is written only for a session attached to this output** (its
    /// [`SessionCtx::attached`] equals it). It replaces the `output_switching` and `reattach`
    /// flags, whose reads raced the open (OCR findings 1, 2, 4). Zeroed by the engine before a
    /// release's actions; set, under the slot's lock and before the slot is written, when the
    /// new output is published ([`Engine::publish_output`]).
    open_generation: Arc<AtomicU64>,
    /// Set while an open is coming (`Releasing { then: Open | Seek }`, `Waiting`, `Seeking`; OCR
    /// f2-1): the attach arm waits for the slot on this one, not on "the owner is not `Open`",
    /// which holds for `Closed` too (a loss pause is `Closed` with a live paused
    /// session). Raised before an event's actions and lowered after them, so it is never seen
    /// down before the slot the open filled ([`SessionCtx::await_output`]).
    output_pending: Arc<AtomicBool>,
    /// The session the last `Play` began — its generation, the id `Started` will carry, and
    /// whether it has reached `Playing` yet — under **one** lock with every state write that
    /// comes from a session, so the write and the decision it feeds cannot interleave with
    /// the engine thread's `cancel` + `begin_session` (`/code-review` finding 1, 2026-09-23).
    session: Arc<Mutex<Session>>,
}

/// The engine's record of the live session. `generation` counts every `begin_session` and
/// every session end; a [`SessionCtx`] carries the generation it was born with, and a write
/// through it is dropped once the number has moved on. Compared under the lock that also
/// decides `started`, so a stale decode thread's `Playing` can neither overwrite the successor's
/// state nor consume its `Started` (a vote and a recent for a station that has not opened).
#[derive(Default)]
struct Session {
    generation: u64,
    station_id: Option<String>,
    /// `Started` is emitted on the first `Playing` of a session — whatever route led there —
    /// and never again until the next `Play` (M3b commit 5, the click endpoint's rule: once per
    /// `play` call, on the first `Playing` after it; not on a resume or a reconnect of a session
    /// that already played).
    started: bool,
}

impl Shared {
    /// A new session, on `Play`: the id `Started` will carry, the flag down, and a fresh
    /// generation, returned for the session's [`SessionCtx`]. Called on the engine thread after
    /// the previous session is cancelled and before `Connecting`; a write from the previous
    /// session's decode thread carries the old generation and is dropped by [`Self::write_state`]
    /// however late it lands.
    ///
    /// `started` is `false` for a `Play`. The resume's replay after a paused close (M5e1) passes
    /// what the ended session had ([`Parked`]): `true` once it had sent its `Started`
    /// (audio.md 7).
    fn begin_session(&self, station_id: String, started: bool) -> u64 {
        let mut session = lock(&self.session);
        session.generation += 1;
        session.station_id = Some(station_id);
        session.started = started;
        session.generation
    }

    /// The session `generation` is over: its writes are dropped from here on, even before a
    /// successor begins (a stale `Playing` between `stop`'s cancel and its `Idle`). A generation
    /// that is already not the live one changes nothing.
    fn end_session(&self, generation: u64) {
        let mut session = lock(&self.session);
        if session.generation == generation {
            session.generation += 1;
        }
    }

    /// The engine thread's own state writes: `Connecting`, `Paused`, `Idle`, `Error` — never
    /// gated on a session.
    fn set_state(&self, s: PlaybackState) {
        self.write_state(None, s);
    }

    /// One state write. With `from`, the write belongs to a session and lands only while that
    /// generation is the live one — decided under the same lock as the write, the `State` event
    /// and the `Started` decision, so nothing from the engine thread can slip between them.
    /// `State(Playing)` is sent before `Started`, so a listener sees the state first; every
    /// entry into `Playing` after the first (an underrun's refill, a resume, a reconnect after
    /// playback) finds `started` set.
    ///
    /// Every state is written here, so an entry into `Error` is logged here, once, at WARN, with
    /// its code, message and station (0.1.1 item 9c): before, an Error reached only the page, and
    /// a bad URL or a device that would not open read in a log like F1's wedge. Only a write that
    /// lands is logged (a stale session's, or a repeat of the current state, is not), and the line
    /// is written after the session lock is released. Never on the audio callback's thread: no
    /// state is written from the callback chain.
    fn write_state(&self, from: Option<u64>, s: PlaybackState) {
        self.write_with(from, |_| Some(s));
    }

    /// The decode thread's write after an attach on the output `output` (F6b): `Playing` if that
    /// output is the one open now, `Buffering` if it is not (an attach on the stale slot during a
    /// switch, or an output released since). The read of [`Self::open_generation`] and the write
    /// are under the session lock, as [`Self::hold_buffering`]'s are, and the engine zeroes the
    /// generation before it calls that: so either this write comes first and is demoted, or it
    /// sees the zero. A flag read outside the lock left `Playing` on a released output.
    fn write_attached(&self, from: u64, output: u64) {
        self.write_with(Some(from), |_| {
            Some(if self.open_generation.load(Ordering::Relaxed) == output {
                PlaybackState::Playing
            } else {
                PlaybackState::Buffering
            })
        });
    }

    /// The engine's resume of a `Paused` session (merge B, §5's Resume column): `Connecting` with
    /// no ring (no stream yet, or between a stream's end and its reconnect); with one, `Playing`
    /// if the session is on the output that is open now and the ring holds anything, `Buffering`
    /// if not. An empty ring (paused inside a stall) must not show `Playing`: its silence was
    /// counted as an underrun before the pause and is not counted again until a sample is
    /// played, so `tick` would never take it back (the 0.1.7 review's finding 1); one that holds a
    /// little plays it, and its next dry spell is counted. A session that has ended meanwhile (`Error`) is
    /// left alone. All read under the session lock (F7, the F6 review's finding 1). The attach's
    /// write ([`Self::write_attached`]) takes the
    /// same lock after it has recorded the output it attached to, so the attach lands whole
    /// before this read, which then sees it, or whole after this write, over the `Buffering`
    /// written here. Read outside the lock, the decision could be `Buffering` from before the
    /// attach and the write land after its `Playing`: `Buffering` on a session that played.
    /// The decode thread publishes a ring before it writes that ring's `Buffering`, so a resume
    /// that finds none is followed by that write, which lands: `Connecting` cannot stay behind
    /// with a ring that nobody supervises (the watchdog runs in `Buffering` only).
    fn write_resumed(
        &self,
        ring: impl FnOnce() -> Option<Arc<RingStats>>,
        on_open_output: impl FnOnce() -> bool,
    ) {
        self.write_with(None, |current| {
            if !has_live_session(current) {
                return None;
            }
            Some(match ring() {
                None => PlaybackState::Connecting,
                Some(ring) if on_open_output() && ring.fill.load(Ordering::Relaxed) > 0 => {
                    PlaybackState::Playing
                }
                Some(_) => PlaybackState::Buffering,
            })
        });
    }

    /// The engine's pause: `Paused` over any state but `Idle` and `Error`, read under the session
    /// lock, so a session that fails while the pause is being handled stays `Error`.
    fn write_paused(&self) {
        self.write_with(None, |current| {
            has_live_session(current).then_some(PlaybackState::Paused)
        });
    }

    /// The owner's `SessionBuffering`: a `Playing` state becomes `Buffering`, any other is left.
    /// Under the session lock ([`Self::write_attached`]).
    fn hold_buffering(&self) {
        self.write_with(None, |current| {
            (*current == PlaybackState::Playing).then_some(PlaybackState::Buffering)
        });
    }

    /// [`Self::write_state`]'s body, with the state decided under the locks from the current one.
    ///
    /// **`Paused` holds** (merge B, finding 5): while the user has paused, a session's own
    /// `Buffering`, `Playing` and `Reconnecting` land as `Paused`, so nothing the decode thread
    /// does under a pause (a build that finishes, an attach, a reconnect) shows as activity or
    /// sends `Started`. `paused` is read here, under the session lock, never by the writer before
    /// it (F7). A session's `Error` still lands, and so does every write of the engine thread's
    /// own (`from` is `None`), which is what lifts the pause.
    fn write_with(
        &self,
        from: Option<u64>,
        decide: impl FnOnce(&PlaybackState) -> Option<PlaybackState>,
    ) {
        let mut session = lock(&self.session);
        if from.is_some_and(|generation| generation != session.generation) {
            return;
        }
        let s = {
            let mut guard = lock(&self.state);
            let Some(mut s) = decide(&guard) else {
                return;
            };
            if from.is_some()
                && self.paused.load(Ordering::Relaxed)
                && matches!(
                    s,
                    PlaybackState::Buffering
                        | PlaybackState::Playing
                        | PlaybackState::Reconnecting { .. }
                )
            {
                s = PlaybackState::Paused;
            }
            if *guard == s {
                return;
            }
            *guard = s.clone();
            s
        };
        let playing = s == PlaybackState::Playing;
        let error = match &s {
            PlaybackState::Error { code, message } => Some((
                *code,
                message.clone(),
                session.station_id.clone().unwrap_or_default(),
            )),
            _ => None,
        };
        let _ = self.events.send(EngineEvent::State(s));
        if playing && !session.started {
            session.started = true;
            let station_id = session.station_id.clone().unwrap_or_default();
            let _ = self.events.send(EngineEvent::Started { station_id });
        }
        drop(session);
        if let Some((code, message, station_id)) = error {
            log::warn!("playback error: code={code:?} station_id={station_id}: {message}");
        }
    }

    fn state(&self) -> PlaybackState {
        lock(&self.state).clone()
    }

    /// A session event (`StreamInfo`, an ICY title, an internal `Reconnect`), sent only while
    /// `generation` is the live session — decided under the session lock, with the send inside
    /// it, as [`Self::write_state`] decides a state (review 2, finding 2: a check before the
    /// send left a window for the engine thread's `cancel` + `begin_session`, and a stale
    /// decode thread's `StreamInfo` or title landed on the next station's row). The channel is
    /// an unbounded `mpsc`, so the send never blocks under the lock.
    ///
    /// There is no ungated `emit`: every engine event today belongs to a session. An event
    /// from the audio path (M5's spectrum) must not come through here — it would take the
    /// session lock from the audio callback, which never blocks.
    fn emit_from(&self, generation: u64, ev: EngineEvent) {
        let session = lock(&self.session);
        if session.generation != generation {
            return;
        }
        let _ = self.events.send(ev);
        drop(session);
    }
}

/// Per-session cancellation and cross-thread state. Cloned into the decode thread; also held
/// by the engine thread (`Engine::session`) so `tick()` can supervise it.
#[derive(Clone)]
struct SessionCtx {
    cancel: Arc<AtomicBool>,
    /// The download task's token, set by the decode thread once a stream is open, so `Stop`
    /// can unblock a read that is waiting on the network.
    download: Arc<Mutex<Option<CancellationToken>>>,
    /// Set by the decode thread once a ring is attached, cleared at teardown. `None` means
    /// there is no live ring to supervise (connecting, reconnecting, or between sessions).
    ring: Arc<Mutex<Option<Arc<RingStats>>>>,
    /// Exponential backoff for this session's connection attempts. Shared because the decode
    /// thread advances it on failure but the engine thread resets it once playback has been
    /// stable for a while (`Engine::tick`) — that reset used to happen in the decode thread,
    /// but the trigger condition now lives in the engine.
    backoff: Arc<Mutex<Backoff>>,
    /// `stream-download`'s internal reconnect count for this session (its own idle-
    /// `retry_timeout` recovery, not one of `backoff`'s external attempts) — advanced by the
    /// `Settings::on_reconnect` callback attached in `stream::open`, read by `Engine::tick`
    /// to emit `EngineEvent::Reconnect` when it changes.
    reconnect_count: Arc<AtomicU64>,
    /// The [`Session`] generation this context was born with (`Shared::begin_session`); every
    /// state write through it is checked against the live one, under the lock.
    generation: u64,
    /// The decoder build's clock and phase (defect B; the review fixes' F1): stamped by the
    /// decode thread, read and swapped by `Engine::tick`. Its bounds are fixed for the session:
    /// [`BuildBounds::for_prefetch`] in production, shorter ones in the tests.
    clock: Arc<BuildClock>,
    /// The `Player` of the session's current attach, made by the decode thread on the output's
    /// mixer (one per attach: the first, and each reconnect's) and published here, so the engine
    /// thread can pause, resume and set its volume. Taken and dropped by [`Self::cancel`]:
    /// `Drop for Player` is two atomic stores (rodio 0.23.0 `player.rs:345-353`), where
    /// `Player::clear()` waits without a timeout for the output to pull (F1). Locked on the
    /// engine and decode threads only, never in the callback chain.
    player: Arc<Mutex<Option<Player>>>,
    /// The engine's volume as `f32` bits, read at each attach under `player`'s lock.
    volume: Arc<AtomicU32>,
    /// The output the next attach connects to: the engine's, shared by every session, replaced
    /// when the engine reopens the output after a loss (0.1.2, F1) and `None` while it is closed.
    /// Read once per attach by the decode thread, so a session restarted after a loss converts to
    /// the new output's format.
    output: OutputSlot,
    /// Set by the engine after it reopened the output (0.1.2, F1): the decode thread leaves its
    /// stream, ring and attach, whatever it is waiting on (a network read, or a full ring that a
    /// dead output no longer drains), and reconnects onto the new output. Cleared by the decode
    /// thread when it acts on it. Since beta item 1 (A4) the switch is a re-attach
    /// ([`Self::output_moved`]) instead; this one serves the lag bound (plan §3, review R6) and
    /// a Resume after a loss (merge B).
    restart: Arc<AtomicBool>,
    /// The generation of the output this session's `Player` is attached to, 0 with none (before
    /// the first attach, between a re-attach's drop and its attach, and from a stream's end to the
    /// reconnect's attach). Written by the decode
    /// thread under `player`'s lock; read by the engine, which writes `Playing` only while it
    /// equals [`Shared::open_generation`] (F6b).
    attached: Arc<AtomicU64>,
    shared: Shared,
}

/// One published output: what an attach connects to, and the open it came from.
#[derive(Clone)]
struct Published {
    mixer: Mixer,
    format: OutputFormat,
    /// [`Engine::output_generation`] of the open.
    generation: u64,
}

/// See [`SessionCtx::output`].
type OutputSlot = Arc<Mutex<Option<Published>>>;

#[cfg(test)]
thread_local! {
    /// Run by [`SessionCtx::await_output`] on this thread between its read of the slot and its
    /// read of `output_pending`: the window OCR finding 3 names, held open by a test.
    static BETWEEN_SLOT_AND_PENDING: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
    /// Run by [`SessionCtx::attach`] on this thread between its read of `paused` and its state
    /// write: the window the F6 review's finding 4 names (a pause landing there was lost).
    static ATTACH_BEFORE_WRITE: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
    /// Run by [`Engine::resume`] on this thread once it has lowered `paused`, before its state
    /// write: whatever the decode thread writes there is no longer held as `Paused` (the F6
    /// review's finding 1, the 0.1.7 review's finding 3).
    static RESUME_BEFORE_WRITE: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

impl SessionCtx {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// The output for an attach: the slot's, waited for while an open is coming and the session
    /// is not cancelled (polled every 20 ms; the wait is the owner's, at most the fresh device's
    /// 3 s plus the drop). `None` once the slot is empty with nothing coming, or on cancel. The
    /// flag is `output_pending`, not "the owner is not `Open`" (OCR f2-1): that holds for `Closed`
    /// too, where a loss pause keeps a live session for as long as it lasts.
    ///
    /// The slot is read again after `output_pending` reads down (F6b, OCR finding 3): an open
    /// fills the slot and then lowers the flag ([`Engine::feed`]), so one landing between the two
    /// reads used to return `None`, and the decode thread left a live session in `Buffering` for
    /// ever. Down means the slot is final: filled by that open, or empty for good.
    fn await_output(&self) -> Option<Published> {
        loop {
            if let Some(out) = lock(&self.output).clone() {
                return Some(out);
            }
            #[cfg(test)]
            BETWEEN_SLOT_AND_PENDING.with_borrow(|hook| {
                if let Some(hook) = hook {
                    hook();
                }
            });
            if self.cancelled() {
                return None;
            }
            if !self.shared.output_pending.load(Ordering::Relaxed) {
                return lock(&self.output).clone();
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Whether the output open now is another than the one this session is attached to (F6b):
    /// the decode thread then re-attaches. Two atomic loads, read per sample; never true while
    /// the owner is not `Open`, or once this session is on the open output.
    fn output_moved(&self) -> bool {
        let open = self.shared.open_generation.load(Ordering::Relaxed);
        open != 0 && open != self.attached.load(Ordering::Relaxed)
    }

    /// Whether this session's `Player` is on the output that is open now: the invariant's
    /// condition for `Playing` (F6b). False while the owner is not `Open`.
    fn on_open_output(&self) -> bool {
        let open = self.shared.open_generation.load(Ordering::Relaxed);
        open != 0 && open == self.attached.load(Ordering::Relaxed)
    }

    /// Ends the session: its flag, its download, its generation, and its `Player`, dropped here,
    /// which silences it within 5 ms of output (rodio applies `stopped` in `periodic_access`) and
    /// never waits (F1).
    fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(token) = lock(&self.download).take() {
            token.cancel();
        }
        self.shared.end_session(self.generation);
        drop(lock(&self.player).take());
    }

    /// The decode thread's attach: publish `player` as the session's, at the engine's volume,
    /// playing unless the user paused, and the state that goes with it (`Paused`, or
    /// [`Shared::write_attached`]'s). Decided and written under `player`'s lock, so it cannot
    /// interleave with the engine's [`Self::cancel`], pause, resume or volume: a session already
    /// cancelled gets no player (`false`; this one is dropped), and a volume or pause the engine
    /// set before taking the lock is read here; one that begins meanwhile waits for the lock and
    /// writes its state after this one (F7). The previous attach's player, if any, is dropped.
    /// `out` is the output attached to; its generation is recorded as [`Self::attached`].
    fn attach(&self, player: Player, out: &Published) -> bool {
        let mut slot = lock(&self.player);
        if self.cancelled() {
            return false;
        }
        player.set_volume(f32::from_bits(self.volume.load(Ordering::Relaxed)));
        let paused = self.shared.paused.load(Ordering::Relaxed);
        if !paused {
            player.play();
        }
        drop(slot.replace(player));
        self.attached.store(out.generation, Ordering::Relaxed);
        log::info!(
            "attached sample_rate={} channels={}",
            out.format.sample_rate,
            out.format.channels
        );
        // The state, from the same read of `paused` that played or held the `Player`, and
        // written before the lock is released (F7, the F6 review's finding 4): the engine's
        // `pause` and `resume` reach the `Player` through this lock, so one that begins here
        // finishes after this write and has the last word. Read after the lock, the engine's
        // pause could finish in between and be overwritten with `Playing`; read before it, the
        // `Player` could be left playing under `Paused`. `Playing` only if the output attached to
        // is the one open now (F6b; review R1): an attach on the stale slot during a switch holds
        // `Buffering`, and this thread re-attaches when it sees the new output's generation.
        #[cfg(test)]
        ATTACH_BEFORE_WRITE.with_borrow(|hook| {
            if let Some(hook) = hook {
                hook();
            }
        });
        if paused {
            self.set_state(PlaybackState::Paused);
        } else {
            self.shared.write_attached(self.generation, out.generation);
        }
        drop(slot);
        true
    }

    /// Drop the current attach's `Player` (two atomic stores, silence within 5 ms, never a wait):
    /// the re-attach's first step. The session is attached to nothing until its next attach.
    fn drop_player(&self) {
        let mut slot = lock(&self.player);
        self.attached.store(0, Ordering::Relaxed);
        drop(slot.take());
    }

    /// `f` on the current attach's player, if there is one.
    fn with_player(&self, f: impl FnOnce(&Player)) {
        if let Some(p) = lock(&self.player).as_ref() {
            f(p);
        }
    }

    /// A state update from this session, dropped once the session is over so a stale decode
    /// thread can neither overwrite the state of its successor nor take its `Started`. The
    /// decision is `Shared::write_state`'s, under its lock — a flag read here and a write there
    /// left a window for the engine thread's `cancel` + `begin_session` between the two
    /// (`/code-review` finding 1, 2026-09-23).
    fn set_state(&self, s: PlaybackState) {
        self.shared.write_state(Some(self.generation), s);
    }

    /// A session event from this session, dropped once the session is over
    /// ([`Shared::emit_from`]).
    fn emit(&self, ev: EngineEvent) {
        self.shared.emit_from(self.generation, ev);
    }

    fn sleep_cancellable(&self, d: Duration) {
        let deadline = Instant::now() + d;
        while Instant::now() < deadline && !self.cancelled() {
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn ring_stats(&self) -> Option<Arc<RingStats>> {
        lock(&self.ring).clone()
    }
}

/// The one format every session is converted to before the EQ: the output sink's own rate and
/// channel count, read from `MixerDeviceSink::config()` when the sink opens (rodio 0.23.0 builds
/// the mixer from that config, `stream.rs:494`). Fixed for the life of the sink.
///
/// Why a session converts itself (defect A, measured 2026-09-24, ONDAR.md): rodio's mixer wraps
/// the `Player`'s whole queue in **one** `UniformSourceIterator` (`mixer.rs:62`), which reads its
/// input's rate and channels only when a span ends. `RingSource` has no span end, so that
/// converter kept the first station's format for the whole process, and every later station
/// played at the wrong speed. Every chain now reports this format, so the mixer's converter
/// is an identity whatever it locked to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OutputFormat {
    pub(crate) channels: ChannelCount,
    pub(crate) sample_rate: SampleRate,
}

/// A session's source chain: the ring, converted to the output's fixed format, then the EQ. The
/// converter sits **before** the EQ so the EQ (and, from M5, the spectrum) always runs at one
/// rate. Built per ring, at attach, on the decode thread: `UniformSourceIterator` bootstraps once
/// from the ring's rate and channels (its span is `None`), which is right precisely because it
/// is per session; when the rates differ, its construction reads two frames, and the ring is at
/// `fill_target` here, so it never reads an empty ring or counts a false underrun.
fn output_chain(
    src: RingSource,
    out: OutputFormat,
    gains: EqGains,
) -> Equalizer<UniformSourceIterator<RingSource>> {
    Equalizer::new(
        UniformSourceIterator::new(src, out.channels, out.sample_rate),
        gains,
    )
}

/// The output stream's error callback. It runs on cpal's own thread, never in the data callback,
/// so a log line here is outside `.claude/rules/audio.md` 15. On rodio 0.23.0 / cpal 0.18.2 a
/// stream pinned to a device (beta item 1, merge A) never follows the default, so a
/// `DeviceChanged` from it is unexpected: WARN, as every other kind. `DeviceNotAvailable` and
/// `StreamInvalidated` also reach the owner through the open's signal (`output.rs`).
pub(crate) fn log_output_error(e: &rodio::CpalError) {
    log::warn!("output stream error: {:?}: {e}", e.kind());
}

/// A `Play`'s arguments, kept by the engine for the paused close's replay (M5e1).
struct PlayArgs {
    url: String,
    station_id: String,
    bitrate_kbps: Option<u32>,
}

/// A play the paused close ended (M5e1), with whether its session had sent `Started`: one paused
/// before it ever played has not, and its replay must (merge B, finding 2).
struct Parked {
    args: PlayArgs,
    started: bool,
}

struct Engine {
    shared: Shared,
    client: reqwest::Client,
    rt: tokio::runtime::Runtime,
    /// How the output is opened: the default device in production, a bare mixer in the tests.
    opener: Box<dyn OutputOpener>,
    /// The open output, from the first `play` on: its mixer, its format (see
    /// [`OutputFormat`]) and the guard that keeps the device open.
    opened: Option<Opened>,
    /// The output owner's state ([`decide_output`], beta item 1): which device is held, released,
    /// waited for. `opened` is `Some` only while it is `Open`.
    owner: OutputState,
    /// Counts opens; an open's [`OutputSignal`] carries its number, so a late message from an
    /// output already replaced is ignored.
    output_generation: u64,
    /// The output channel ([`Self::drain_output_events`]): the open stream's callbacks, the drop
    /// thread, the watcher.
    output_tx: Sender<OutputMsg>,
    output_rx: Receiver<OutputMsg>,
    /// The message of the last `Action::Fail` applied, read back by [`Self::ensure_output`].
    output_failed: Option<String>,
    /// Events produced while the owner's actions are applied (`open_output`'s `Opened`, a
    /// `pause()`'s `Pause`), handled after them, in order (OCR a3-4/8: `feed` is not re-entrant).
    output_queue: VecDeque<OutputEvent>,
    /// Set while [`Self::feed`] drains the queue.
    feeding: bool,
    /// The owner's wait for a device that appeared at the change, and the pause before the one
    /// retry of a failed start; on the engine so a test harness can shorten them.
    fresh_wait: Duration,
    retry_delay: Duration,
    /// The owner's bound on a release's drop and its hold for a default that reads as none
    /// (F6a); on the engine for the same reason.
    release_limit: Duration,
    no_default_hold: Duration,
    /// When the owner left `Open` (the release), for the lag the re-attach adds.
    switch_began: Option<Instant>,
    /// How far behind live the session's audio is estimated to be, at most, from its re-attaches
    /// (each adds the time the output was away, plan §3 / review R6; see [`MAX_LAG`]): reset by a
    /// new session and by any reconnect. Past [`Self::max_lag`] a switch reconnects instead.
    lag_estimate: Duration,
    /// [`MAX_LAG`], on the engine so a test harness can shorten it.
    max_lag: Duration,
    /// The mixer and format every session's next attach uses; see [`SessionCtx::output`].
    output_slot: OutputSlot,
    session: Option<SessionCtx>,
    /// As `f32` bits; every session's attach reads it ([`SessionCtx::attach`]).
    volume: Arc<AtomicU32>,
    /// When the current session last transitioned into `Playing`, as observed by `tick()`.
    /// Drives the "reset backoff after `STABLE_AFTER` of continuous playback" rule.
    playing_since: Option<Instant>,
    /// State as of the last `tick()`, used only to detect transitions into `Playing`.
    last_state: PlaybackState,
    /// The `RingStats` `tick()` is currently tracking. Compared by pointer each tick: a
    /// change (including from `None`) means a fresh ring just attached (first connect or a
    /// reconnect), and `last_underruns`/`ready_ticks`/`underrun_ticks` all reset — a stale
    /// ring's counts must never leak into a new one's.
    current_ring: Option<Arc<RingStats>>,
    /// `stats.underruns` as of the last tick for `current_ring`. `new_underrun` is derived by
    /// comparing against this, not by clearing a flag — see `RingStats::underruns`.
    last_underruns: u64,
    /// Consecutive ticks with the ring refilled past threshold and no new underrun; reset to
    /// 0 on any tick that fails either condition. Must reach the dwell threshold before
    /// `tick()` resumes output.
    ready_ticks: u32,
    /// The dwell chosen when the current `Buffering` wait began, held for its duration so a
    /// rolling prune cannot shorten it mid-wait. `None` outside `Buffering`. See
    /// [`dwell_for_tick`].
    latched_dwell: Option<u32>,
    /// `RingStats::pushed` as of the last tick, and how many consecutive ticks it has not
    /// advanced. Drives the watchdog; see [`advance_progress`].
    last_pushed: u64,
    ticks_since_progress: u32,
    /// Cached at construction — see [`watchdog_ticks`].
    watchdog_ticks: u32,
    /// The output's progress, F1 instrument 7d; see [`OutputWatch`]. Reset on a new ring.
    output_watch: OutputWatch,
    /// [`OUTPUT_STALL_TICKS`], on the engine so a test harness can shorten it.
    output_stall_ticks: u32,
    /// 7d's reopen latch (0.1.2, decision 5): set when a stall reopened the output, cleared when
    /// an output pulls again or the user plays a station (R2). It lives on the engine, not in [`OutputWatch`], because the
    /// reopen restarts the session onto a new ring, which resets the watch; see [`stall_reopen`].
    stall_reopened: bool,
    /// [`OUTPUT_IDLE_CLOSE`], on the engine so a test harness can shorten it.
    output_idle_close: Duration,
    /// When the output became closable, as [`output_close`] keeps it; `None` while it is not.
    idle_since: Option<Instant>,
    /// Whether the default-output watcher runs: from an open's `start_watch` to
    /// [`Self::close_output`]. It outlives the output when a switch fails (`Error`, `Closed`),
    /// and is then stopped at the idle limit like an open output (F6c, OCR finding 8).
    watching: bool,
    /// The `Play` of the live session (M5e1), kept for the paused close to park.
    live_play: Option<PlayArgs>,
    /// The `Play` a paused close ended, which `resume` replays; see [`Engine::resume`].
    parked: Option<Parked>,
    /// Monotonic tick counter for `current_ring`'s lifetime, used to window `underrun_ticks`.
    tick_index: u64,
    /// `tick_index` of each underrun event still within `UNDERRUN_WINDOW_TICKS`, oldest
    /// first. Its length is `recent_underruns`, which lengthens the resume dwell after
    /// repeated underruns rather than only reacting to the most recent one.
    underrun_ticks: VecDeque<u64>,
    /// The session's `reconnect_count` `tick()` is currently tracking, compared by pointer
    /// each tick (same idiom as `current_ring`) — a change means a new `Play`, so
    /// `last_reconnect_count` resets rather than leaking a previous session's count forward.
    current_reconnect_counter: Option<Arc<AtomicU64>>,
    /// `reconnect_count` as of the last tick for `current_reconnect_counter`; a change from
    /// this is what triggers `EngineEvent::Reconnect`.
    last_reconnect_count: u64,
}

impl Engine {
    fn new(shared: Shared, user_agent: &str) -> Self {
        Self::with_opener(shared, user_agent, Box::new(DeviceOpener::new()))
    }

    fn with_opener(shared: Shared, user_agent: &str, opener: Box<dyn OutputOpener>) -> Self {
        #[allow(
            clippy::expect_used,
            reason = "runtime construction at startup; the app cannot run without it"
        )]
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("ondar-net")
            .enable_all()
            .build()
            .expect("tokio runtime");
        let (output_tx, output_rx) = mpsc::channel();
        Self {
            shared,
            client: stream::build_client(user_agent),
            rt,
            opener,
            opened: None,
            owner: OutputState::closed(),
            output_generation: 0,
            output_tx,
            output_rx,
            output_failed: None,
            output_queue: VecDeque::new(),
            feeding: false,
            fresh_wait: fresh_wait_override().map_or(
                crate::output::owner::FRESH_DEVICE_WAIT,
                |d| {
                    log::info!(
                        "fresh-device wait overridden: {} ms (ONDAR_TEST_FRESH_WAIT_MS)",
                        d.as_millis()
                    );
                    d
                },
            ),
            retry_delay: crate::output::owner::RETRY_DELAY,
            release_limit: crate::output::owner::RELEASE_LIMIT,
            no_default_hold: crate::output::owner::NO_DEFAULT_HOLD,
            switch_began: None,
            lag_estimate: Duration::ZERO,
            max_lag: MAX_LAG,
            output_slot: Arc::new(Mutex::new(None)),
            session: None,
            volume: Arc::new(AtomicU32::new(1.0_f32.to_bits())),
            playing_since: None,
            last_state: PlaybackState::Idle,
            current_ring: None,
            last_underruns: 0,
            ready_ticks: 0,
            latched_dwell: None,
            last_pushed: 0,
            ticks_since_progress: 0,
            watchdog_ticks: watchdog_ticks(),
            output_watch: OutputWatch::default(),
            output_stall_ticks: OUTPUT_STALL_TICKS,
            stall_reopened: false,
            output_idle_close: OUTPUT_IDLE_CLOSE,
            idle_since: None,
            watching: false,
            live_play: None,
            parked: None,
            tick_index: 0,
            underrun_ticks: VecDeque::new(),
            current_reconnect_counter: None,
            last_reconnect_count: 0,
        }
    }

    fn run(mut self, rx: &Receiver<AudioCommand>) {
        loop {
            match rx.recv_timeout(TICK_INTERVAL) {
                Ok(AudioCommand::Play {
                    url,
                    station_id,
                    bitrate_kbps,
                }) => self.play(&url, &station_id, bitrate_kbps),
                Ok(AudioCommand::Pause) => self.pause(),
                Ok(AudioCommand::Resume) => self.resume(),
                Ok(AudioCommand::TogglePlayPause) => self.toggle(),
                Ok(AudioCommand::Stop) => self.stop(),
                Ok(AudioCommand::SetVolume(v)) => self.set_volume(v),
                Err(RecvTimeoutError::Timeout) => {}
                // Handle dropped: shut down cleanly.
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.drain_output_events();
            self.tick();
        }
        self.stop();
        self.close_output(true);
    }

    /// Close the output, at shutdown (`join`) or after [`OUTPUT_IDLE_CLOSE`] with no session: the
    /// slot emptied (no attach may use it), the owner told (`IdleClose`: an open output is
    /// released, a pending open cancelled), and the watcher stopped (review R8: an idle Ondar polls
    /// nothing; OCR a3-1: the idle close only tells it, the shutdown waits for it). The next
    /// `play`'s `ensure_output` opens again and starts the watcher again.
    fn close_output(&mut self, join: bool) {
        *lock(&self.output_slot) = None;
        self.feed(OutputEvent::IdleClose);
        self.opener.stop_watch(join);
        self.watching = false;
    }

    /// Release the open output off the engine thread (0.1.2 decision 3): the device's dispose
    /// took 74-289 ms on a live device (measured 2026-10-30), and the engine thread never waits on
    /// the output. The thread owns the guard and, once it is dropped, reports `Dropped` with the
    /// open's generation: the owner opens nothing before that message (F9's P2f: a new unit
    /// created before the old is destroyed stays dead). The output slot is left as it is: a
    /// reopen replaces it only once the new output is open (R1).
    fn release_output(&mut self) {
        let Some(opened) = self.opened.take() else {
            return;
        };
        let guard = opened.guard;
        let signal = OutputSignal::new(self.output_tx.clone(), self.output_generation);
        let inline = signal.clone();
        // A refused thread drops the guard here instead, on this thread: slower, not wrong.
        if let Err(e) = thread::Builder::new()
            .name("ondar-sink-drop".into())
            .spawn(move || {
                drop(guard);
                signal.fire(OutputEvent::Dropped);
            })
        {
            log::warn!("output close thread refused ({e}); closing on the engine thread");
            inline.fire(OutputEvent::Dropped);
        }
    }

    /// Buffering supervision. Runs on every wake-up of the engine thread (every
    /// `TICK_INTERVAL`, or right after handling a command), so starvation is noticed even
    /// while the decode thread is blocked on a stalled network read — unlike the old design,
    /// which detected it inside the decode loop and so never noticed a hang at all.
    fn tick(&mut self) {
        let current = self.shared.state();
        // A reconnect of any kind plays live again (the lag bound, R6).
        if matches!(current, PlaybackState::Reconnecting { .. }) {
            self.lag_estimate = Duration::ZERO;
        }
        if current == PlaybackState::Playing {
            if self.last_state != PlaybackState::Playing {
                self.playing_since = Some(Instant::now());
            }
        } else {
            self.playing_since = None;
        }
        self.last_state = current.clone();

        // Before the session's early return: the close is for an engine with no session. There
        // is something to close while an output is open, and also while the watcher runs with
        // the owner at rest (`Closed` after a failed switch, `NoDefault`, a Stop inside a wait):
        // an idle Ondar polls nothing (F6c, OCR finding 8).
        let has_output = self.opened.is_some();
        let (close, idle_since) = output_close(
            &current,
            self.session.is_some(),
            has_output || (self.watching && self.owner.at_rest()),
            self.idle_since,
            Instant::now(),
            self.output_idle_close,
        );
        self.idle_since = idle_since;
        match close {
            Close::Keep => {}
            Close::Release => {
                self.close_output(false);
                if has_output {
                    log::info!(
                        "output closed after {} s with no session",
                        self.output_idle_close.as_secs()
                    );
                } else {
                    log::info!(
                        "output watcher stopped after {} s with no session and no output",
                        self.output_idle_close.as_secs()
                    );
                }
            }
            Close::ReleaseAndPark => {
                // The session ends before the slot is emptied, so no live decode thread can read
                // the `None` slot (R1). No state write: it stays `Paused`, `shared.paused` set.
                self.cancel_session();
                let started = lock(&self.shared.session).started;
                self.parked = self.live_play.take().map(|args| Parked { args, started });
                self.close_output(false);
                log::info!(
                    "output closed after {} s paused; the session ended, resume replays it",
                    self.output_idle_close.as_secs()
                );
            }
        }

        let Some(session) = self.session.clone() else {
            return;
        };

        // A different counter than last tick means a new `Play` session; reset so a previous
        // session's count can't leak into this one's first delta.
        let is_new_session = !self
            .current_reconnect_counter
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, &session.reconnect_count));
        if is_new_session {
            self.current_reconnect_counter = Some(session.reconnect_count.clone());
            self.last_reconnect_count = session.reconnect_count.load(Ordering::Relaxed);
        }
        let reconnect_count = session.reconnect_count.load(Ordering::Relaxed);
        if reconnect_count != self.last_reconnect_count {
            self.last_reconnect_count = reconnect_count;
            session.emit(EngineEvent::Reconnect(ReconnectInfo {
                count: reconnect_count,
            }));
        }

        // The build bound (defect B), before the ring's early return: a session that is
        // building has no ring yet, and a bound behind that return would never run. The engine
        // keeps no build state: every duration comes from the decode thread's stamps for the
        // build the word names (review fixes F1, finding 6), so no build can read another's.
        let word = session.clock.word();
        if build::phase_of(word) == build::phase::PROBING {
            let inputs = session.clock.inputs(reconnect_count);
            let outcome = decide_tick(
                &current,
                TickInputs {
                    build: Some(inputs),
                    ..Default::default()
                },
            );
            if let Some(Transition::FailBuild(cause)) = outcome.transition {
                Self::fail_build(&session, word, cause, &inputs);
            }
            return;
        }

        let Some(stats) = session.ring_stats() else {
            return;
        };

        self.tick_index += 1;

        // A different ring than last tick (including no ring at all last tick) means a fresh
        // connection just attached — first connect or a reconnect. Its RingStats starts at
        // underruns == 0; carrying over a previous ring's counts would misfire new_underrun.
        let is_new_ring = !self
            .current_ring
            .as_ref()
            .is_some_and(|r| Arc::ptr_eq(r, &stats));
        let current_underruns = stats.underruns.load(Ordering::Relaxed);
        if is_new_ring {
            self.current_ring = Some(stats.clone());
            self.last_underruns = current_underruns;
            self.ready_ticks = 0;
            self.latched_dwell = None;
            self.last_pushed = stats.pushed.load(Ordering::Relaxed);
            self.ticks_since_progress = 0;
            self.underrun_ticks.clear();
            self.output_watch = OutputWatch::new(stats.pulled.load(Ordering::Relaxed));
        }
        let new_underrun = current_underruns > self.last_underruns;
        self.last_underruns = current_underruns;

        if new_underrun {
            self.underrun_ticks.push_back(self.tick_index);
        }
        while self
            .underrun_ticks
            .front()
            .is_some_and(|&t| self.tick_index - t >= u64::from(UNDERRUN_WINDOW_TICKS))
        {
            self.underrun_ticks.pop_front();
        }
        // saturates: more underruns than u32 holds is already the maximum alarm
        let recent_underruns = u32::try_from(self.underrun_ticks.len()).unwrap_or(u32::MAX);

        let fill = stats.fill.load(Ordering::Relaxed);
        if is_refilled(fill, stats.capacity) && !new_underrun {
            self.ready_ticks = self.ready_ticks.saturating_add(1);
        } else {
            self.ready_ticks = 0;
        }

        let user_paused = self.shared.paused.load(Ordering::Relaxed);
        let stable = self
            .playing_since
            .is_some_and(|t| t.elapsed() >= STABLE_AFTER);

        advance_progress(
            &mut self.last_pushed,
            &mut self.ticks_since_progress,
            stats.pushed.load(Ordering::Relaxed),
        );
        let pulled = stats.pulled.load(Ordering::Relaxed);
        let progressed = pulled != self.output_watch.last_pulled;
        let stall = self
            .output_watch
            .tick(&current, pulled, self.output_stall_ticks);
        self.report_output_stall(stall);
        let (reopen, latched) = stall_reopen(stall, progressed, self.stall_reopened);
        self.stall_reopened = latched;
        // Only an output this engine opened (the supervised test harness has none): the
        // backstop reopen goes through the owner, old unit gone first (`Reopen`).
        if reopen && matches!(self.owner, OutputState::Open { .. }) {
            log::warn!("output lost (the output pulled nothing while playing); reopening it");
            self.feed(OutputEvent::Reopen);
            return;
        }

        let dwell = dwell_for_tick(
            &mut self.latched_dwell,
            current == PlaybackState::Buffering,
            recent_underruns,
        );

        let outcome = decide_tick(
            &current,
            TickInputs {
                new_underrun,
                fill,
                capacity: stats.capacity,
                user_paused,
                output_switching: self.shared.open_generation.load(Ordering::Relaxed) == 0,
                unattached: !session.on_open_output(),
                stable,
                ready_ticks: self.ready_ticks,
                dwell,
                ticks_since_progress: self.ticks_since_progress,
                watchdog_ticks: self.watchdog_ticks,
                build: None,
            },
        );

        match outcome.transition {
            Some(Transition::PauseAndBuffer) => {
                log::debug!("underrun: pausing output until the ring refills");
                session.with_player(Player::pause);
                session.set_state(PlaybackState::Buffering);
            }
            Some(Transition::ResumePlaying) => {
                session.with_player(Player::play);
                session.set_state(PlaybackState::Playing);
            }
            Some(Transition::ResumePaused) => {
                session.set_state(PlaybackState::Paused);
            }
            Some(Transition::FailSession) => {
                log::warn!(
                    "watchdog: {} ticks buffering with no decode progress; failing the session",
                    self.ticks_since_progress
                );
                // Cancel in place, never `take()`. Whether this actually unblocks a read parked
                // in `stream-download` is the one unverified link in the chain, and `take()`
                // would remove the token that `SessionCtx::cancel` needs — so a watchdog that
                // failed to work would also have removed the user's Stop as an escape hatch.
                // `CancellationToken::cancel` takes `&self`; there is no reason to remove it.
                if let Some(t) = lock(&session.download).as_ref() {
                    t.cancel();
                }
                // Give the recovery a full window before firing again.
                self.ticks_since_progress = 0;
            }
            // `FailBuild` is returned only while probing, which is handled above and returns.
            Some(Transition::FailBuild(_)) | None => {}
        }
        if outcome.reset_backoff {
            lock(&session.backoff).reset();
        }
    }

    /// F1 instrument 7d: one WARN when the state is `Playing` and the output has pulled nothing
    /// for `output_stall_ticks`, then one INFO when it pulls again. Logged here, on the engine
    /// thread, never in the callback chain (audio.md 14–15).
    fn report_output_stall(&self, action: StallAction) {
        match action {
            StallAction::Warn => {
                let station = lock(&self.shared.session)
                    .station_id
                    .clone()
                    .unwrap_or_default();
                let format = self.opened.as_ref().map(|o| o.format).map_or_else(
                    || "output not opened here".to_string(),
                    |o| format!("output {} Hz, {} ch", o.sample_rate, o.channels),
                );
                log::warn!(
                    "output stalled: nothing pulled for {:.1} s while playing station_id={station} \
                     ({format}); the output device may be gone",
                    f64::from(self.output_stall_ticks) * TICK_INTERVAL.as_secs_f64()
                );
            }
            StallAction::Resumed => {
                log::info!("output resumed: pulling again after the stall warning");
            }
            StallAction::None => {}
        }
    }

    /// The build bound fired: take the build from the decode thread with the one swap, from the
    /// exact `word` this tick read, and only if that won, cancel the download in place (as
    /// `FailSession` does, never `take()`, so a later Stop still finds the token). The cancel
    /// returns a blocked `build()` in about 1 ms (Step 0, S1); the decode thread's own swap then
    /// fails and reads the cause from the phase. A lost swap means `build()` returned first, or
    /// a new build began (another seq): nothing to do.
    ///
    /// **Lock scope and order:** `download` is the only lock taken, and it is held from the swap
    /// through the cancel. The decode thread stores the next build's token under the same lock,
    /// and only after its own swap for this build has failed, so the token cancelled here is
    /// this build's — never the next open's (finding 6, which the ≥ 1 s backoff used to cover).
    /// Nothing inside blocks: the swap, and `CancellationToken::cancel`, which is synchronous.
    /// The log line waits until the lock is dropped.
    fn fail_build(session: &SessionCtx, word: u64, cause: BuildCause, inputs: &BuildInputs) {
        let download = lock(&session.download);
        if !session.clock.bound(word, cause, inputs) {
            return;
        }
        if let Some(t) = download.as_ref() {
            t.cancel();
        }
        drop(download);
        log::warn!(
            "build bound: {cause:?} after {:.2} s (first byte {}, longest gap {:.2} s, {} \
             reconnects); cancelling the download",
            inputs.since_start.as_secs_f64(),
            inputs.since_first_byte.map_or_else(
                || "none".to_string(),
                |d| format!("{:.2} s ago", d.as_secs_f64())
            ),
            inputs.longest_gap.as_secs_f64(),
            inputs.reconnects
        );
    }

    /// An output for the session that is starting: the owner is asked for one (`Play`). `Open`
    /// is reused; `Closed` opens the current default now (or, inside a fresh device's window,
    /// after it, review R2); `Releasing` and `Waiting` keep the slot's stale pair for the attach
    /// (R1 of the 0.1.2 review: never empty while replaced) and the re-attach follows the open.
    /// `Err` only when the owner failed (no device at all, or the open failed twice): the state
    /// is already `Error { code: Device }`.
    fn ensure_output(&mut self) -> Result<(), String> {
        if matches!(self.owner, OutputState::Open { .. }) {
            return Ok(());
        }
        self.output_failed = None;
        self.feed(OutputEvent::Play);
        self.output_failed.take().map_or(Ok(()), Err)
    }

    /// Drain the output channel into the owner: a message from an output already replaced (an
    /// older generation) is dropped; the watcher's carry none. Then the owner's clock, while it
    /// needs one (a wait for a device, a release's deadline, the search for a default).
    fn drain_output_events(&mut self) {
        while let Ok(msg) = self.output_rx.try_recv() {
            if msg.generation.is_some_and(|g| g != self.output_generation) {
                continue;
            }
            if msg.event == OutputEvent::DeviceGone {
                log::warn!("output lost (the output device is gone)");
            }
            self.feed(msg.event);
        }
        if self.owner.needs_tick() {
            self.feed(OutputEvent::Tick);
        }
    }

    /// One event through the owner's table, its actions applied in order; the host is asked only
    /// by the cells that need it (`Host`, the chat's C2). An event produced while the actions run
    /// (`open_output`'s `Opened`, a `pause()`'s `Pause`) is queued and handled after them, so no
    /// action runs inside another's (OCR a3-4/8).
    fn feed(&mut self, event: OutputEvent) {
        self.output_queue.push_back(event);
        if self.feeding {
            return;
        }
        self.feeding = true;
        while let Some(event) = self.output_queue.pop_front() {
            let env = Env {
                now: Instant::now(),
                fresh_wait: self.fresh_wait,
                retry_delay: self.retry_delay,
                release_limit: self.release_limit,
                no_default_hold: self.no_default_hold,
            };
            let (state, actions) = decide_output(&self.owner, event, &env, &*self.opener);
            self.owner = state;
            // What the decode thread reads, ordered against the actions (F6b). Leaving `Open`:
            // the open generation is zeroed before the release and `SessionBuffering`, so no
            // attach writes `Playing` on the output being released (`Shared::write_attached`).
            // Entering it: `SessionReattach` publishes the generation with the slot.
            if self.owner.is_switching() {
                self.shared.open_generation.store(0, Ordering::Relaxed);
            }
            // "An open is coming" goes up before the actions and down after them: an attach
            // waiting on an empty slot never sees it down before the slot its open filled.
            if self.owner.open_pending() {
                self.shared.output_pending.store(true, Ordering::Relaxed);
            }
            for action in actions {
                self.apply(action);
            }
            if !self.owner.open_pending() {
                self.shared.output_pending.store(false, Ordering::Relaxed);
            }
        }
        self.feeding = false;
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::Release => {
                // The clock of a switch's "away", for the lag its re-attach adds; a release that
                // opens nothing (an idle close, a failure) times nothing (OCR a4-2).
                if self.owner.open_pending() {
                    self.switch_began.get_or_insert_with(Instant::now);
                } else {
                    self.switch_began = None;
                }
                self.release_output();
            }
            Action::Open { uid } => self.open_output(&uid),
            Action::SessionBuffering => {
                if self.session.is_some() {
                    self.shared.hold_buffering();
                }
            }
            Action::SessionPause => {
                // The slot is left as it is: a session that has not attached yet finds the
                // released output there, attaches paused, and goes on filling its ring. Emptied,
                // it would end the decode thread of a live session (`SessionCtx::await_output`).
                self.switch_began = None;
                if self.session.is_some() {
                    log::info!("the output device is gone; pausing");
                }
                self.pause();
            }
            Action::SessionReattach => {
                let away = self
                    .switch_began
                    .take()
                    .map_or(Duration::ZERO, |t| t.elapsed());
                // Only a session with a `Player` was playing when the output went away and has
                // a lag to add (OCR a4-1, a4-3): one that has not attached yet reads the new
                // output at its attach. The time away only (F6c): see `MAX_LAG`.
                // Decided before the output is published, so a `restart` is set before the decode
                // thread can see the new generation and begin a re-attach instead.
                // One already reconnecting live (a Resume after a loss) has none either.
                if let Some(session) = &self.session
                    && session.attached.load(Ordering::Relaxed) != 0
                    && !session.restart.load(Ordering::Relaxed)
                {
                    self.lag_estimate += away;
                    if self.lag_estimate > self.max_lag {
                        // The lag bound (R6): live again through the reconnect path (0.1.2, F1):
                        // the decode thread may be waiting on a full ring the released output no
                        // longer drains, so its download is cancelled in place.
                        log::info!(
                            "output replaced; the stream is {:.1} s behind live, reconnecting live",
                            self.lag_estimate.as_secs_f64()
                        );
                        self.lag_estimate = Duration::ZERO;
                        session.restart.store(true, Ordering::Relaxed);
                        if let Some(t) = lock(&session.download).as_ref() {
                            t.cancel();
                        }
                    } else {
                        // The re-attach (plan §3): the decode thread keeps its stream and every
                        // byte buffered while the output was away, drops its `Player`, and
                        // attaches a new ring on the new output at its format. No reconnect, no
                        // second `Started`. It begins when the thread sees the new generation.
                        log::info!(
                            "output replaced; the session re-attaches, {:.1} s behind live",
                            self.lag_estimate.as_secs_f64()
                        );
                    }
                }
                // The old ring's counts say nothing about the new output: the dwell starts again
                // with the ring the re-attach makes (OCR finding 4).
                self.current_ring = None;
                self.ready_ticks = 0;
                self.publish_output();
            }
            Action::Fail { message } => {
                *lock(&self.output_slot) = None;
                self.cancel_session();
                self.shared.set_state(PlaybackState::Error {
                    code: ErrorCode::Device,
                    message: message.clone(),
                });
                self.output_failed = Some(message);
            }
            Action::ReleaseAbandoned => {
                // The drop thread still holds the guard; nothing here can take it back.
                self.switch_began = None;
                log::warn!(
                    "output close abandoned: it did not return within {:.1} s",
                    self.release_limit.as_secs_f64()
                );
            }
        }
    }

    /// The open output, published to the sessions (F6b): the open generation first, then the
    /// slot, both under the slot's lock. An attach reads the slot under that lock, so a decode
    /// thread that saw the new generation ([`SessionCtx::output_moved`]) finds the new output in
    /// the slot, never the stale one; and one that attached from the slot finds its generation
    /// open ([`Shared::write_attached`]).
    fn publish_output(&mut self) {
        let Some(opened) = &self.opened else {
            return;
        };
        let mut slot = lock(&self.output_slot);
        self.shared
            .open_generation
            .store(self.output_generation, Ordering::Relaxed);
        *slot = Some(Published {
            mixer: opened.mixer.clone(),
            format: opened.format,
            generation: self.output_generation,
        });
    }

    /// The open itself, synchronous on this thread (9–318 ms measured 2026-11-19; a start that
    /// fails returns after ~1.5 s, review R7), answered to the owner at once. A success keeps the
    /// guard and starts the watcher; the owner's `SessionReattach` publishes the output.
    fn open_output(&mut self, uid: &str) {
        self.output_generation += 1;
        let signal = OutputSignal::new(self.output_tx.clone(), self.output_generation);
        let started = Instant::now();
        match self.opener.open(uid, signal) {
            Ok(opened) => {
                log::info!(
                    "output opened uid={uid} sample_rate={} channels={} took_ms={}",
                    opened.format.sample_rate,
                    opened.format.channels,
                    started.elapsed().as_millis()
                );
                self.opened = Some(opened);
                // Seeded with the UID just opened (F6b, OCR finding 5): a default that moved
                // during the open, or during a failed start and its retry, is the watcher's
                // first report instead of its silent seed.
                self.opener.start_watch(self.output_tx.clone(), uid);
                self.watching = true;
                self.feed(OutputEvent::Opened { uid: uid.into() });
            }
            Err(OpenError { message, cause }) => {
                log::warn!(
                    "output open failed uid={uid} after {} ms: {cause}",
                    started.elapsed().as_millis()
                );
                self.feed(OutputEvent::OpenFailed {
                    uid: uid.into(),
                    message,
                });
            }
        }
    }

    /// The receipt line comes first (F1 instrument 7a, 0.1.1), before `cancel_session`. Until
    /// 0.1.2 the output's `Player::clear()` came next, which waits without a timeout for the
    /// output to drain and so never returned once the output had stopped pulling (F1,
    /// `_handover/v011-f1-reads-2026-10-26.md`). Now the previous station is silenced by
    /// dropping its session's `Player` in `cancel_session`, which does not wait. The
    /// `play station_id=…` line further down means "the session started". A bad URL or a device
    /// that will not open ends without that line, but with an Error state, which `write_state`
    /// logs at WARN (`playback error: …`, 0.1.1 item 9c).
    fn play(&mut self, url: &str, station_id: &str, bitrate_kbps: Option<u32>) {
        log::info!("play received station_id={station_id}");
        // A new station: a paused close's parked play is forgotten.
        self.parked = None;
        self.start_session(
            PlayArgs {
                url: url.to_string(),
                station_id: station_id.to_string(),
                bitrate_kbps,
            },
            false,
        );
    }

    /// A new session for `args`: a `Play`'s (`started` false), or the resume's replay of a paused
    /// close (`started` as the ended session left it, so one listening sends one `Started`;
    /// audio.md 7).
    fn start_session(&mut self, args: PlayArgs, started: bool) {
        // A new session is a new stall episode (R2): 7d's latch must not outlive the station it
        // was set for, or a reopen that landed on a dead output would leave every later station
        // silent with no reopen until a relaunch. Here, not in `cancel_session`: `stop` plays
        // nothing, so it needs no episode, and the next session clears it anyway.
        self.stall_reopened = false;
        self.lag_estimate = Duration::ZERO;
        // A new session starts live: a release before it is not its lag (OCR a4-2).
        self.switch_began = None;
        self.cancel_session();
        let generation = self.shared.begin_session(args.station_id.clone(), started);
        self.shared.paused.store(false, Ordering::Relaxed);
        let station_id = args.station_id.clone();
        let bitrate_kbps = args.bitrate_kbps;

        let url = match stream::parse_url(&args.url) {
            Ok(u) => u,
            Err(e) => {
                self.shared.set_state(PlaybackState::Error {
                    code: e.code,
                    message: e.message,
                });
                return;
            }
        };
        if let Err(message) = self.ensure_output() {
            self.shared.set_state(PlaybackState::Error {
                code: ErrorCode::Device,
                message,
            });
            return;
        }

        let prefetch = stream::prefetch_bytes(bitrate_kbps);
        let ctx = SessionCtx {
            cancel: Arc::new(AtomicBool::new(false)),
            download: Arc::new(Mutex::new(None)),
            ring: Arc::new(Mutex::new(None)),
            backoff: Arc::new(Mutex::new(Backoff::default())),
            reconnect_count: Arc::new(AtomicU64::new(0)),
            generation,
            clock: Arc::new(BuildClock::new(BuildBounds::for_prefetch(prefetch))),
            player: Arc::new(Mutex::new(None)),
            volume: self.volume.clone(),
            output: self.output_slot.clone(),
            restart: Arc::new(AtomicBool::new(false)),
            attached: Arc::new(AtomicU64::new(0)),
            shared: self.shared.clone(),
        };
        self.session = Some(ctx.clone());
        self.live_play = Some(args);
        self.shared.set_state(PlaybackState::Connecting);

        let client = self.client.clone();
        let handle = self.rt.handle().clone();
        log::info!(
            "play station_id={station_id} bitrate_kbps={bitrate_kbps:?} prefetch_bytes={prefetch}"
        );
        // The OS refused a thread: the app cannot run (.claude/rules/rust.md, the exemption).
        #[allow(
            clippy::expect_used,
            reason = "thread spawn per play; the OS refused a thread"
        )]
        let _decode = thread::Builder::new()
            .name(format!("ondar-decode:{station_id}"))
            .spawn(move || run_session(&ctx, &url, &client, &handle, prefetch))
            .expect("spawn decode thread");
    }

    /// A Pause counts in every state with a session (merge B, D2): in flight, it holds against
    /// whatever the decode thread does next ([`Shared::write_with`]) until Resume, Stop or a play.
    /// A session that is over (`Error`; the decode thread has returned) is not paused: `Paused`
    /// would offer a Resume that nothing answers.
    fn pause(&mut self) {
        if let Some(s) = &self.session
            && has_live_session(&self.shared.state())
        {
            self.shared.paused.store(true, Ordering::Relaxed);
            s.with_player(Player::pause);
            self.shared.write_paused();
        }
        self.feed(OutputEvent::Pause);
    }

    /// With no session and a parked play (a paused close, M5e1), the resume replays it as a fresh
    /// session, `Connecting` → `Buffering` → `Playing`, on a new connection and through
    /// `ensure_output`'s reopen. `parked` is set only by that close, in `Paused`, and cleared by
    /// `play`, `stop` and this replay, so it alone decides.
    ///
    /// **After a loss** (merge B) the session is live but no output is open or coming: the current
    /// default is opened, and a session that was attached reconnects onto it (`restart`), live
    /// again, rather than play what it had buffered when the device went away.
    fn resume(&mut self) {
        if self.session.is_none() {
            if let Some(Parked { args, started }) = self.parked.take() {
                log::info!(
                    "resume replays station_id={} after the paused close",
                    args.station_id
                );
                self.start_session(args, started);
            }
            return;
        }
        if let Some(s) = &self.session {
            // Asked before the flag is lowered: from then on the decode thread's own states land,
            // and one landing in between must not make this Resume do nothing (the 0.1.7
            // review's finding 3: no output opened, `Buffering` for ever).
            let was_paused = self.shared.state() == PlaybackState::Paused;
            self.shared.paused.store(false, Ordering::Relaxed);
            #[cfg(test)]
            RESUME_BEFORE_WRITE.with_borrow(|hook| {
                if let Some(hook) = hook {
                    hook();
                }
            });
            if was_paused {
                // `Playing` only on the output that is open now (F6b, OCR finding 1): during a
                // switch, or before the session's attach, the resume shows `Buffering`, and the
                // attach on the open output writes `Playing`. With no ring it shows `Connecting`
                // (merge B), and with an empty one `Buffering`, the `Player` still held: tick()
                // plays it when the ring has refilled.
                // Decided under the session lock, with the write (F7, the F6 review's finding
                // 1): the decode thread's attach landed between a read here and the write, and
                // its `Playing` was overwritten with `Buffering`, where the session then stayed.
                self.shared
                    .write_resumed(|| s.ring_stats(), || s.on_open_output());
                if self.shared.state() == PlaybackState::Playing {
                    s.with_player(Player::play);
                }
                if self.owner.is_switching() && !self.owner.open_pending() {
                    // Set before the output is published, so the decode thread reconnects instead
                    // of re-attaching; its download is cancelled in place, since it may be
                    // waiting on a read. With no attach there is nothing stale to leave.
                    if s.attached.load(Ordering::Relaxed) != 0 {
                        // The user's reconnect, not one more failure of the station's: a full
                        // count of attempts, the first in 1 s.
                        lock(&s.backoff).reset();
                        s.restart.store(true, Ordering::Relaxed);
                        self.lag_estimate = Duration::ZERO;
                        if let Some(t) = lock(&s.download).as_ref() {
                            t.cancel();
                        }
                    }
                    if let Err(message) = self.ensure_output() {
                        // The state is already `Error { code: Device }` (`Action::Fail`).
                        log::info!("resume found no output: {message}");
                    }
                }
            }
        }
    }

    /// `TogglePlayPause`: [`toggle_action`] on the state as this thread sees it, then `pause` or
    /// `resume` as they are. A `Paused` whose session a paused close ended resumes through the
    /// replay ([`Self::resume`]).
    fn toggle(&mut self) {
        match toggle_action(&self.shared.state()) {
            Toggle::Pause => self.pause(),
            Toggle::Resume => self.resume(),
            Toggle::Ignore => {}
        }
    }

    /// The receipt line comes first (F1 instrument 7a; see `play`). `cancel_session` drops the
    /// session's `Player`, which silences it without waiting on the output. It also fires once at
    /// shutdown, from `run`'s final `stop`.
    fn stop(&mut self) {
        log::info!("stop received");
        self.parked = None;
        self.cancel_session();
        self.shared.paused.store(false, Ordering::Relaxed);
        self.shared.set_state(PlaybackState::Idle);
        // A pending open is for nobody now (the owner's `Stop` column).
        self.feed(OutputEvent::Stop);
    }

    fn set_volume(&mut self, v: f32) {
        let v = v.clamp(0.0, 1.0);
        self.volume.store(v.to_bits(), Ordering::Relaxed);
        if let Some(s) = &self.session {
            s.with_player(|p| p.set_volume(v));
        }
    }

    fn cancel_session(&mut self) {
        if let Some(s) = self.session.take() {
            s.cancel();
        }
    }
}

/// The re-attach (beta item 1, A4; plan §3): the attached `Player` is dropped (silence, no wait),
/// and a new ring of the same format replaces the old, whose consumer went with the `Player`.
/// `source` is `Some` again, so the decode loop's attach arm refills it to the fill target and
/// attaches on the new output at that output's format, as the first attach did. The old ring's
/// ≤ 2 s of audio is discarded, unplayed; the stream and its buffered bytes are kept, so nothing
/// is lost to the network, only delayed (the lag bound, review R6, is the engine's).
fn reattach_ring(
    ctx: &SessionCtx,
    sample_rate: SampleRate,
    channels: ChannelCount,
    ring: &mut ring::RingHandle,
    source: &mut Option<RingSource>,
) {
    ctx.drop_player();
    let (new_ring, new_source) = ring::ring(sample_rate, channels);
    *ring = new_ring;
    *lock(&ctx.ring) = Some(ring.stats.clone());
    *source = Some(new_source);
    log::info!("output replaced; the session re-attaches on it");
}

/// `Read + Seek` can't be combined directly in a trait object (only one non-auto trait is
/// allowed), so this supertrait bundles them.
trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

type BoxedReader = Box<dyn ReadSeek + Send + Sync + 'static>;

/// Body of a decode thread: connect → probe → decode into the ring, reconnecting on drop.
fn run_session(
    ctx: &SessionCtx,
    url: &reqwest::Url,
    client: &reqwest::Client,
    rt: &tokio::runtime::Handle,
    prefetch_bytes: u64,
) {
    // Whether this session has ever opened its stream. A terminal answer ends the session
    // only before that: afterwards the same 404 is a mount mid-restart, and the backoff
    // carries it (`/code-review` finding 4, 2026-09-22).
    let mut opened_once = false;
    // Whether this session has pushed a decoded sample into a ring — "has produced audio"
    // (defect B, B2; review round 7, P1). An unrecognised format is terminal only before
    // that: a mount that once played had a valid format, so garbage on a reconnect is a
    // source restarting, as a 404 there is. Not `opened_once` (set before the build), and not
    // "has built a decoder": `build()` returns `Ok` with an empty decoder after a false header
    // when the read ends (defect B Step 0, S3), which would let a mount that sends a false
    // header and closes back off for ever instead of ending.
    let mut produced_audio = false;
    loop {
        if ctx.cancelled() {
            return;
        }

        // 1. Connect. Each open has its own arrival clock (review 2, G1), stamped by its
        // download task from the moment `open` spawns it — so the prefetch's arrivals, which can
        // land before `begin_build`, are kept, and no earlier open's stamp is in it.
        let arrivals = Arc::new(Arrivals::new());
        let opened = match rt.block_on(stream::open(
            client,
            url.clone(),
            ctx.reconnect_count.clone(),
            arrivals.clone(),
            prefetch_bytes,
        )) {
            Ok(o) => o,
            Err(e) => {
                log::warn!("connect failed: {}", e.message);
                if !retry_or_fail(
                    ctx,
                    e.code,
                    e.message,
                    e.terminal && !opened_once,
                    e.retry_after,
                ) {
                    return;
                }
                continue;
            }
        };
        opened_once = true;
        *lock(&ctx.download) = Some(opened.reader.cancellation_token());
        if ctx.cancelled() {
            opened.reader.cancel_download();
            return;
        }
        // The build is supervised from here (defect B): the token the bound cancels is in
        // `download` before the engine can see `PROBING`, stored under the lock `fail_build`
        // holds from its swap to its cancel. `begin_build` stamps the build's start and the
        // internal reconnect count the cause compares against, installs this open's arrivals,
        // then publishes `PROBING`.
        let word = ctx
            .clock
            .begin_build(ctx.reconnect_count.load(Ordering::Relaxed), arrivals);

        // 2. Probe / build the decoder. The first-byte reader (review fixes F1) is the bottom of
        // the chain, under `IcyReader`, on both source kinds: HLS's reader is the same
        // `stream::Reader`. Its first read returns once the prefetch is met.
        let icy = IcyReader::new(
            ClockedReader::new(opened.reader, ctx.clock.clone(), prefetch_bytes),
            opened.metaint,
            title_sink(ctx),
        );
        // The ADTS front end (defect B C4) sits **after** `IcyReader` — a metadata block can hold
        // `FF F9`, and inside the frames it would read as a sync loss — and applies to an HTTP
        // stream labelled `audio/aac*` or `audio/x-aac*` only (review P3: HLS segments are
        // normalised already).
        let reader: BoxedReader =
            if wants_adts_front_end(opened.kind, opened.content_type.as_deref()) {
                Box::new(AdtsReader::new(icy))
            } else {
                Box::new(icy)
            };
        let mut builder = DecoderBuilder::new()
            .with_data(reader)
            .with_seekable(false)
            .with_gapless(false);
        if let Some(ct) = &opened.content_type {
            builder = builder.with_mime_type(ct);
        }
        let built = builder.build();
        // A user's cancel (Stop, or `play` of another station) during the build: whatever
        // `build()` returned belongs to a session that is over. After a cancel it can return an
        // empty `Ok` (Step 0, S3); returning here spares a dead session its ring. Since review 2's
        // G2 this is control flow only: `StreamInfo` is generation-gated under the session lock,
        // which also closes the window between this check and the emit. The bound's own cancel
        // does not set this flag; it is decided by the phase below.
        if ctx.cancelled() {
            return;
        }
        // The phase, never the variant: after the cancel, `build()` has returned
        // `UnrecognizedFormat`, `IoError` and a decoder that yields nothing (Step 0, S3), so
        // the bound is checked on `Ok` and `Err` alike, before any arm reads the result. The
        // engine's swap wrote the cause into the phase.
        if let Err(bounded) = ctx.clock.finish_build(word) {
            // A decoder on a cancelled download is dead.
            drop(built);
            let (code, message, terminal) = build_bound_cause(
                bounded.cause,
                &decided_inputs(
                    &ctx.clock,
                    &bounded,
                    ctx.reconnect_count.load(Ordering::Relaxed),
                ),
                opened.content_type.as_deref(),
                produced_audio,
            );
            // The engine's `fail_build` line is the bound's one warning, with the figures it
            // decided on; this is the page's message, for the record (review 2, finding 5).
            log::info!("build bound: {message}");
            if !retry_or_fail(ctx, code, message, terminal, None) {
                return;
            }
            continue;
        }
        let mut decoder = match built {
            Ok(d) => d,
            Err(DecoderError::UnrecognizedFormat) => {
                let message = format!(
                    "could not identify the audio format ({})",
                    opened.content_type.as_deref().unwrap_or("no content-type")
                );
                if !retry_or_fail(
                    ctx,
                    ErrorCode::UnsupportedFormat,
                    message,
                    !produced_audio,
                    None,
                ) {
                    return;
                }
                continue;
            }
            Err(e) => {
                log::warn!("decoder failed to open: {e}");
                if !retry_or_fail(ctx, ErrorCode::Decode, e.to_string(), false, None) {
                    return;
                }
                continue;
            }
        };

        let sample_rate = decoder.sample_rate();
        let channels = decoder.channels();
        ctx.emit(EngineEvent::StreamInfo(StreamInfo {
            content_type: opened.content_type.clone(),
            bitrate_kbps: opened.bitrate_kbps,
            station_name: opened.station_name.clone(),
            sample_rate: sample_rate.get(),
            channels: channels.get(),
        }));

        // 3. Pre-fill half the ring, then attach the source so playback starts without a gap.
        //    From then on, this thread only reports occupancy (`stats.fill`, on the same
        //    cadence as before); the engine thread's `tick()` is what pauses/resumes output
        //    and flips `Buffering`/`Playing` in response, since it isn't at risk of blocking
        //    on the network the way this thread is.
        let (mut ring, source) = ring::ring(sample_rate, channels);
        // The ring first, then the state: see `Shared::write_resumed`.
        *lock(&ctx.ring) = Some(ring.stats.clone());
        ctx.set_state(PlaybackState::Buffering);
        let mut source = Some(source);
        let fill_target = ring.stats.capacity / 2;
        let mut samples_since_check: u32 = 0;

        'decode: loop {
            if ctx.cancelled() {
                *lock(&ctx.ring) = None;
                return;
            }
            // Only an attached session acts on a restart: before its attach, the attach itself
            // reads the new output (`restart` is cleared there).
            if source.is_none() && ctx.restart.load(Ordering::Relaxed) {
                break;
            }
            // The re-attach (beta item 1, A4): only an attached session has a `Player` to drop and
            // a ring to replace; one before its attach reads the new output at the attach itself.
            // Decided by the generations, not a flag (F6b): the open output is not the one this
            // session is attached to.
            if source.is_none() && ctx.output_moved() {
                reattach_ring(ctx, sample_rate, channels, &mut ring, &mut source);
            }
            let Some(sample) = decoder.next() else {
                // EOF, or a read error (including our own cancellation, checked above).
                break;
            };

            // Push, waiting while the ring is full.
            let mut pending = sample;
            loop {
                match ring.producer.push(pending) {
                    Ok(()) => break,
                    Err(PushError::Full(v)) => {
                        pending = v;
                        if ctx.cancelled() {
                            *lock(&ctx.ring) = None;
                            return;
                        }
                        if source.is_none() && ctx.restart.load(Ordering::Relaxed) {
                            break 'decode;
                        }
                        // A full ring nobody drains (the output away) is where a re-attach is
                        // usually waited for: the new, empty ring takes the pending sample.
                        if source.is_none() && ctx.output_moved() {
                            reattach_ring(ctx, sample_rate, channels, &mut ring, &mut source);
                            continue;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            }
            produced_audio = true;

            samples_since_check += 1;
            if samples_since_check < 1024 {
                continue;
            }
            samples_since_check = 0;

            let filled = ring.stats.capacity - ring.producer.slots();
            ring.stats.fill.store(filled, Ordering::Relaxed);
            // Only reached after 1024 successful pushes, so it stops dead while this thread
            // is blocked in a read — which is exactly the watchdog's signal.
            ring.stats.pushed.fetch_add(1024, Ordering::Relaxed);

            // A `Player` per attach (0.1.2, F1): the previous attach's player is dropped by
            // `attach`, never cleared, so a reattach on a halted output cannot wait on it.
            // The output is read at each attach: after a loss the engine has replaced it, and a
            // `None` means it is closed (the session is being ended).
            if let Some(src) = source.take_if(|_| filled >= fill_target) {
                // The engine sets `restart` before it publishes the output it replaced, so one
                // asked before this read is already answered by it; cleared before the read, so
                // one set after it is seen on the next loop.
                ctx.restart.store(false, Ordering::Relaxed);
                // An empty slot while an open is coming (an idle close's drop in flight, a wait
                // for a fresh device; OCR a3-5) is not "closed": wait for it. An empty slot
                // otherwise means the session is being ended.
                let Some(out) = ctx.await_output() else {
                    *lock(&ctx.ring) = None;
                    return;
                };
                let player = Player::connect_new(&out.mixer);
                player.pause();
                player.append(output_chain(src, out.format, ctx.shared.gains.clone()));
                if !ctx.attach(player, &out) {
                    *lock(&ctx.ring) = None;
                    return;
                }
            }
        }

        // Dropping the producer lets the RingSource drain and end, which empties the Player
        // queue; the reconnect path attaches a fresh source. Until it does, the session is
        // attached to nothing: its last `Player` only plays out what it holds, and `Playing` must
        // not be written for it (merge B; the F6 review's finding 3).
        ctx.attached.store(0, Ordering::Relaxed);
        *lock(&ctx.ring) = None;
        drop(ring);
        drop(decoder);
        if ctx.cancelled() {
            return;
        }
        let (code, message) = if source.is_none() && ctx.restart.swap(false, Ordering::Relaxed) {
            log::info!("output reopened; reconnecting the stream onto it");
            (ErrorCode::Device, "the output device changed".to_string())
        } else {
            log::warn!("stream ended or read failed; reconnecting");
            (
                ErrorCode::Network,
                "the stream ended unexpectedly".to_string(),
            )
        };
        if !retry_or_fail(ctx, code, message, false, None) {
            return;
        }
    }
}

/// The bound's outcome (defect B; the review fixes' F1), from the cause the engine swapped into
/// the phase and the build as the decode thread reads it after the cancel. The rule that chose
/// the cause is `decide_tick`'s first arm; this only names it:
///
/// - **`Format`** → `UnsupportedFormat`: bytes kept arriving for the whole format bound, from
///   the first one, and nothing synced. Terminal only while the session has never produced
///   audio, as the `UnrecognizedFormat` arm is.
/// - **`Starved`** → `Network`, never terminal: the format bound passed with a gap of `starved`
///   or more between network arrivals, or a completed internal reconnect.
/// - **`NoBytes`** → `Network`, never terminal: no byte reached the decoder within the
///   no-bytes bound — a trickle cannot be told from a slow healthy stream.
///
/// Returns the code, the message and whether it is terminal.
fn build_bound_cause(
    cause: BuildCause,
    build: &BuildInputs,
    content_type: Option<&str>,
    produced_audio: bool,
) -> (ErrorCode, String, bool) {
    match cause {
        BuildCause::Format => (
            ErrorCode::UnsupportedFormat,
            format!(
                "no decodable audio in the first {} of the stream ({})",
                format_secs(build.bounds.format),
                content_type.unwrap_or("no content-type")
            ),
            !produced_audio,
        ),
        BuildCause::Starved => {
            let reconnected = match build.reconnects {
                0 => String::new(),
                1 => "; re-established once".to_string(),
                n => format!("; re-established {n} times"),
            };
            (
                ErrorCode::Network,
                format!(
                    "no audio arrived while starting: the connection stalled ({:.1} s without \
                     data{reconnected})",
                    build.longest_gap.as_secs_f64()
                ),
                false,
            )
        }
        BuildCause::NoBytes => (
            ErrorCode::Network,
            format!(
                "no audio arrived within {} of connecting",
                format_secs(build.bounds.no_bytes)
            ),
            false,
        ),
    }
}

/// The ICY title callback for `ctx`'s session: each title is a session event, dropped once the
/// session is over ([`Shared::emit_from`]; review 2, finding 2 — a read a cancel unblocks returns
/// what is buffered, and if that completes a metadata block the stale title would land on the
/// next station's row). It runs on the decode thread inside a read, holding no lock.
fn title_sink(ctx: &SessionCtx) -> crate::icy::TitleCallback {
    let (shared, generation) = (ctx.shared.clone(), ctx.generation);
    Box::new(move |title| {
        shared.emit_from(
            generation,
            EngineEvent::Metadata(IcyMetadata { title: Some(title) }),
        );
    })
}

/// The inputs the bound's message is written from: the clock as it stands for the rest, and
/// the gap and reconnect count **the engine decided on** — not the clock read again after the
/// cancel, whose open gap has grown since (review 2, finding 4: the page and the engine's log
/// line could disagree).
fn decided_inputs(clock: &BuildClock, bounded: &Bounded, reconnect_count: u64) -> BuildInputs {
    BuildInputs {
        longest_gap: bounded.longest_gap,
        reconnects: bounded.reconnects,
        ..clock.inputs(reconnect_count)
    }
}

/// `20 s`, `2 s`, `115.3 s`: a duration as the bound's messages print it.
fn format_secs(d: Duration) -> String {
    let ms = d.as_millis();
    if ms.is_multiple_of(1000) {
        format!("{} s", ms / 1000)
    } else {
        format!("{:.1} s", d.as_secs_f64())
    }
}

/// Whether a stream gets the ADTS front end (defect B, B1): an HTTP stream whose content type's
/// essence starts with `audio/aac` — `audio/aac` and `audio/aacp`, under which every `FFF9` body
/// in Step 0 was served (S4) — or `audio/x-aac`, which real servers send too (review fixes F4,
/// finding 7: Antena 1's HLS segments; the front end passes a non-ADTS body through, so a
/// mislabelled stream costs at most a 16 KiB head delay); and never the HLS source, whose
/// segments `hls::segment` has already walked (review P3).
fn wants_adts_front_end(kind: stream::SourceKind, content_type: Option<&str>) -> bool {
    kind == stream::SourceKind::Http
        && content_type.is_some_and(|ct| {
            let essence = stream::mime_essence(ct);
            stream::starts_with_ignore_ascii_case(essence, "audio/aac")
                || stream::starts_with_ignore_ascii_case(essence, "audio/x-aac")
        })
}

/// A server's `Retry-After` lengthens the backoff's delay up to this; past it the session
/// would look dead to the user, and the backoff's own 16 s is already the longest wait shown.
const RETRY_AFTER_CAP: Duration = Duration::from_secs(30);

/// The retry policy, by cause. A **terminal** failure (`StreamError::terminal` — a non-HTTP
/// answer such as `ICY 200 OK`, or 401/403/404/410 — and only while the session has never
/// opened; or an unrecognised format while the session has never produced audio; see
/// `run_session`) fails the session on the spot: retrying cannot change what the
/// server says. Everything else (network, 5xx, 408/429, decoder, a stream that ended, any
/// answer on a reconnect) goes through the 1/2/4/8/16 s backoff, each delay stretched to the
/// server's `Retry-After` when it sent one (capped), and fails with the code of the last
/// attempt once the five are spent. Until 2026-09-22 the cause was ignored here and only
/// labelled the final error; M3a acceptance item 8 measured an ICY server at
/// `Reconnecting { attempt: 4 }` after 12 s and `Error { code: Http }` only at 31 s, six
/// requests — `session_tests` pins the request counts. The same day's review (finding 4)
/// narrowed the terminal set from "any 4xx" and confined it to the first open.
fn retry_or_fail(
    ctx: &SessionCtx,
    code: ErrorCode,
    message: String,
    terminal: bool,
    retry_after: Option<Duration>,
) -> bool {
    if terminal {
        log::warn!("not retrying, the answer would not change: {message}");
        ctx.set_state(PlaybackState::Error { code, message });
        return false;
    }
    let mut backoff = lock(&ctx.backoff);
    if let Some((attempt, delay)) = backoff.next() {
        drop(backoff);
        let delay = match retry_after {
            Some(ra) => delay.max(ra.min(RETRY_AFTER_CAP)),
            None => delay,
        };
        ctx.set_state(PlaybackState::Reconnecting { attempt });
        ctx.sleep_cancellable(delay);
        !ctx.cancelled()
    } else {
        let attempts = backoff.attempt();
        drop(backoff);
        ctx.set_state(PlaybackState::Error {
            code,
            message: format!("{message} (gave up after {attempts} attempts)"),
        });
        false
    }
}

// Resume/dwell/instability thresholds below are unmeasured. `UNDERRUN_WINDOW_TICKS` and
// `UNDERRUN_PANIC_COUNT` were investigated and kept (ONDAR.md, "The unstable dwell was selected
// and then cancelled"); `RESUME_FILL_NUM/DEN` is observed and deliberately not swept. The dwell
// lengths and the fill threshold remain untuned.

/// Resume once the ring is at least this fraction full (3/4 = 75%).
const RESUME_FILL_NUM: usize = 3;
const RESUME_FILL_DEN: usize = 4;
/// Ticks the ring must stay refilled with no new underrun before resuming (1.0 s at
/// `TICK_INTERVAL`).
const DWELL_TICKS: u32 = 10;
/// Longer dwell applied once a connection has shown `UNDERRUN_PANIC_COUNT`+ underruns
/// recently (4.0 s) — an unstable connection gets more time to prove itself before resuming.
const DWELL_TICKS_UNSTABLE: u32 = 40;
/// Window (in ticks; 30 s at `TICK_INTERVAL`) over which underrun events count toward
/// `DWELL_TICKS_UNSTABLE` kicking in.
const UNDERRUN_WINDOW_TICKS: u32 = 300;
const UNDERRUN_PANIC_COUNT: u32 = 3;

/// Shared by `decide_tick` and `Engine::tick`'s `ready_ticks` bookkeeping.
fn is_refilled(fill: usize, capacity: usize) -> bool {
    fill * RESUME_FILL_DEN >= capacity * RESUME_FILL_NUM
}

/// How long `Buffering` may run with no decode progress before the session is failed and handed
/// to the existing `Backoff`.
///
/// Derived from `stream::retry_timeout` rather than hardcoded, because that value is
/// env-overridable (`ONDAR_RETRY_TIMEOUT_SECS`) and a fixed constant would silently become wrong
/// the moment it is raised. The bound to clear is the longest *legitimate* no-progress interval:
/// bytes stop, `stream-download`'s idle reconnect fires after `retry_timeout`, and the new
/// connection delivers. Measured at ~5.0 s with the 5 s default, so 3x plus a 15 s floor leaves
/// ample margin over a recovery that would have succeeded on its own.
fn watchdog_ticks() -> u32 {
    let base = (stream::retry_timeout() * 3).max(Duration::from_secs(15));
    // saturates: a watchdog longer than u32 ticks is one that never fires, which is the intent
    u32::try_from(base.as_millis() / TICK_INTERVAL.as_millis()).unwrap_or(u32::MAX)
}

/// Progress bookkeeping for the watchdog. Separated from `Engine::tick` so it is testable
/// without a `Player`.
fn advance_progress(last_pushed: &mut u64, ticks_since_progress: &mut u32, pushed: u64) {
    if pushed == *last_pushed {
        *ticks_since_progress = ticks_since_progress.saturating_add(1);
    } else {
        *last_pushed = pushed;
        *ticks_since_progress = 0;
    }
}

/// What [`Engine::report_output_stall`] writes this tick (F1 instrument 7d).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StallAction {
    None,
    /// The output has pulled nothing for `stall_ticks` while `Playing`: one WARN.
    Warn,
    /// After a WARN, the output pulls again: one INFO, and the latch clears.
    Resumed,
}

/// The output-stall bookkeeping for one ring, pure (F1 instrument 7d): `RingStats::pulled` as of
/// the last tick, the stall count [`output_stall`] reads, and the WARN latch.
///
/// The count is consecutive `Playing` ticks with no pull. A pull zeroes it; a non-`Playing`
/// tick (the player paused, nothing pulls by design) zeroes it too, unless warned: then it
/// holds, so that 0 while warned can only mean the output pulled again, and "output resumed"
/// is never written for a pause.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct OutputWatch {
    last_pulled: u64,
    ticks_since_pull: u32,
    /// The WARN has been written and not yet answered by progress.
    warned: bool,
}

impl OutputWatch {
    fn new(pulled: u64) -> Self {
        Self {
            last_pulled: pulled,
            ..Self::default()
        }
    }

    /// One tick: `state` as read this tick, `pulled` the ring's counter now. Returns what to
    /// log, and moves the latch with it.
    fn tick(&mut self, state: &PlaybackState, pulled: u64, stall_ticks: u32) -> StallAction {
        if pulled != self.last_pulled {
            self.last_pulled = pulled;
            self.ticks_since_pull = 0;
        } else if *state == PlaybackState::Playing {
            self.ticks_since_pull = self.ticks_since_pull.saturating_add(1);
        } else if !self.warned {
            self.ticks_since_pull = 0;
        }
        let action = output_stall(state, self.ticks_since_pull, stall_ticks, self.warned);
        match action {
            StallAction::Warn => self.warned = true,
            StallAction::Resumed => self.warned = false,
            StallAction::None => {}
        }
        action
    }
}

/// 7d's reopen, pure (0.1.2, decision 5): whether this tick's stall `action` reopens the output,
/// and the latch after it. A stall's WARN reopens once; while `latched`, a WARN only warns (the
/// session restarted by the reopen gets a new ring and a fresh [`OutputWatch`], so on a dead
/// system it warns again, and a reopen there would loop every few seconds). `progressed` (the
/// ring was pulled this tick) ends the episode.
fn stall_reopen(action: StallAction, progressed: bool, latched: bool) -> (bool, bool) {
    if progressed {
        return (false, false);
    }
    match action {
        StallAction::Warn if !latched => (true, true),
        _ => (false, latched),
    }
}

/// What a `TogglePlayPause` does (M5e1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Toggle {
    Pause,
    Resume,
    Ignore,
}

/// Whether a state belongs to a session that is under way: every one but `Idle` and `Error`.
fn has_live_session(state: &PlaybackState) -> bool {
    !matches!(state, PlaybackState::Idle | PlaybackState::Error { .. })
}

/// The toggle, pure (M5e1, decision 4; merge B, D2): `Paused` resumes, and every other state with
/// a session pauses, in flight (`Connecting`, `Buffering`, `Reconnecting`) as in `Playing`, as the
/// transport's button does. `Idle` and `Error` have no session to toggle; the shell decides
/// whether a key replays a station there.
fn toggle_action(state: &PlaybackState) -> Toggle {
    match state {
        PlaybackState::Connecting
        | PlaybackState::Buffering
        | PlaybackState::Playing
        | PlaybackState::Reconnecting { .. } => Toggle::Pause,
        PlaybackState::Paused => Toggle::Resume,
        PlaybackState::Idle | PlaybackState::Error { .. } => Toggle::Ignore,
    }
}

/// What [`Engine::tick`] does with the open output this tick (M5e1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Close {
    Keep,
    /// No session has needed the output for the limit: empty the slot and release it.
    Release,
    /// A session has been `Paused` for the limit: end it, park its `Play` for `resume`, then
    /// release the output as [`Close::Release`] does (M5e1, A2).
    ReleaseAndPark,
}

/// The output close, pure (M5e1): whether to close the output at `now`, and the `idle_since` to
/// keep. The output is closable while it is open (`has_output`; since F6c also while only the
/// watcher is left running, the owner at rest) and no session can use it: none at all, or
/// one that ended (`Idle` after Stop, `Error`, whose decode thread has returned). The time is
/// counted from the first closable tick and restarts on any tick that is not closable, so a play
/// inside the window keeps the output.
///
/// A `Paused` session is closable too (A2): at the limit it is ended and parked
/// ([`Close::ReleaseAndPark`]), and `resume` replays it. `Paused` with no session ending is
/// right as a state: not audible, and Resume continues this station.
///
/// It runs on the engine thread, outside [`decide_tick`], as [`stall_reopen`] does, and it
/// writes no state: the close changes nothing a listener sees (the plan review's Q6).
fn output_close(
    state: &PlaybackState,
    has_session: bool,
    has_output: bool,
    idle_since: Option<Instant>,
    now: Instant,
    limit: Duration,
) -> (Close, Option<Instant>) {
    let ended = matches!(state, PlaybackState::Idle | PlaybackState::Error { .. });
    let paused = has_session && *state == PlaybackState::Paused;
    if !has_output || (has_session && !ended && !paused) {
        return (Close::Keep, None);
    }
    let since = idle_since.unwrap_or(now);
    if now.saturating_duration_since(since) < limit {
        (Close::Keep, Some(since))
    } else if paused {
        (Close::ReleaseAndPark, None)
    } else {
        (Close::Release, None)
    }
}

/// The output-stall decision, pure. Only `Playing` can warn: `Paused` and `Buffering` pause the
/// player, so the ring is not pulled by design; `Idle`, `Connecting` and `Reconnecting` have no
/// ring attached or not yet pulled. Once warned, nothing more until the output pulls again
/// (`ticks_since_pull` back to 0, which [`OutputWatch::tick`] allows only for a pull), whatever
/// the state does meanwhile.
fn output_stall(
    state: &PlaybackState,
    ticks_since_pull: u32,
    stall_ticks: u32,
    warned: bool,
) -> StallAction {
    if warned {
        if ticks_since_pull == 0 {
            StallAction::Resumed
        } else {
            StallAction::None
        }
    } else if *state == PlaybackState::Playing && ticks_since_pull >= stall_ticks {
        StallAction::Warn
    } else {
        StallAction::None
    }
}

/// How long a connection with this many recent underruns must dwell before resuming. Selected
/// once, on entry to `Buffering`, and then latched — see [`dwell_for_tick`].
fn select_dwell(recent_underruns: u32) -> u32 {
    if recent_underruns >= UNDERRUN_PANIC_COUNT {
        DWELL_TICKS_UNSTABLE
    } else {
        DWELL_TICKS
    }
}

/// The dwell latch. Returns the dwell to apply this tick, updating `latched`.
///
/// This exists because `recent_underruns` is recomputed from scratch every tick, and the
/// window prunes on a rolling basis (`Engine::tick`) — so without latching, an underrun ageing
/// out of `UNDERRUN_WINDOW_TICKS` *midway through a wait* drops the count below
/// `UNDERRUN_PANIC_COUNT` and collapses the dwell from `DWELL_TICKS_UNSTABLE` back to
/// `DWELL_TICKS`. Since `ready_ticks` has been accumulating the whole time, the resume then
/// fires immediately. Measured before this fix: a wait that selected 40 ticks resumed at 11,
/// and at a 13.3 s stall cadence *every* unstable wait was cut short this way, making the
/// unstable path 100% ineffective. `UNDERRUN_WINDOW_TICKS` and `UNDERRUN_PANIC_COUNT` are
/// unchanged; the latch is what makes them mean what their names say.
///
/// Latches on the first tick observed in `Buffering`, not in the `PauseAndBuffer` arm, which
/// keeps it pure. That relies on no prune landing in the one-tick gap between the underrun
/// registering (state still `Playing`) and the first `Buffering` tick — possible only if an
/// underrun is exactly `UNDERRUN_WINDOW_TICKS` old at that instant. If a latched dwell ever
/// looks wrong, that gap is the first place to look, and the fix is to latch in the
/// `PauseAndBuffer` arm instead.
fn dwell_for_tick(latched: &mut Option<u32>, is_buffering: bool, recent_underruns: u32) -> u32 {
    if !is_buffering {
        *latched = None;
        return select_dwell(recent_underruns);
    }
    *latched.get_or_insert_with(|| select_dwell(recent_underruns))
}

/// What `Engine::tick()` should do, decided in isolation from the real `Player`/`SessionCtx`
/// so this logic is unit-testable without a live audio device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transition {
    PauseAndBuffer,
    ResumePlaying,
    ResumePaused,
    /// Buffering has lasted too long with no decode progress. Fail the session so the
    /// existing `Backoff` + a fresh `stream::open()` can recover it.
    FailSession,
    /// The decoder's build has reached a bound (defect B), for the cause named: take the build
    /// with the swap and cancel the download ([`Engine::fail_build`]).
    FailBuild(BuildCause),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TickOutcome {
    transition: Option<Transition>,
    reset_backoff: bool,
}

/// Pure decision function behind [`Engine::tick`]. `state` is the state observed at the start
/// of the tick (before the returned outcome is applied). `new_underrun` is whether the ring's
/// underrun counter advanced since the previous tick (not raw "is silent right now" — see
/// `RingStats::underruns`); `ready_ticks` is the caller's count of consecutive good ticks, and
/// `dwell` the latched threshold it must reach, chosen by [`dwell_for_tick`] rather than here.
///
/// Pause and resume can never be emitted in the same tick: once a fresh underrun is seen while
/// not already `Buffering`, this returns immediately with `PauseAndBuffer`, even if the ring
/// looks fully refilled by the time this tick runs. That refilled-on-arrival case is real, not
/// hypothetical — an Icecast burst-on-connect (default burst-size 64 KB, ~4 s at 128 kbps) can
/// fill the entire 2 s ring within one 100 ms tick, and `stream-download`'s own
/// `retry_timeout` reconnect (default 5 s idle) fires on every stall — so without the
/// early-return, a normal internal reconnect would flash `Buffering` then `Playing` back to
/// back on every stall.
/// Inputs to [`decide_tick`], as named fields rather than a positional list. The list had
/// reached eight arguments — including two adjacent `bool`s and two adjacent `u32`s, where a
/// transposition at any of the call sites would still compile and silently change behaviour.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the named facts of one pure decision, each read once in `decide_tick`; a state machine would hide which fact decided"
)]
struct TickInputs {
    new_underrun: bool,
    fill: usize,
    capacity: usize,
    user_paused: bool,
    /// The output owner is not `Open` (review R1): `Buffering` holds, the watchdog waits.
    output_switching: bool,
    /// The session's `Player` is not on the output open now (F6b: before its attach, or between
    /// the open and its re-attach): never `Playing`. The watchdog still runs: a session whose
    /// stream stalled before its attach is failed as before.
    unattached: bool,
    stable: bool,
    ready_ticks: u32,
    /// Latched on entry to `Buffering` by [`dwell_for_tick`]; this function does not derive it.
    dwell: u32,
    /// Consecutive ticks with no advance in `RingStats::pushed`.
    ticks_since_progress: u32,
    /// Threshold for the above; see [`watchdog_ticks`].
    watchdog_ticks: u32,
    /// The session's build, while it is `PROBING` (defect B): the decode thread's stamps as the
    /// engine read them this tick (review fixes F1). When set, only the build bound is decided;
    /// there is no ring yet.
    build: Option<BuildInputs>,
}

fn decide_tick(state: &PlaybackState, inputs: TickInputs) -> TickOutcome {
    let TickInputs {
        new_underrun,
        fill,
        capacity,
        user_paused,
        output_switching,
        unattached,
        stable,
        ready_ticks,
        dwell,
        ticks_since_progress,
        watchdog_ticks,
        build,
    } = inputs;
    let mut out = TickOutcome {
        transition: None,
        reset_backoff: stable,
    };

    // The build bound (defect B), before the pause arm: a pause during `Connecting` sets
    // `Paused` while the decode thread is still building, and the build is no less stuck.
    // Review fixes F1: before the first byte only the no-bytes bound runs, always the network;
    // from the first byte the format bound, whose cause is the network if the bytes ever
    // stopped for `starved` (the longest gap, the open one included — a stall that resumed
    // just before the bound had seconds of bytes, not the bound's) or an internal reconnect
    // completed, and the format otherwise.
    if let Some(b) = build {
        out.transition = match b.since_first_byte {
            None if b.since_start >= b.bounds.no_bytes => {
                Some(Transition::FailBuild(BuildCause::NoBytes))
            }
            Some(since) if since >= b.bounds.format => Some(Transition::FailBuild(
                if b.reconnects > 0 || b.longest_gap >= b.bounds.starved {
                    BuildCause::Starved
                } else {
                    BuildCause::Format
                },
            )),
            _ => None,
        };
        return out;
    }

    // User-paused and not buffering: the callback isn't pulling, so nothing is starving in
    // any sense the user cares about. Refill silently, stay Paused.
    if user_paused && *state != PlaybackState::Buffering {
        return out;
    }

    if *state != PlaybackState::Buffering {
        if new_underrun {
            out.transition = Some(Transition::PauseAndBuffer);
        }
        return out; // never pause and resume in the same tick
    }

    // The output is away (released, waited for; review R1): the ring fills and the decoder parks
    // on it as under a pause, and `Playing` must not be written on an output nobody pulls. Hold
    // `Buffering`; the open and the re-attach lift it.
    if output_switching {
        return out;
    }

    // Watchdog. Exempt while user-paused: a paused session stops pulling, the ring fills, and
    // the decode thread parks on a full ring, so "no bytes arriving" is normal there and a
    // pause is unbounded in length. A longer threshold would only postpone a false positive,
    // never remove one.
    if !user_paused && ticks_since_progress >= watchdog_ticks {
        out.transition = Some(Transition::FailSession);
        return out;
    }

    if is_refilled(fill, capacity) && !new_underrun && ready_ticks >= dwell {
        if user_paused {
            out.transition = Some(Transition::ResumePaused);
        } else if !unattached {
            // The invariant (F6b): `Playing` only for a session attached to the open output. The
            // old ring is full and long past its dwell in the wake after an open (OCR finding
            // 4); the attach on the new output writes `Playing` itself.
            out.transition = Some(Transition::ResumePlaying);
        }
    }
    out
}

#[cfg(test)]
mod session_tests {
    //! The retry policy, pinned at the level a unit test on `stream::open` could not reach:
    //! `run_session` itself, against real sockets on 127.0.0.1 that count the requests they
    //! get. No audio device — the `Player` hangs off a device-less `rodio::mixer::mixer`, so
    //! these run on a CI runner with no output hardware. Each test says what makes it fail.

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::Receiver;

    use super::*;

    /// Accept forever, count every request; connection `i` is answered with `responses[i]`
    /// (the last one repeated), the socket held briefly so the client sees a complete answer,
    /// then closed.
    fn scripted_server(responses: Vec<Vec<u8>>) -> (String, Arc<AtomicUsize>) {
        let (url, count, _times) = timed_scripted_server(responses);
        (url, count)
    }

    /// `scripted_server`, also recording when each connection was accepted, on the server's
    /// own clock: a gap between two requests measured there can only grow on a slow runner,
    /// never shrink, so a lower bound on it cannot be broken by slowness.
    fn timed_scripted_server(
        responses: Vec<Vec<u8>>,
    ) -> (String, Arc<AtomicUsize>, Arc<Mutex<Vec<Instant>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let times = Arc::new(Mutex::new(Vec::new()));
        let at = times.clone();
        thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(mut sock) = sock else { break };
                at.lock().unwrap().push(Instant::now());
                let n = seen.fetch_add(1, Ordering::SeqCst);
                let response = &responses[n.min(responses.len() - 1)];
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(response);
                let _ = sock.flush();
                thread::sleep(Duration::from_millis(200));
            }
        });
        (format!("http://{addr}/stream"), count, times)
    }

    /// One fixed answer for every connection.
    fn counting_server(response: &'static [u8]) -> (String, Arc<AtomicUsize>) {
        scripted_server(vec![response.to_vec()])
    }

    /// A playable stream that ends: an HTTP 200 carrying `secs` of 16-bit mono 44.1 kHz WAV
    /// silence, then the connection closes. Shorter than the 2 s ring, so the decode loop
    /// reaches EOF without depending on the harness's drain thread to make room.
    fn wav_response(secs: f32) -> Vec<u8> {
        let rate = 44_100u32;
        let data_len = (rate as f32 * secs) as u32 * 2;
        let mut w = Vec::new();
        w.extend_from_slice(
            b"HTTP/1.0 200 OK\r\ncontent-type: audio/wav\r\nconnection: close\r\n\r\n",
        );
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&(36 + data_len).to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes()); // PCM
        w.extend_from_slice(&1u16.to_le_bytes()); // mono
        w.extend_from_slice(&rate.to_le_bytes());
        w.extend_from_slice(&(rate * 2).to_le_bytes()); // byte rate
        w.extend_from_slice(&2u16.to_le_bytes()); // block align
        w.extend_from_slice(&16u16.to_le_bytes()); // bits
        w.extend_from_slice(b"data");
        w.extend_from_slice(&data_len.to_le_bytes());
        w.resize(w.len() + data_len as usize, 0);
        w
    }

    struct Harness {
        ctx: SessionCtx,
        events: Receiver<EngineEvent>,
        /// A state event received during a helper's grace period, handed to the next helper
        /// call first so no state is lost between calls.
        held: Mutex<Option<PlaybackState>>,
        /// Every `Started` id seen while draining, in order.
        started: Mutex<Vec<String>>,
        /// Every `StreamInfo` seen while draining, as (`sample_rate`, channels), in order.
        infos: Mutex<Vec<(u32, u16)>>,
        /// Every ICY title seen while draining, in order.
        titles: Mutex<Vec<String>>,
        /// The decode thread's name, unique per harness: the captured log lines are keyed by it
        /// ([`adts_lines`]).
        decode_thread: String,
        /// The supervised engine's thread name, unique per harness, for its captured lines.
        tick_thread: String,
        /// Set: the harness's output stops pulling (the device lost, F1 test A); cleared, it
        /// pulls again.
        output_halted: Arc<AtomicBool>,
        /// Every `Reconnect` count seen while draining (stream-download's internal reconnects,
        /// emitted by `Engine::tick` — only a supervised harness has one), in order.
        reconnects: Mutex<Vec<u64>>,
        /// Set by `Drop`: stops the supervising engine thread of
        /// [`start_session_supervised`]; `None` for the tick-less harness.
        supervisor: Option<Arc<AtomicBool>>,
        /// The supervisor's own record of a build bound (defect B C4b; review fixes F1): the
        /// time from the build's first byte (the decode thread's stamp) to the tick whose swap
        /// bounded it, and how many ticks saw that build `PROBING` with a first byte meanwhile.
        /// `None` until a bound fires.
        bound_seen: Arc<Mutex<Option<(Duration, u32)>>>,
        /// The longest gap in the inputs of the tick that bounded the build, read just before
        /// that tick (review 2, G1): the figure the bound was decided on. `None` until a bound.
        bound_gap: Arc<Mutex<Option<Duration>>>,
        // Dropping the runtime while `run_session` still holds its handle would abort the
        // open; kept for the harness's lifetime.
        _rt: tokio::runtime::Runtime,
    }

    /// The generation the device-less harnesses give their one output: it stands open for the
    /// whole test, so the slot carries it and `Shared::open_generation` holds it ([`stand_open`]).
    const TEST_GENERATION: u64 = 1;

    /// A bare mixer as the output open now, with no owner: the slot's content, and the open
    /// generation the invariant compares a session's attach with (F6b).
    fn stand_open(shared: &Shared, mixer: Mixer, format: OutputFormat) -> Published {
        shared
            .open_generation
            .store(TEST_GENERATION, Ordering::Relaxed);
        Published {
            mixer,
            format,
            generation: TEST_GENERATION,
        }
    }

    /// A session context for station `u1` whose events go to `ev_tx`. No output is open
    /// (`open_generation` 0): an engine with an opener publishes its own, a device-less harness
    /// calls [`stand_open`].
    fn test_ctx(ev_tx: mpsc::Sender<EngineEvent>) -> SessionCtx {
        let shared = Shared {
            state: Arc::new(Mutex::new(PlaybackState::Connecting)),
            events: ev_tx,
            gains: EqGains::default(),
            paused: Arc::new(AtomicBool::new(false)),
            open_generation: Arc::new(AtomicU64::new(0)),
            output_pending: Arc::new(AtomicBool::new(false)),
            session: Arc::new(Mutex::new(Session::default())),
        };
        let generation = shared.begin_session("u1".into(), false);
        SessionCtx {
            cancel: Arc::new(AtomicBool::new(false)),
            download: Arc::new(Mutex::new(None)),
            ring: Arc::new(Mutex::new(None)),
            backoff: Arc::new(Mutex::new(Backoff::default())),
            reconnect_count: Arc::new(AtomicU64::new(0)),
            generation,
            clock: Arc::new(BuildClock::new(BuildBounds::for_prefetch(
                stream::prefetch_bytes(None),
            ))),
            player: Arc::new(Mutex::new(None)),
            volume: Arc::new(AtomicU32::new(1.0_f32.to_bits())),
            output: Arc::new(Mutex::new(None)),
            restart: Arc::new(AtomicBool::new(false)),
            attached: Arc::new(AtomicU64::new(0)),
            shared,
        }
    }

    /// Start `run_session` against `url` on its own thread, as `Engine::play` does, minus the
    /// device: each attach's `Player` is connected to a bare mixer whose output a thread pulls at
    /// about twice real time — the device's stand-in. Until 0.1.2 the attach called
    /// `Player::clear()`, which on a second open (a reconnect after playback) waited for that pull
    /// forever when it was missing (found by `started_is_sent_once_per_session_across_a_reconnect`,
    /// M3b commit 5); the attach now makes a new `Player` and waits on nothing (F1).
    fn start_session(url: &str) -> Harness {
        start_session_with(url, None, None, None)
    }

    /// `start_session`, plus the engine thread's supervision: a thread builds its own
    /// [`Engine`] (on that thread, so nothing `!Send` moves), gives it the session and calls
    /// `tick()` every `TICK_INTERVAL` until the harness drops — the build bound, the
    /// `Reconnect` events and the ring's transitions run as in production, with no `Player`
    /// (every `if let Some(p)` arm skips it). The session's bounds are [`test_bounds`] with a
    /// 2 s format bound: the production 20 s would make every test 20 s. Opt-in: the other
    /// tests keep the tick-less harness.
    fn start_session_supervised(url: &str) -> Harness {
        start_session_bounded(url, None, test_bounds(TEST_FORMAT))
    }

    /// `start_session_supervised` with the prefetch and every bound given (review fixes F1).
    /// `prefetch` `None` is production's for a station with no bitrate (the floor).
    fn start_session_bounded(url: &str, prefetch: Option<u64>, bounds: BuildBounds) -> Harness {
        start_session_with(url, Some(Duration::ZERO), prefetch, Some(bounds))
    }

    /// `start_session_supervised` with every tick slowed by `extra` (defect B C4b): a tick
    /// period that is not `TICK_INTERVAL`, as a loaded machine gives.
    fn start_session_supervised_slow(url: &str, extra: Duration) -> Harness {
        start_session_with(url, Some(extra), None, Some(test_bounds(TEST_FORMAT)))
    }

    /// The supervised harness's output-stall threshold (F1 instrument 7d): 5 ticks, so the
    /// device-loss test waits half a second, not production's 5 s. The other harness tests
    /// keep their puller running, so it never fires there.
    const TEST_OUTPUT_STALL_TICKS: u32 = 5;

    /// The defect B tests' format bound: 2 s. At [`PACE`] that is 256 KiB, a quarter of
    /// Symphonia's 1 MiB search, so the two cannot be confused.
    const TEST_FORMAT: Duration = Duration::from_secs(2);

    /// Bounds with `format` and production's `starved`; `no_bytes` 60 s, production's floor,
    /// which a test that does not time the prefetch never reaches.
    fn test_bounds(format: Duration) -> BuildBounds {
        BuildBounds {
            format,
            starved: stream::retry_timeout(),
            no_bytes: Duration::from_secs(60),
        }
    }

    /// `ONDAR_TEST_TICK_DELAY_MS`: a sleep added to every supervised tick, standing in for a
    /// slow runner (or a loaded Mac: acceptance X1 measured a ~103 ms tick).
    fn tick_delay() -> Duration {
        Duration::from_millis(
            std::env::var("ONDAR_TEST_TICK_DELAY_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0),
        )
    }

    /// `supervised`: `Some(extra)` runs the engine's ticks, each slowed by `extra`. `bounds`
    /// replaces the session's production bounds.
    fn start_session_with(
        url: &str,
        supervised: Option<Duration>,
        prefetch: Option<u64>,
        bounds: Option<BuildBounds>,
    ) -> Harness {
        let (ev_tx, ev_rx) = mpsc::channel();
        let mut ctx = test_ctx(ev_tx);
        if let Some(b) = bounds {
            ctx.clock = Arc::new(BuildClock::new(b));
        }
        let bound_seen: Arc<Mutex<Option<(Duration, u32)>>> = Arc::new(Mutex::new(None));
        let bound_gap: Arc<Mutex<Option<Duration>>> = Arc::new(Mutex::new(None));
        static SESSIONS: AtomicUsize = AtomicUsize::new(0);
        let n = SESSIONS.fetch_add(1, Ordering::SeqCst);
        let decode_thread = format!("ondar-decode:test-{n}");
        let tick_thread = format!("ondar-tick:test-{n}");
        let tick_name = tick_thread.clone();
        let supervisor = supervised.map(|extra| {
            let stop = Arc::new(AtomicBool::new(false));
            let (session, halt, seen) = (ctx.clone(), stop.clone(), bound_seen.clone());
            let gap_seen = bound_gap.clone();
            let clock = ctx.clock.clone();
            let pause = TICK_INTERVAL + extra.max(tick_delay());
            thread::Builder::new()
                .name(tick_name)
                .spawn(move || {
                    let mut engine = Engine::new(session.shared.clone(), "Ondar/test");
                    engine.session = Some(session);
                    engine.output_stall_ticks = TEST_OUTPUT_STALL_TICKS;
                    // (the build's seq, ticks that saw it probing with a first byte)
                    let mut probing: Option<(u64, u32)> = None;
                    while !halt.load(Ordering::SeqCst) {
                        let before = clock.word();
                        let pre = clock.inputs(0);
                        let first_byte = pre.since_first_byte.is_some();
                        if build::phase_of(before) == build::phase::PROBING && first_byte {
                            let seq = build::seq_of(before);
                            match &mut probing {
                                Some((s, n)) if *s == seq => *n += 1,
                                _ => probing = Some((seq, 1)),
                            }
                        }
                        engine.tick();
                        let after = clock.word();
                        let bounded = build::phase_of(before) == build::phase::PROBING
                            && build::seq_of(after) == build::seq_of(before)
                            && build::phase_of(after) >= build::phase::BOUND_FORMAT;
                        if bounded {
                            *gap_seen.lock().unwrap() = Some(pre.longest_gap);
                        }
                        if bounded
                            && let Some(since) = clock.inputs(0).since_first_byte
                            && let Some((_, n)) = probing.take()
                        {
                            *seen.lock().unwrap() = Some((since, n));
                        }
                        thread::sleep(pause);
                    }
                })
                .expect("spawn tick thread");
            stop
        });
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let (mixer, mixer_out) = rodio::mixer::mixer(
            std::num::NonZero::new(2).expect("2"),
            std::num::NonZero::new(44_100).expect("44100"),
        );
        let output_halted = Arc::new(AtomicBool::new(false));
        let halted = output_halted.clone();
        thread::spawn(move || {
            let mut out = mixer_out;
            loop {
                if !halted.load(Ordering::SeqCst) {
                    for _ in out.by_ref().take(4410) {}
                }
                thread::sleep(Duration::from_millis(50));
            }
        });
        let url = stream::parse_url(url).expect("url");
        let client = stream::build_client("Ondar/test");
        let handle = rt.handle().clone();
        let session = ctx.clone();
        let prefetch = prefetch.unwrap_or_else(|| stream::prefetch_bytes(None));
        *lock(&session.output) = Some(stand_open(
            &session.shared,
            mixer,
            OutputFormat {
                channels: std::num::NonZero::new(2).expect("2"),
                sample_rate: std::num::NonZero::new(44_100).expect("44100"),
            },
        ));
        capture_logs();
        thread::Builder::new()
            .name(decode_thread.clone())
            .spawn(move || run_session(&session, &url, &client, &handle, prefetch))
            .expect("spawn decode thread");
        Harness {
            ctx,
            events: ev_rx,
            held: Mutex::new(None),
            started: Mutex::new(Vec::new()),
            infos: Mutex::new(Vec::new()),
            titles: Mutex::new(Vec::new()),
            decode_thread,
            tick_thread,
            output_halted,
            reconnects: Mutex::new(Vec::new()),
            supervisor,
            bound_seen,
            bound_gap,
            _rt: rt,
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            if let Some(stop) = &self.supervisor {
                stop.store(true, Ordering::SeqCst);
            }
        }
    }

    /// The test binary's logger (defect B C4): keeps the ADTS front end's lines, since F1 the
    /// build's, and since 0.1.1 the engine's receipt lines (`play received`, `stop received`,
    /// `play station_id=`), with the name of the thread that logged them and their level, so a
    /// test reads its own session's lines however many sessions run in parallel. Installed
    /// once; the other lines are dropped.
    struct Capture;

    static CAPTURED: Mutex<Vec<(String, log::Level, String)>> = Mutex::new(Vec::new());

    impl log::Log for Capture {
        fn enabled(&self, m: &log::Metadata) -> bool {
            m.level() <= log::Level::Info
        }
        fn log(&self, r: &log::Record) {
            let msg = r.args().to_string();
            const KEPT: [&str; 14] = [
                "output close abandoned",
                "output lost",
                "output opened",
                "output replaced",
                "attached",
                "output closed",
                "adts front end",
                "build",
                "play received",
                "stop received",
                "play station_id=",
                "output stalled",
                "output resumed",
                "playback error",
            ];
            if KEPT.iter().any(|p| msg.starts_with(p)) {
                let name = thread::current().name().unwrap_or_default().to_string();
                CAPTURED.lock().unwrap().push((name, r.level(), msg));
            }
        }
        fn flush(&self) {}
    }

    fn capture_logs() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            if log::set_logger(&Capture).is_ok() {
                log::set_max_level(log::LevelFilter::Info);
            }
        });
    }

    /// The `adts front end` lines this harness's decode thread logged, in order.
    fn adts_lines(h: &Harness) -> Vec<String> {
        lines_with_prefix(h, "adts front end")
    }

    /// The `build…` lines this harness's decode thread logged, in order: the first byte, and
    /// the bound's outcome (review fixes F1).
    fn build_lines(h: &Harness) -> Vec<String> {
        lines_with_prefix(h, "build")
    }

    fn lines_with_prefix(h: &Harness, prefix: &str) -> Vec<String> {
        CAPTURED
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _, m)| *t == h.decode_thread && m.starts_with(prefix))
            .map(|(_, _, m)| m.clone())
            .collect()
    }

    /// The `warn`-level lines with `prefix` this harness's decode thread logged (review 2,
    /// finding 5: a bound is one warning, the engine's `fail_build` line with the figures it
    /// decided on; the decode thread's line carrying the page's message is `info`).
    fn decode_warn_lines(h: &Harness, prefix: &str) -> Vec<String> {
        CAPTURED
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, level, m)| {
                *t == h.decode_thread && *level == log::Level::Warn && m.starts_with(prefix)
            })
            .map(|(_, _, m)| m.clone())
            .collect()
    }

    /// The kept lines whose message starts with `prefix` and contains `needle`, from any
    /// thread: the engine's receipt lines are logged on whichever thread drives `Engine`, and a
    /// unique `needle` (a station id) keeps parallel tests apart.
    fn lines_containing(prefix: &str, needle: &str) -> Vec<(log::Level, String)> {
        CAPTURED
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, _, m)| m.starts_with(prefix) && m.contains(needle))
            .map(|(_, level, m)| (*level, m.clone()))
            .collect()
    }

    /// F1 instrument 7a (0.1.1): `Engine::play` logs `play received station_id=…` at INFO as its
    /// first act, before `cancel_session` and the output's `clear` — the call that wedged the
    /// engine thread in F1 when the output had stopped pulling — and `Engine::stop` logs `stop
    /// received`. A URL that fails to parse returns with an Error state before the output is
    /// opened and before the `play station_id=` line, so the test needs no device. **What it
    /// pins:** the receipt line exists, at INFO, for the station asked for, and a parse failure
    /// writes no `play station_id=` line (so in a log, "received, then neither a `playback
    /// error` WARN nor `play station_id=`" reads as a wedge). **Fails if** either receipt line is removed, moved
    /// after the early returns, or demoted below INFO.
    #[test]
    fn play_and_stop_log_their_receipt_before_touching_the_output() {
        capture_logs();
        let (ev_tx, ev_rx) = mpsc::channel();
        let mut engine = Engine::new(test_ctx(ev_tx).shared, "Ondar/test");
        engine.play("not a url", "st-7a-receipt", None);
        assert_eq!(
            lines_containing("play received", "st-7a-receipt"),
            vec![(
                log::Level::Info,
                "play received station_id=st-7a-receipt".to_string()
            )]
        );
        assert_eq!(
            lines_containing("play station_id=", "st-7a-receipt"),
            [] as [(log::Level, String); 0]
        );
        let error_state = ev_rx.try_iter().any(|ev| {
            matches!(
                ev,
                EngineEvent::State(PlaybackState::Error {
                    code: ErrorCode::InvalidUrl,
                    ..
                })
            )
        });
        assert!(error_state, "a bad URL ends in an InvalidUrl error state");
        let before = lines_containing("stop received", "").len();
        engine.stop();
        assert!(lines_containing("stop received", "").len() > before);
    }

    /// The kept `output stalled` / `output resumed` lines this harness's engine thread logged.
    fn tick_lines(h: &Harness, prefix: &str) -> Vec<(log::Level, String)> {
        CAPTURED
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _, m)| *t == h.tick_thread && m.starts_with(prefix))
            .map(|(_, level, m)| (*level, m.clone()))
            .collect()
    }

    /// Wait up to `within` for `f` to hold, polling every 20 ms; the timeout is a hang guard.
    fn eventually(within: Duration, f: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if f() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        f()
    }

    /// F1 instrument 7d, the device-loss case (Martín's test A, 2026-10-26: Bluetooth
    /// headphones disconnected while playing): the session reaches `Playing`, then the output
    /// stops pulling while the state stays `Playing` — no underrun is counted, because an
    /// underrun needs a pull. **What it pins:** exactly one `output stalled` WARN from the engine
    /// thread, with the state still `Playing`; then, when the output pulls again, one `output
    /// resumed` INFO. **Fails if** the engine stops watching `RingStats::pulled`, if the WARN is
    /// gated on a state the device-loss case does not reach, or if the latch lets it repeat.
    #[test]
    fn a_lost_output_while_playing_logs_one_stall_warning_then_resumes() {
        let server = paced_server(vec![Answer {
            head: Vec::new(),
            body: Arc::new(wav_response(10.0)),
            bytes_per_sec: 0,
            after: After::Close,
        }]);
        let h = start_session_supervised(&server.url);
        let seen = states_until(&h, GUARD, |s| *s == PlaybackState::Playing);
        assert_eq!(last(&seen), PlaybackState::Playing, "{seen:?}");
        h.output_halted.store(true, Ordering::SeqCst);
        assert!(
            eventually(Duration::from_secs(10), || !tick_lines(
                &h,
                "output stalled"
            )
            .is_empty()),
            "no stall warning within 10 s of the output stopping"
        );
        assert_eq!(h.ctx.shared.state(), PlaybackState::Playing);
        let warned = tick_lines(&h, "output stalled");
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert_eq!(warned[0].0, log::Level::Warn);
        assert!(warned[0].1.contains("station_id=u1"), "{warned:?}");
        // Several thresholds more, still halted: the latch holds it to one line.
        thread::sleep(TICK_INTERVAL * TEST_OUTPUT_STALL_TICKS * 3);
        assert_eq!(tick_lines(&h, "output stalled").len(), 1);
        h.output_halted.store(false, Ordering::SeqCst);
        assert!(
            eventually(Duration::from_secs(10), || !tick_lines(
                &h,
                "output resumed"
            )
            .is_empty()),
            "no resume line within 10 s of the output pulling again"
        );
        assert_eq!(tick_lines(&h, "output resumed")[0].0, log::Level::Info);
        h.ctx.cancel();
    }

    /// The test seam's output (0.1.2, F1; beta item 1): a bare mixer whose output a thread pulls
    /// at about twice real time while `halted` is clear, standing in for the device; `opens`
    /// counts every open, `opened` the UIDs in order. Dropping the guard ends the puller after
    /// `drop_delay` and sets its `closed` flag. The devices are scripted through [`TestOutput`]:
    /// the default, the list, a device leaving, the watcher's messages.
    struct TestOpener {
        halted: Arc<AtomicBool>,
        opens: Arc<AtomicUsize>,
        opened: Arc<Mutex<Vec<String>>>,
        /// Whether the previous open's guard had been dropped when each open was made.
        prev_closed_at_open: Arc<Mutex<Vec<bool>>>,
        fail: Arc<AtomicUsize>,
        signal: Arc<Mutex<Option<OutputSignal>>>,
        loud: Arc<Mutex<Vec<Arc<AtomicU64>>>>,
        delay: Arc<Mutex<Duration>>,
        drop_delay: Arc<Mutex<Duration>>,
        closed: Arc<Mutex<Vec<Arc<AtomicBool>>>>,
        devices: Arc<Mutex<TestDevices>>,
        /// Run once inside the next open, before it returns: what happens to the host while the
        /// engine thread is in the open (F6b: the default moving).
        during_open: DuringOpen,
        watch_tx: Arc<Mutex<Option<mpsc::Sender<OutputMsg>>>>,
        watch_starts: Arc<AtomicUsize>,
        watch_stops: Arc<AtomicUsize>,
        /// The stops that joined the thread (the shutdown's), OCR a3-1.
        watch_joins: Arc<AtomicUsize>,
        /// The sample rate the next opens report (A4: a Bluetooth device at 44.1 kHz after the
        /// speakers at 48 kHz, and the chain converts to it).
        sample_rate: Arc<AtomicU32>,
        /// Every `current_default()` and `present()` the engine asked (the chat's C2: none on a
        /// `Tick`).
        host_calls: Arc<AtomicUsize>,
    }

    /// See `TestOpener::during_open`.
    type DuringOpen = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

    /// The scripted host: one output `test-out` as the default unless a test says otherwise.
    struct TestDevices {
        default: Option<String>,
        present: Vec<String>,
    }

    const TEST_OUT: &str = "test-out";
    /// The fresh device whose open waits (D5: the jack alone).
    const JACK: &str = crate::output::owner::JACK_UID;

    impl TestOpener {
        fn new(halted: Arc<AtomicBool>) -> Self {
            Self {
                halted,
                opens: Arc::new(AtomicUsize::new(0)),
                opened: Arc::new(Mutex::new(Vec::new())),
                prev_closed_at_open: Arc::new(Mutex::new(Vec::new())),
                fail: Arc::new(AtomicUsize::new(0)),
                signal: Arc::new(Mutex::new(None)),
                loud: Arc::new(Mutex::new(Vec::new())),
                delay: Arc::new(Mutex::new(Duration::ZERO)),
                drop_delay: Arc::new(Mutex::new(Duration::ZERO)),
                closed: Arc::new(Mutex::new(Vec::new())),
                devices: Arc::new(Mutex::new(TestDevices {
                    default: Some(TEST_OUT.into()),
                    present: vec![TEST_OUT.into()],
                })),
                during_open: Arc::new(Mutex::new(None)),
                watch_tx: Arc::new(Mutex::new(None)),
                watch_starts: Arc::new(AtomicUsize::new(0)),
                watch_stops: Arc::new(AtomicUsize::new(0)),
                watch_joins: Arc::new(AtomicUsize::new(0)),
                host_calls: Arc::new(AtomicUsize::new(0)),
                sample_rate: Arc::new(AtomicU32::new(44_100)),
            }
        }

        fn handles(&self) -> TestOutput {
            TestOutput {
                opens: self.opens.clone(),
                opened: self.opened.clone(),
                prev_closed_at_open: self.prev_closed_at_open.clone(),
                fail: self.fail.clone(),
                signal: self.signal.clone(),
                loud: self.loud.clone(),
                delay: self.delay.clone(),
                drop_delay: self.drop_delay.clone(),
                closed: self.closed.clone(),
                devices: self.devices.clone(),
                during_open: self.during_open.clone(),
                watch_tx: self.watch_tx.clone(),
                watch_starts: self.watch_starts.clone(),
                watch_stops: self.watch_stops.clone(),
                watch_joins: self.watch_joins.clone(),
                host_calls: self.host_calls.clone(),
                sample_rate: self.sample_rate.clone(),
            }
        }
    }

    /// The handles a test keeps once the opener has moved into the engine.
    struct TestOutput {
        opens: Arc<AtomicUsize>,
        opened: Arc<Mutex<Vec<String>>>,
        prev_closed_at_open: Arc<Mutex<Vec<bool>>>,
        fail: Arc<AtomicUsize>,
        signal: Arc<Mutex<Option<OutputSignal>>>,
        loud: Arc<Mutex<Vec<Arc<AtomicU64>>>>,
        delay: Arc<Mutex<Duration>>,
        drop_delay: Arc<Mutex<Duration>>,
        closed: Arc<Mutex<Vec<Arc<AtomicBool>>>>,
        devices: Arc<Mutex<TestDevices>>,
        during_open: DuringOpen,
        watch_tx: Arc<Mutex<Option<mpsc::Sender<OutputMsg>>>>,
        watch_starts: Arc<AtomicUsize>,
        watch_stops: Arc<AtomicUsize>,
        watch_joins: Arc<AtomicUsize>,
        host_calls: Arc<AtomicUsize>,
        sample_rate: Arc<AtomicU32>,
    }

    impl TestOutput {
        /// The next `n` opens fail (A5: one failure is retried, two end in `Error { Device }`).
        fn fail_next_open(&self, n: usize) {
            self.fail.store(n, Ordering::SeqCst);
        }

        /// The open output reports its device gone (cpal's `DeviceNotAvailable`).
        fn fire_loss(&self) {
            self.fire(OutputEvent::DeviceGone);
        }

        /// The open output reports a nominal-rate change (cpal's `StreamInvalidated`).
        fn fire_reopen(&self) {
            self.fire(OutputEvent::Reopen);
        }

        fn fire(&self, event: OutputEvent) {
            lock(&self.signal)
                .as_ref()
                .expect("an output was opened")
                .fire(event);
        }

        /// The watcher sees the default move to `uid`, `fresh` or not; the device is in the list
        /// from now on.
        fn default_changed(&self, uid: &str, fresh: bool) {
            {
                let mut d = lock(&self.devices);
                d.default = Some(uid.into());
                if !d.present.iter().any(|p| p == uid) {
                    d.present.push(uid.into());
                }
            }
            self.watch(OutputEvent::DefaultChanged {
                uid: uid.into(),
                fresh,
            });
        }

        /// `uid` leaves the device list; what macOS then does is the test's to script.
        fn remove(&self, uid: &str) {
            lock(&self.devices).present.retain(|p| p != uid);
        }

        /// No output device at all: the list empty, the default `None`, the watcher's `NoDefault`.
        fn no_devices(&self) {
            {
                let mut d = lock(&self.devices);
                d.default = None;
                d.present.clear();
            }
            self.watch(OutputEvent::NoDefault);
        }

        fn watch(&self, event: OutputEvent) {
            if let Some(tx) = lock(&self.watch_tx).as_ref() {
                tx.send(OutputMsg {
                    generation: None,
                    event,
                })
                .expect("the engine is running");
            }
        }

        fn loud(&self, n: usize) -> u64 {
            lock(&self.loud)
                .get(n)
                .map_or(0, |c| c.load(Ordering::SeqCst))
        }

        fn closed(&self, n: usize) -> bool {
            lock(&self.closed)
                .get(n)
                .is_some_and(|c| c.load(Ordering::SeqCst))
        }

        fn opened(&self) -> Vec<String> {
            lock(&self.opened).clone()
        }

        fn prev_closed_at_open(&self, n: usize) -> Option<bool> {
            lock(&self.prev_closed_at_open).get(n).copied()
        }

        fn watch_starts(&self) -> usize {
            self.watch_starts.load(Ordering::SeqCst)
        }

        fn watch_stops(&self) -> usize {
            self.watch_stops.load(Ordering::SeqCst)
        }

        fn host_calls(&self) -> usize {
            self.host_calls.load(Ordering::SeqCst)
        }

        fn watch_joins(&self) -> usize {
            self.watch_joins.load(Ordering::SeqCst)
        }
    }

    /// The guard of a test open: its drop waits `delay` (a device's dispose, 74–289 ms measured)
    /// and then sets `closed`, which ends the puller.
    struct StopOnDrop {
        closed: Arc<AtomicBool>,
        delay: Duration,
    }

    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            thread::sleep(self.delay);
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    impl crate::output::owner::Host for TestOpener {
        fn current_default(&self) -> Option<String> {
            self.host_calls.fetch_add(1, Ordering::SeqCst);
            lock(&self.devices).default.clone()
        }

        fn present(&self, uid: &str) -> bool {
            self.host_calls.fetch_add(1, Ordering::SeqCst);
            lock(&self.devices).present.iter().any(|p| p == uid)
        }
    }

    impl OutputOpener for TestOpener {
        fn open(&mut self, uid: &str, signal: OutputSignal) -> Result<Opened, OpenError> {
            thread::sleep(*lock(&self.delay));
            if let Some(f) = lock(&self.during_open).take() {
                f();
            }
            self.opens.fetch_add(1, Ordering::SeqCst);
            lock(&self.opened).push(uid.into());
            let prev_closed = lock(&self.closed)
                .last()
                .is_none_or(|c| c.load(Ordering::SeqCst));
            lock(&self.prev_closed_at_open).push(prev_closed);
            if self
                .fail
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                    (n > 0).then(|| n.saturating_sub(1))
                })
                .is_ok()
            {
                return Err(OpenError::did_not_start(uid, "no output device (test)"));
            }
            *lock(&self.signal) = Some(signal);
            let loud = Arc::new(AtomicU64::new(0));
            lock(&self.loud).push(loud.clone());
            let rate = std::num::NonZero::new(self.sample_rate.load(Ordering::SeqCst))
                .expect("a non-zero test sample rate");
            let (mixer, mixer_out) =
                rodio::mixer::mixer(std::num::NonZero::new(2).expect("2"), rate);
            let (halted, closed) = (self.halted.clone(), Arc::new(AtomicBool::new(false)));
            lock(&self.closed).push(closed.clone());
            let ended = closed.clone();
            thread::spawn(move || {
                let mut out = mixer_out;
                while !ended.load(Ordering::SeqCst) {
                    if !halted.load(Ordering::SeqCst) {
                        let n = out.by_ref().take(4410).filter(|x| x.abs() > 0.05).count();
                        loud.fetch_add(n as u64, Ordering::SeqCst);
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            });
            Ok(Opened {
                mixer,
                format: OutputFormat {
                    channels: std::num::NonZero::new(2).expect("2"),
                    sample_rate: rate,
                },
                guard: Box::new(StopOnDrop {
                    closed,
                    delay: *lock(&self.drop_delay),
                }),
            })
        }

        /// As the production watcher, seeded with the UID just opened (F6b, OCR finding 5): a
        /// scripted default that is already another device is its first report. The rule itself
        /// is `WatchState::seeded`'s, pinned in `output::watch_tests`.
        fn start_watch(&mut self, tx: mpsc::Sender<OutputMsg>, opened: &str) {
            let mut slot = lock(&self.watch_tx);
            if slot.is_none() {
                let mut seeded = crate::output::WatchState::seeded(opened);
                let devices = lock(&self.devices);
                let first = crate::output::Snapshot {
                    default_uid: devices.default.clone(),
                    outputs: devices.present.clone(),
                };
                if let Some(event) = seeded.observe(first, Instant::now()) {
                    let _ = tx.send(OutputMsg {
                        generation: None,
                        event,
                    });
                }
                *slot = Some(tx);
                self.watch_starts.fetch_add(1, Ordering::SeqCst);
            }
        }

        fn stop_watch(&mut self, join: bool) {
            if lock(&self.watch_tx).take().is_some() {
                self.watch_stops.fetch_add(1, Ordering::SeqCst);
                if join {
                    self.watch_joins.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
    }

    /// The kept lines with `prefix` logged on the thread named `thread`, in order.
    fn thread_lines(thread: &str, prefix: &str) -> Vec<String> {
        CAPTURED
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _, m)| t == thread && m.starts_with(prefix))
            .map(|(_, _, m)| m.clone())
            .collect()
    }

    /// Wait up to `within` for an event `f` accepts, dropping the others; the timeout is a hang
    /// guard, never the claim.
    fn await_event(
        rx: &Receiver<EngineEvent>,
        within: Duration,
        f: impl Fn(&EngineEvent) -> bool,
    ) -> bool {
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(ev) if f(&ev) => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    }

    /// F1 (0.1.2), the wedge itself, through the engine's own command loop: a session plays, the
    /// output stops pulling (the device lost), then the user plays another station and stops.
    /// Until 0.1.2 `Engine::play` called `Player::clear()` on the playing session's player, which
    /// waits without a timeout for the output to pull, so the engine thread never reached the
    /// second station's `play station_id=` line, never handled `Stop`, and never wrote `Idle`.
    /// **What it pins:** with the output halted, the engine still starts the second session and
    /// handles `Stop` (its receipt line and `Idle`, read after awaiting the event). **Fails if**
    /// any call on the engine thread's `play` or `stop` path waits on the output again: it failed
    /// on `3ddb31c` with this test's plant (`_handover/v012/plants/f1-test1-3ddb31c.patch`), no
    /// `Idle` within the guard.
    #[test]
    fn a_halted_output_never_stops_the_engine_answering() {
        capture_logs();
        let one = paced_server(vec![Answer {
            head: Vec::new(),
            body: Arc::new(wav_response(10.0)),
            bytes_per_sec: 0,
            after: After::Hold,
        }]);
        let two = paced_server(vec![Answer {
            head: Vec::new(),
            body: Arc::new(wav_response(10.0)),
            bytes_per_sec: 0,
            after: After::Hold,
        }]);
        let (ev_tx, ev_rx) = mpsc::channel();
        let shared = test_ctx(ev_tx).shared;
        let halted = Arc::new(AtomicBool::new(false));
        let opener = TestOpener::new(halted.clone());
        let (tx, rx) = mpsc::channel();
        let name = "ondar-audio:test-f1-halted";
        thread::Builder::new()
            .name(name.into())
            .spawn(move || Engine::with_opener(shared, "Ondar/test", Box::new(opener)).run(&rx))
            .expect("spawn engine");
        tx.send(AudioCommand::Play {
            url: one.url.clone(),
            station_id: "st-f1-one".into(),
            bitrate_kbps: None,
        })
        .expect("send");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { station_id } if station_id == "st-f1-one"
            )),
            "the first station never played"
        );
        halted.store(true, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(300));
        tx.send(AudioCommand::Play {
            url: two.url.clone(),
            station_id: "st-f1-two".into(),
            bitrate_kbps: None,
        })
        .expect("send");
        tx.send(AudioCommand::Stop).expect("send");
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Idle)),
            "no Idle after Stop: the engine thread is waiting on the halted output"
        );
        assert_eq!(
            thread_lines(name, "play station_id=st-f1-two").len(),
            1,
            "the second session started"
        );
        assert_eq!(thread_lines(name, "stop received").len(), 1);
        drop(tx);
    }

    /// An engine on its own thread named `name`, as `AudioEngine::start` runs it, with `opener`
    /// for its output: the commands' sender and the events' receiver.
    fn spawn_engine(
        name: &str,
        opener: TestOpener,
    ) -> (mpsc::Sender<AudioCommand>, Receiver<EngineEvent>) {
        spawn_engine_with(name, opener, OUTPUT_STALL_TICKS)
    }

    /// `spawn_engine` with the output-stall threshold set (7d), as the supervised harness sets it.
    fn spawn_engine_with(
        name: &str,
        opener: TestOpener,
        stall_ticks: u32,
    ) -> (mpsc::Sender<AudioCommand>, Receiver<EngineEvent>) {
        spawn_engine_configured(name, opener, move |e| e.output_stall_ticks = stall_ticks)
    }

    /// `spawn_engine` with `configure` applied to the engine before it runs (a test's shortened
    /// limits).
    fn spawn_engine_configured(
        name: &str,
        opener: TestOpener,
        configure: impl FnOnce(&mut Engine) + Send + 'static,
    ) -> (mpsc::Sender<AudioCommand>, Receiver<EngineEvent>) {
        let (ev_tx, ev_rx) = mpsc::channel();
        let shared = test_ctx(ev_tx).shared;
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let mut engine = Engine::with_opener(shared, "Ondar/test", Box::new(opener));
                configure(&mut engine);
                engine.run(&rx);
            })
            .expect("spawn engine");
        (tx, ev_rx)
    }

    /// A paced server answering every connection with 60 s of a 440 Hz tone, then holding: at
    /// the test output's twice-real-time pull that lasts 30 s, past [`GUARD`], so no reconnect a
    /// test awaits can come from the stream running out.
    fn tone_server() -> Paced {
        paced_server(vec![Answer {
            head: Vec::new(),
            body: Arc::new(tone_wav_response(44_100, 2, 440.0, 60.0)),
            bytes_per_sec: 0,
            after: After::Hold,
        }])
    }

    fn play(tx: &mpsc::Sender<AudioCommand>, url: &str, station_id: &str) {
        tx.send(AudioCommand::Play {
            url: url.into(),
            station_id: station_id.into(),
            bitrate_kbps: None,
        })
        .expect("send");
    }

    /// The start of every loss test: `server` playing on a fresh engine's first output.
    fn playing_engine(
        name: &str,
        server: &Paced,
        station_id: &str,
        configure: impl FnOnce(&mut Engine) + Send + 'static,
    ) -> (
        mpsc::Sender<AudioCommand>,
        Receiver<EngineEvent>,
        TestOutput,
    ) {
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine_configured(name, opener, configure);
        play(&tx, &server.url, station_id);
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        (tx, ev_rx, out)
    }

    /// Merge B, B3 (D2, D3): the output's device is gone (cpal's `DeviceNotAvailable`) while a
    /// station plays. **What it pins:** the next state is `Paused` and the output is released; the
    /// device coming back and macOS moving its default to it opens nothing and changes no state;
    /// Resume opens the current default and reconnects the stream live, `Buffering`,
    /// `Reconnecting { 1 }`, `Buffering`, `Playing`, on a second connection, heard on the second
    /// output, with no second `Started`. **Fails if** the loss is a switch (merge A: `Buffering`,
    /// `Playing` on the speakers), if the return resumes, if Resume opens nothing (mutation: no
    /// `ensure_output` in `resume`: `Buffering` for ever) or plays the seconds buffered before the
    /// loss (mutation: neither `restart` nor the cancel: no `Reconnecting`).
    #[test]
    fn a_lost_output_pauses_and_resume_plays_live_on_the_current_one() {
        capture_logs();
        let server = tone_server();
        let name = "ondar-audio:test-b3-loss";
        let (tx, ev_rx, out) = playing_engine(name, &server, "st-b3-loss", |_| {});
        assert!(
            eventually(GUARD, || out.loud(0) > 0),
            "the first output never heard the session"
        );
        out.fire_loss();
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Paused));
        assert!(
            eventually(GUARD, || out.closed(0)),
            "the lost output was never released"
        );
        out.default_changed("bt", true);
        // Room for the engine to act on the return, were it to: a wrong state is the next one read.
        thread::sleep(TICK_INTERVAL * 5);
        assert_eq!(out.opened(), [TEST_OUT], "the return opened an output");
        tx.send(AudioCommand::Resume).expect("send");
        let seen = events_through_playing(&tx, &ev_rx);
        assert_eq!(
            states_of(&seen),
            vec![
                PlaybackState::Buffering,
                PlaybackState::Reconnecting { attempt: 1 },
                PlaybackState::Buffering,
                PlaybackState::Playing
            ]
        );
        assert!(
            !seen
                .iter()
                .any(|ev| matches!(ev, EngineEvent::Started { .. })),
            "a second Started: {seen:?}"
        );
        assert_eq!(out.opened(), [TEST_OUT, "bt"]);
        assert_eq!(server.connections.load(Ordering::SeqCst), 2);
        tx.send(AudioCommand::Resume).expect("send");
        assert!(
            eventually(GUARD, || out.loud(1) > 0),
            "the resumed session was not heard on the new output"
        );
        assert_eq!(thread_lines(name, "output lost (").len(), 1);
        drop(tx);
    }

    /// Merge B, B3: a loss seen as a default change, on a device the session was switched to.
    /// **What it pins:** the speakers, then `bt` with the speakers still there: plays on; then
    /// `bt` gone and the default back on the speakers: `Paused`, and no third open. **Fails if**
    /// the change is a switch whatever is left of the previous device (merge A), or if the device
    /// asked about is the first one opened, not the one held (the speakers, still there: it would
    /// play on).
    #[test]
    fn a_default_change_after_the_held_device_left_pauses() {
        let server = tone_server();
        let (tx, ev_rx, out) =
            playing_engine("ondar-audio:test-b3-gone", &server, "st-b3-gone", |_| {});
        out.default_changed("bt", false);
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Buffering));
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Playing));
        out.remove("bt");
        out.default_changed(TEST_OUT, false);
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Paused));
        assert!(eventually(GUARD, || out.closed(1)), "bt was never released");
        thread::sleep(TICK_INTERVAL * 5);
        assert_eq!(out.opened(), [TEST_OUT, "bt"]);
        assert!(
            !states_of(&ev_rx.try_iter().collect::<Vec<_>>())
                .iter()
                .any(|s| *s != PlaybackState::Paused),
            "the pause did not hold"
        );
        drop(tx);
    }

    /// Merge B, R3 end to end: a session paused by a loss is ended at the limit. **What it pins:**
    /// loss, `Paused`, and with no output open the server sees its connection close; Resume then
    /// replays the station, `Connecting` first, with no second `Started`. **Fails if** the paused
    /// close needs an open output (mutation: drop `|| (self.watching && self.owner.at_rest())`:
    /// the connection is held for as long as the pause lasts).
    #[test]
    fn a_loss_paused_session_closes_its_connection_and_resume_replays_it() {
        let server = tone_server();
        let (tx, ev_rx, out) =
            playing_engine("ondar-audio:test-b3-park", &server, "st-b3-park", |e| {
                e.output_idle_close = TEST_IDLE_CLOSE;
            });
        out.fire_loss();
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Paused));
        assert!(
            eventually(GUARD, || server.closed.load(Ordering::SeqCst) == 1),
            "the paused session's connection was never closed"
        );
        tx.send(AudioCommand::Resume).expect("send");
        let seen = events_through_playing(&tx, &ev_rx);
        assert_eq!(
            states_of(&seen),
            vec![
                PlaybackState::Connecting,
                PlaybackState::Buffering,
                PlaybackState::Playing
            ]
        );
        assert!(
            !seen
                .iter()
                .any(|ev| matches!(ev, EngineEvent::Started { .. })),
            "a second Started: {seen:?}"
        );
        drop(tx);
    }

    /// F1 test 3 (0.1.2), as merge B leaves it: the output is lost, and the Resume finds no output
    /// that starts. **What it pins:** the loss itself is `Paused`, no Error; the Resume ends in
    /// `Error { code: Device }`, with one `playback error` WARN for the station (0.1.1's 9c line),
    /// after exactly one open and its one retry (the owner's `Waiting { retry }`; three opens in
    /// all). **Fails if** the failed open leaves the state `Playing` or `Buffering`, if it retries
    /// without end (a fourth open), or if it never retries (two opens). The WARN is written after
    /// the Error event is sent (`Shared::write_with` logs once the session lock is released), so
    /// the test waits for the line rather than reading the log on the event: read at once, a slow
    /// runner saw none (CI run 48833531847, 2026-12-11; a 300 ms delay planted before the WARN
    /// failed the read-at-once form 3 of 3).
    #[test]
    fn a_resume_after_a_loss_with_no_output_that_starts_ends_in_a_device_error() {
        capture_logs();
        let server = tone_server();
        let (tx, ev_rx, out) =
            playing_engine("ondar-audio:test-f1-noout", &server, "st-f1-noout", |_| {});
        out.fail.store(usize::MAX, Ordering::SeqCst);
        out.fire_loss();
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Paused));
        tx.send(AudioCommand::Resume).expect("send");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::State(PlaybackState::Error {
                    code: ErrorCode::Device,
                    ..
                })
            )),
            "no Device error after a Resume with no output to open"
        );
        assert!(
            eventually(GUARD, || !lines_containing("playback error", "st-f1-noout")
                .is_empty()),
            "no playback error line after the Device error"
        );
        let lines = lines_containing("playback error", "st-f1-noout");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].1.contains("code=Device"), "{lines:?}");
        assert_eq!(
            out.opens.load(Ordering::SeqCst),
            3,
            "one open attempt and its one retry"
        );
        drop(tx);
    }

    /// Beta item 1, A3 (F9's P2f): a switch releases the old output and opens the new one only
    /// once the drop thread has reported `Dropped`. **What it pins:** with a 300 ms drop, the
    /// second open finds the first guard already dropped (`prev_closed_at_open`), comes at least
    /// 300 ms after the change, is on the new UID, and the session plays on it (loud samples on the
    /// second mixer, read after awaiting `Playing`). **Fails if** the open is made on
    /// `DefaultChanged` instead of on `Dropped` (mutation: `Action::Open` beside `Release` in the
    /// Open row: the second open sees the first guard alive), or if the new output is not the
    /// default the watcher named.
    #[test]
    fn a_switch_awaits_the_old_outputs_drop_before_opening() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        *lock(&out.drop_delay) = Duration::from_millis(300);
        let (tx, ev_rx) = spawn_engine("ondar-audio:test-switch-drop", opener);
        play(&tx, &server.url, "st-switch-drop");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        let changed_at = Instant::now();
        out.default_changed("bt", false);
        assert!(
            eventually(GUARD, || out.opens.load(Ordering::SeqCst) == 2),
            "no second open after the default changed"
        );
        assert!(
            changed_at.elapsed() >= Duration::from_millis(300),
            "the second open came before the first guard could have dropped"
        );
        assert_eq!(
            out.prev_closed_at_open(1),
            Some(true),
            "the second open was made while the first guard was still alive"
        );
        assert_eq!(out.opened(), vec![TEST_OUT.to_string(), "bt".to_string()]);
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Playing)),
            "the session never played after the switch"
        );
        assert!(
            eventually(GUARD, || out.loud(1) > 0),
            "the session's audio never reached the new output"
        );
        drop(tx);
    }

    /// Beta item 1, A3 (D4.4, R1 of 2026-11-19): a device that appeared at the change is opened
    /// `fresh_wait` after it; one that existed is opened at once; and while the output is away
    /// the listener sees `Buffering`, never `Playing` (review R1's `decide_tick` half). **What it
    /// pins:** with `fresh_wait` 2 s, a fresh default's open comes no sooner than 2 s after the
    /// change (one open at 0.5 s), the first state after the change is `Buffering`, `Playing`
    /// arrives only once the second open exists; then an existing default's open comes within
    /// 500 ms. **Fails if** the wait is skipped (mutation: `wait(_) = ZERO`), if the fresh flag is
    /// ignored the other way (the third open late), or if `decide_tick` lifts `Buffering` on the
    /// refilled ring during the wait (mutation: drop `output_switching` and `unattached` from
    /// `decide_tick`: `Playing` with one open).
    #[test]
    fn a_fresh_device_waits_and_an_existing_one_does_not() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine_configured("ondar-audio:test-fresh-wait", opener, |e| {
            e.fresh_wait = Duration::from_secs(2);
        });
        play(&tx, &server.url, "st-fresh-wait");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        let changed_at = Instant::now();
        out.default_changed(JACK, true);
        assert_eq!(
            next_state(&ev_rx),
            Some(PlaybackState::Buffering),
            "the switch did not show Buffering"
        );
        thread::sleep(Duration::from_millis(500));
        assert_eq!(
            out.opens.load(Ordering::SeqCst),
            1,
            "a fresh device was opened early"
        );
        let opens_at_playing = std::cell::Cell::new(None);
        assert!(
            await_event(&ev_rx, GUARD, |ev| {
                if *ev == EngineEvent::State(PlaybackState::Playing) {
                    opens_at_playing.set(Some(out.opens.load(Ordering::SeqCst)));
                    true
                } else {
                    false
                }
            }),
            "the session never played after the fresh switch"
        );
        assert_eq!(
            opens_at_playing.get(),
            Some(2),
            "Playing was written before the new output existed"
        );
        assert!(
            changed_at.elapsed() >= Duration::from_secs(2),
            "the fresh device's open came before the wait"
        );
        let changed_at = Instant::now();
        out.default_changed(TEST_OUT, false);
        assert!(
            eventually(GUARD, || out.opens.load(Ordering::SeqCst) == 3),
            "no open for the existing device"
        );
        assert!(
            changed_at.elapsed() < Duration::from_millis(500),
            "an existing device waited: {:?}",
            changed_at.elapsed()
        );
        drop(tx);
    }

    /// Beta item 1, A3: a message from an output the owner has already replaced is dropped by
    /// its generation. **What it pins:** after a switch, the first output's `DeviceGone` changes
    /// nothing: no third open, no `output lost` line, read after a Pause/Resume round trip that
    /// orders the engine's drain after the stale message. **Fails if** the generation check is
    /// dropped from `drain_output_events` (a third open and a WARN).
    #[test]
    fn a_stale_message_from_a_replaced_output_is_ignored() {
        capture_logs();
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let name = "ondar-audio:test-stale-signal";
        let (tx, ev_rx) = spawn_engine(name, opener);
        play(&tx, &server.url, "st-stale");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        let first = lock(&out.signal).clone().expect("the first open's signal");
        out.default_changed("bt", false);
        assert!(
            eventually(GUARD, || out.opens.load(Ordering::SeqCst) == 2),
            "no second open after the default changed"
        );
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Playing)),
            "the session never played after the switch"
        );
        first.fire(OutputEvent::DeviceGone);
        tx.send(AudioCommand::Pause).expect("send");
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Paused)),
            "no Paused"
        );
        tx.send(AudioCommand::Resume).expect("send");
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Playing)),
            "no Playing after Resume"
        );
        assert_eq!(
            out.opens.load(Ordering::SeqCst),
            2,
            "the stale loss reopened"
        );
        assert!(
            thread_lines(name, "output lost").is_empty(),
            "the stale loss was logged"
        );
        drop(tx);
    }

    /// Beta item 1, A3 (review R4): cpal's `StreamInvalidated` on the pinned stream (its device
    /// changed its nominal sample rate; cpal paused the stream) reopens the same device, old unit
    /// gone first, and the session plays on the new unit. **What it pins:** one more open, of the
    /// same UID, after the first guard dropped; `Playing` again; loud samples on the second mixer.
    /// **Fails if** the kind is not mapped (no second open), or if it is treated as a loss to
    /// another device (a different UID).
    #[test]
    fn a_rate_change_reopens_the_same_device_and_the_session_plays_on() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine("ondar-audio:test-rate-change", opener);
        play(&tx, &server.url, "st-rate");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        out.fire_reopen();
        assert!(
            eventually(GUARD, || out.opens.load(Ordering::SeqCst) == 2),
            "no reopen after the rate change"
        );
        assert_eq!(
            out.opened(),
            vec![TEST_OUT.to_string(), TEST_OUT.to_string()]
        );
        assert_eq!(
            out.prev_closed_at_open(1),
            Some(true),
            "reopened before the drop"
        );
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Playing)),
            "the session never played after the reopen"
        );
        assert!(
            eventually(GUARD, || out.loud(1) > 0),
            "the session's audio never reached the new unit"
        );
        drop(tx);
    }

    /// Beta item 1, A3 (review R5): no output device at all. **What it pins:** a `play` with the
    /// host reporting no default output ends in `Error { code: Device }` with
    /// `NO_OUTPUT_MESSAGE` (since F6a after the owner's hold, 300 ms, not on the first read), and
    /// no open is attempted. **Fails if** the owner opens (mutation:
    /// `current_default.unwrap_or_default()` in the Closed + Play cell) or looks for a default
    /// without end (mutation: drop `Seeking`'s `until` arm: no Error within the guard).
    #[test]
    fn a_play_with_no_output_device_fails_with_the_no_output_text() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        out.no_devices();
        let (tx, ev_rx) = spawn_engine("ondar-audio:test-no-device", opener);
        play(&tx, &server.url, "st-no-device");
        let message = std::cell::RefCell::new(None);
        assert!(
            await_event(&ev_rx, GUARD, |ev| match ev {
                EngineEvent::State(PlaybackState::Error {
                    code: ErrorCode::Device,
                    message: m,
                }) => {
                    *message.borrow_mut() = Some(m.clone());
                    true
                }
                _ => false,
            }),
            "no Device error with no output device"
        );
        assert_eq!(
            message.borrow().as_deref(),
            Some(crate::output::owner::NO_OUTPUT_MESSAGE)
        );
        assert_eq!(out.opens.load(Ordering::SeqCst), 0, "an open was attempted");
        drop(tx);
    }

    /// F6a (OCR finding 7): a `play` whose one read of the default finds none still plays when a
    /// default is readable a moment later (`coreaudiod` read none for ~150 ms inside a Bluetooth →
    /// `AirPlay` switch, F3). **What it pins:** with the host's default unreadable at the `Play`
    /// and readable again 100 ms later, and no watcher running to say so (the engine has opened
    /// nothing yet), the states up to `Playing` contain no `Error` and the output was opened
    /// once. **Fails if** the `Closed` + `Play` cell fails on the one read (the unfixed
    /// table: `Error { Device }` with `NO_OUTPUT_MESSAGE` at once), or if the search relies on the
    /// watcher (no event ever comes: `Error` at the hold).
    #[test]
    fn a_play_that_reads_no_default_once_still_plays() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        lock(&out.devices).default = None;
        let (tx, ev_rx) = spawn_engine_configured("ondar-audio:test-seek", opener, |e| {
            e.no_default_hold = Duration::from_secs(5);
        });
        play(&tx, &server.url, "st-seek");
        let devices = out.devices.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            lock(&devices).default = Some(TEST_OUT.into());
        });
        let mut states = Vec::new();
        let deadline = Instant::now() + GUARD;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(ev) = ev_rx.recv_timeout(left) else {
                panic!("neither Playing nor Error: {states:?}");
            };
            if let EngineEvent::State(s) = ev {
                let ended = s == PlaybackState::Playing || is_error(&s);
                states.push(s);
                if ended {
                    break;
                }
            }
        }
        // The test engine's state starts at `Connecting` (`test_ctx`), so the play's own
        // `Connecting` is a repeat and sends no event.
        assert_eq!(
            states,
            vec![PlaybackState::Buffering, PlaybackState::Playing]
        );
        assert_eq!(out.opened(), vec![TEST_OUT.to_string()]);
        drop(tx);
    }

    /// F6a (OCR finding 6): a release whose drop does not return is given up at the owner's
    /// deadline, and the session waiting for the new output is told. **What it pins:** with the
    /// old output's drop taking 2.5 s and `release_limit` 300 ms, a switch while `Playing` shows
    /// `Buffering` then `Error { Device }` with `RELEASE_STUCK_MESSAGE`, one WARN line on the
    /// engine thread, and no second open, read again after the late drop has returned (its
    /// `Dropped` finds `Closed`). **Fails if** `Releasing` gets no `Tick` or has no deadline (the
    /// unfixed engine: `Buffering` until the drop returns, then `Playing` on the second open), or
    /// if the late `Dropped` opens anything.
    #[test]
    fn a_release_that_does_not_return_ends_in_the_stuck_error() {
        capture_logs();
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let name = "ondar-audio:test-stuck-release";
        let (tx, ev_rx) = spawn_engine_configured(name, opener, |e| {
            e.release_limit = Duration::from_millis(300);
        });
        play(&tx, &server.url, "st-stuck");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        *lock(&out.drop_delay) = Duration::from_millis(2500);
        // The guard's delay is read at the open: reopen the same device so the next release is
        // the slow one.
        out.fire_reopen();
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Buffering));
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Playing));
        out.default_changed("bt", false);
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Buffering));
        assert_eq!(
            next_state(&ev_rx),
            Some(PlaybackState::Error {
                code: ErrorCode::Device,
                message: crate::output::owner::RELEASE_STUCK_MESSAGE.into(),
            })
        );
        assert_eq!(thread_lines(name, "output close abandoned").len(), 1);
        assert!(
            eventually(GUARD, || out.closed(1)),
            "the slow drop never returned"
        );
        thread::sleep(Duration::from_millis(300));
        assert_eq!(
            out.opens.load(Ordering::SeqCst),
            2,
            "the late Dropped opened an output"
        );
        drop(tx);
    }

    /// Beta item 1, A3 (review R8) and F2 (OCR a3-1): the watcher runs from the first open to the
    /// idle close, and again from the next open to the shutdown; the idle close only tells it to
    /// stop, the shutdown joins it. **What it pins:** one start after the first play; one stop at
    /// the idle close (300 ms here) after Stop, with no join; a second start at the next play; a
    /// second stop, joined, when the engine ends. **Fails if** the idle close leaves the watcher
    /// polling (an idle Ondar waking every 100 ms), if it joins there (the engine thread held for a
    /// period plus a poll), if the shutdown does not stop and join it, or if a second open does
    /// not start it again.
    #[test]
    fn the_watcher_runs_from_the_first_open_to_the_idle_close() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine_configured("ondar-audio:test-watch-idle", opener, |e| {
            e.output_idle_close = Duration::from_millis(300);
        });
        play(&tx, &server.url, "st-watch");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        assert_eq!(
            out.watch_starts(),
            1,
            "the first open did not start the watcher"
        );
        tx.send(AudioCommand::Stop).expect("send");
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Idle)),
            "no Idle after Stop"
        );
        assert!(
            eventually(GUARD, || out.watch_stops() == 1 && out.closed(0)),
            "the idle close did not stop the watcher"
        );
        assert_eq!(out.watch_joins(), 0, "the idle close joined the watcher");
        play(&tx, &server.url, "st-watch-two");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the second station never played"
        );
        assert_eq!(
            out.watch_starts(),
            2,
            "the second open did not start the watcher"
        );
        drop(tx);
        assert!(
            eventually(GUARD, || out.watch_stops() == 2 && out.watch_joins() == 1),
            "the shutdown did not stop and join the watcher"
        );
    }

    /// F6c (OCR finding 8): the watcher stops when the owner rests `Closed` with no session for
    /// the idle limit, whether or not an output is open. Until F6c only a close of an open output
    /// stopped it, so after a switch that failed twice (`Error { Device }`, nothing open) an idle
    /// Ondar polled the host at 10 Hz until some later play succeeded. **What it pins:** with the
    /// idle limit at 300 ms, a switch whose two starts fail ends in `Error`; the watcher is then
    /// stopped once, without a join, with one output ever opened and two opens failed; and the
    /// next play starts it again. **Fails if** the close is decided on "an output is open" alone
    /// (the unfixed tick: no stop within the guard).
    #[test]
    fn the_watcher_stops_when_the_owner_rests_with_no_output() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine_configured("ondar-audio:test-watch-rest", opener, |e| {
            e.output_idle_close = Duration::from_millis(300);
            e.retry_delay = Duration::from_millis(100);
        });
        play(&tx, &server.url, "st-watch-rest");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        assert_eq!(out.watch_starts(), 1);
        out.fail_next_open(2);
        out.default_changed("bt", false);
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::State(PlaybackState::Error {
                    code: ErrorCode::Device,
                    ..
                })
            )),
            "the failed switch did not end in Error"
        );
        assert_eq!(out.opens.load(Ordering::SeqCst), 3, "one open, two failed");
        assert!(
            eventually(Duration::from_secs(5), || out.watch_stops() == 1),
            "the watcher polls on with the owner at rest and no output"
        );
        assert_eq!(out.watch_joins(), 0, "the idle stop joined the watcher");
        play(&tx, &server.url, "st-watch-rest-two");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { station_id } if station_id == "st-watch-rest-two"
            )),
            "the next station never played"
        );
        assert_eq!(
            out.watch_starts(),
            2,
            "the next open did not start it again"
        );
        drop(tx);
    }

    /// F6c (OCR finding 9): a switch adds the time the output was away to the lag estimate, not
    /// the discarded ring's 2 s as well: the discarded ring was audio not yet played, which moves
    /// the session forward. With the 2 s, 13 quick switches reconnected a session that was a few
    /// seconds behind at most (`the stream is 31.3 s behind live`, `f5/ondar-dev-f5.log`,
    /// 2026-11-23). **What it pins:** with `max_lag` 5 s, four quick switches between two devices
    /// show `Buffering` then `Playing` each, no `Reconnecting`, one connection, four
    /// `re-attaches` lines and no `reconnecting live`. **Fails if** each switch adds the ring
    /// (the unfixed estimate: 2.0 s, 4.1 s, 6.1 s: the third switch reconnects).
    #[test]
    fn quick_switches_do_not_reach_the_lag_bound() {
        capture_logs();
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let name = "ondar-audio:test-quick-switches";
        let (tx, ev_rx) = spawn_engine_configured(name, opener, |e| {
            e.max_lag = Duration::from_secs(5);
        });
        play(&tx, &server.url, "st-quick-switches");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        for (n, uid) in ["bt", TEST_OUT, "bt", TEST_OUT].into_iter().enumerate() {
            out.default_changed(uid, false);
            assert_eq!(
                next_state(&ev_rx),
                Some(PlaybackState::Buffering),
                "switch {n}"
            );
            assert_eq!(
                next_state(&ev_rx),
                Some(PlaybackState::Playing),
                "switch {n} did not re-attach"
            );
        }
        assert_eq!(server.connections.load(Ordering::SeqCst), 1, "a reconnect");
        let replaced = thread_lines(name, "output replaced");
        assert_eq!(replaced.len(), 4, "{replaced:?}");
        assert!(
            replaced.iter().all(|l| l.contains("re-attaches")),
            "{replaced:?}"
        );
        drop(tx);
    }

    /// F2 (OCR a3-4/8): `feed` is not re-entrant: an event produced while the owner's actions are
    /// applied is handled after them. **What it pins:** on an engine driven directly, a `Tick` in
    /// `Waiting` whose open succeeds ends `Open` with the session's re-attach asked, and the
    /// engine's queue is empty and not draining afterwards. **Fails if** `open_output`'s `Opened`
    /// is fed in place (mutation: `self.feeding = false` before the loop: the nested drain leaves
    /// `feeding` false while the outer loop still runs, so a second nested event would run its
    /// actions inside the outer action's; here the owner would still end `Open`, which is why the
    /// pin is the queue's state, checked with the invariant `feeding == false` at rest).
    #[test]
    fn feed_drains_a_queue_instead_of_recursing() {
        let (ev_tx, _ev_rx) = mpsc::channel();
        let shared = test_ctx(ev_tx).shared;
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let mut engine = Engine::with_opener(shared, "Ondar/test", Box::new(opener));
        engine.owner = OutputState::Waiting {
            uid: TEST_OUT.into(),
            until: Instant::now(),
            retry: false,
            last: None,
        };
        engine.feed(OutputEvent::Tick);
        assert_eq!(
            engine.owner,
            OutputState::Open {
                uid: TEST_OUT.into()
            }
        );
        assert_eq!(out.opens.load(Ordering::SeqCst), 1);
        assert!(engine.output_queue.is_empty(), "events left in the queue");
        assert!(!engine.feeding, "the drain did not finish");
        // `Open` is published (F6b): the open generation is this open's, and so is the slot's.
        assert_eq!(engine.output_generation, 1);
        assert_eq!(engine.shared.open_generation.load(Ordering::Relaxed), 1);
        assert_eq!(
            lock(&engine.output_slot).as_ref().map(|o| o.generation),
            Some(1),
            "the slot was not filled by the open"
        );
        assert!(
            !engine.shared.output_pending.load(Ordering::Relaxed),
            "an open still reads as coming after Open"
        );
        engine.opener.stop_watch(true);
    }

    /// Beta item 1, A3 (review R7): every open logs its duration. **What it pins:** one `output
    /// opened uid=… took_ms=` INFO line per open, two after a switch. **Fails if** the line is
    /// dropped or logged off the engine thread.
    #[test]
    fn every_open_logs_its_duration_once() {
        capture_logs();
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let name = "ondar-audio:test-open-log";
        let (tx, ev_rx) = spawn_engine(name, opener);
        play(&tx, &server.url, "st-open-log");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        out.default_changed("bt", false);
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Playing)),
            "the session never played after the switch"
        );
        let lines = thread_lines(name, "output opened");
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains(&format!("uid={TEST_OUT}")) && lines[0].contains("took_ms="),
            "{lines:?}"
        );
        assert!(lines[1].contains("uid=bt"), "{lines:?}");
        drop(tx);
    }

    /// The chat's C2 (2026-11-19): while the owner waits for a fresh device, the engine's 100 ms
    /// `Tick` asks the host nothing (`default_output_device()` took 35–191 ms during exactly that
    /// window, R2; the poll belongs to the watcher's thread). **What it pins:** the host-call count
    /// does not move across 500 ms of `Waiting`. **Fails if** `Env` is filled eagerly for every
    /// event (A3's `feed`: two host calls per tick).
    #[test]
    fn a_tick_while_waiting_asks_the_host_nothing() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine_configured("ondar-audio:test-lazy-env", opener, |e| {
            e.fresh_wait = Duration::from_secs(2);
        });
        play(&tx, &server.url, "st-lazy-env");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        out.default_changed(JACK, true);
        assert_eq!(
            next_state(&ev_rx),
            Some(PlaybackState::Buffering),
            "the switch did not show Buffering"
        );
        // Releasing → Dropped → Waiting settles within a few ticks; then the window.
        thread::sleep(Duration::from_millis(300));
        let before = out.host_calls();
        thread::sleep(Duration::from_millis(500));
        assert_eq!(
            out.host_calls(),
            before,
            "the engine asked the host during the wait"
        );
        drop(tx);
    }

    /// OCR a3-5 (2026-11-19): a Play that lands while the idle close's drop is in flight finds
    /// the slot empty; the decode thread must wait for the open, not end silently. **What it
    /// pins:** with a 1 s drop and a 300 ms idle close, Stop then Play inside the drop ends in
    /// `Started` for the second station on a second open. **Fails if** the attach arm treats the
    /// empty slot as "closed" while the owner is switching (A3: the session ends with no state, no
    /// `Started` within the guard).
    #[test]
    fn a_play_during_the_idle_closes_drop_still_plays() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        *lock(&out.drop_delay) = Duration::from_secs(1);
        let (tx, ev_rx) = spawn_engine_configured("ondar-audio:test-play-in-drop", opener, |e| {
            e.output_idle_close = Duration::from_millis(300);
        });
        play(&tx, &server.url, "st-in-drop-one");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the first station never played"
        );
        tx.send(AudioCommand::Stop).expect("send");
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Idle)),
            "no Idle after Stop"
        );
        // The idle close fires (the watcher stops with it); its drop runs for 1 s.
        assert!(
            eventually(GUARD, || out.watch_stops() == 1),
            "the idle close did not fire"
        );
        assert!(
            !out.closed(0),
            "the drop already finished; the window was missed"
        );
        play(&tx, &server.url, "st-in-drop-two");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { station_id } if station_id == "st-in-drop-two"
            )),
            "the second station never played: the session ended on the empty slot"
        );
        assert_eq!(out.opens.load(Ordering::SeqCst), 2);
        assert!(
            eventually(GUARD, || out.loud(1) > 0),
            "nothing heard on the second output"
        );
        drop(tx);
    }

    /// Beta item 1, A4 (plan §3): a switch re-attaches the session on the new output without a
    /// reconnect. **What it pins:** read off the event stream, a switch while `Playing` shows
    /// exactly `Buffering` then `Playing`; no `Reconnecting`, no `Reconnect` event, no second
    /// `Started`; the server saw one connection; the new output hears the session; the engine
    /// logged the re-attach, not a reconnect. **Fails if** the switch goes through `restart`
    /// (mutation: `session.restart.store(true)` in `SessionReattach`: `Reconnecting`, a second
    /// connection), or if the re-attach writes a state of its own.
    #[test]
    fn a_switch_reattaches_the_session_without_a_reconnect() {
        capture_logs();
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let name = "ondar-audio:test-reattach";
        let (tx, ev_rx) = spawn_engine(name, opener);
        play(&tx, &server.url, "st-reattach");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        out.default_changed("bt", false);
        let mut seen = Vec::new();
        let deadline = Instant::now() + GUARD;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(ev) = ev_rx.recv_timeout(left) else {
                panic!("no Playing after the switch: {seen:?}");
            };
            let playing = ev == EngineEvent::State(PlaybackState::Playing);
            seen.push(ev);
            if playing {
                break;
            }
        }
        assert_eq!(
            states_of(&seen),
            vec![PlaybackState::Buffering, PlaybackState::Playing],
            "{seen:?}"
        );
        assert!(
            !seen
                .iter()
                .any(|ev| matches!(ev, EngineEvent::Reconnect(_) | EngineEvent::Started { .. })),
            "{seen:?}"
        );
        assert_eq!(
            server.connections.load(Ordering::SeqCst),
            1,
            "the switch reconnected"
        );
        assert!(
            eventually(GUARD, || out.loud(1) > 0),
            "the new output never heard the session"
        );
        let replaced = thread_lines(name, "output replaced");
        assert_eq!(replaced.len(), 1, "{replaced:?}");
        assert!(replaced[0].contains("re-attaches"), "{replaced:?}");
        drop(tx);
    }

    /// Beta item 1, A4 (review R1, the attach arm's half): a Play inside the wait for a fresh
    /// device attaches on the stale slot and holds `Buffering`; `Playing` comes after the open.
    /// **What it pins:** with `fresh_wait` 2 s, Play of a second station during the wait shows,
    /// from its `Connecting`, exactly `Connecting`, `Buffering`, `Playing`, the last once the
    /// second open exists. **Fails if** the attach arm writes `Playing` while the owner is
    /// switching (mutation: `write_attached` writes `Playing` whatever the open generation:
    /// `Playing` with one open).
    #[test]
    fn a_play_inside_the_wait_holds_buffering_until_the_open() {
        let server = tone_server();
        let two = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine_configured("ondar-audio:test-play-in-wait", opener, |e| {
            e.fresh_wait = Duration::from_secs(2);
        });
        play(&tx, &server.url, "st-in-wait-one");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the first station never played"
        );
        out.default_changed(JACK, true);
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Buffering));
        play(&tx, &two.url, "st-in-wait-two");
        let mut states = Vec::new();
        let opens_at_playing = std::cell::Cell::new(None);
        let deadline = Instant::now() + GUARD;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(ev) = ev_rx.recv_timeout(left) else {
                panic!("no Playing for the second station: {states:?}");
            };
            if let EngineEvent::State(s) = ev {
                let playing = s == PlaybackState::Playing;
                if playing {
                    opens_at_playing.set(Some(out.opens.load(Ordering::SeqCst)));
                }
                states.push(s);
                if playing {
                    break;
                }
            }
        }
        assert_eq!(
            states,
            vec![
                PlaybackState::Connecting,
                PlaybackState::Buffering,
                PlaybackState::Playing
            ]
        );
        assert_eq!(
            opens_at_playing.get(),
            Some(2),
            "Playing was written on the stale slot, before the open"
        );
        assert!(
            eventually(GUARD, || out.loud(1) > 0),
            "nothing heard on the new output"
        );
        drop(tx);
    }

    /// Beta item 1, A4: the re-attach converts to the new output's format. **What it pins:** the
    /// first attach logs the first output's 44 100, the re-attach the second output's 48 000 (the
    /// `attached sample_rate=` lines on the decode thread). **Fails if** the re-attach reuses the
    /// old `OutputFormat` (mutation: keep `output` from the first attach).
    #[test]
    fn the_reattach_uses_the_new_outputs_format() {
        capture_logs();
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine("ondar-audio:test-reattach-format", opener);
        play(&tx, &server.url, "st-format");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        out.sample_rate.store(48_000, Ordering::SeqCst);
        out.default_changed("bt", false);
        // The second line itself is awaited (the guard is a hang guard), not a state read as its
        // proxy: `Playing` and the attach are two events (F6b, OCR finding 4).
        let lines = || thread_lines("ondar-decode:st-format", "attached");
        assert!(
            eventually(GUARD, || lines().len() >= 2),
            "no second attach: {:?}",
            lines()
        );
        let attached = lines();
        assert_eq!(attached.len(), 2, "{attached:?}");
        assert!(attached[0].contains("sample_rate=44100"), "{attached:?}");
        assert!(attached[1].contains("sample_rate=48000"), "{attached:?}");
        drop(tx);
    }

    /// Beta item 1, A4 (review R5 during a wait): no output device left while the owner waits
    /// cancels the open and ends the session in `Error { Device }`. **What it pins:** `NoDefault`
    /// during a 2 s wait → the Error with `NO_OUTPUT_MESSAGE`, and no second open. **Fails if**
    /// the wait runs on and opens a device that is gone.
    #[test]
    fn no_device_during_the_wait_cancels_the_open() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine_configured("ondar-audio:test-wait-nodev", opener, |e| {
            e.fresh_wait = Duration::from_secs(2);
        });
        play(&tx, &server.url, "st-wait-nodev");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        out.default_changed(JACK, true);
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Buffering));
        thread::sleep(Duration::from_millis(300));
        out.no_devices();
        let message = std::cell::RefCell::new(None);
        assert!(
            await_event(&ev_rx, GUARD, |ev| match ev {
                EngineEvent::State(PlaybackState::Error {
                    code: ErrorCode::Device,
                    message: m,
                }) => {
                    *message.borrow_mut() = Some(m.clone());
                    true
                }
                _ => false,
            }),
            "no Device error"
        );
        assert_eq!(
            message.borrow().as_deref(),
            Some(crate::output::owner::NO_OUTPUT_MESSAGE)
        );
        thread::sleep(Duration::from_secs(2));
        assert_eq!(
            out.opens.load(Ordering::SeqCst),
            1,
            "the cancelled open happened"
        );
        drop(tx);
    }

    /// Beta item 1, A4 (review R6): past `max_lag` the next switch reconnects live instead of
    /// re-attaching. **What it pins:** with the old output's drop taking 200 ms and `max_lag`
    /// 100 ms (since F6c the estimate is the time away alone, so the test gives it one: a 1 ms
    /// bound was passed by the discarded ring's 2 s, and with those gone a switch under a
    /// millisecond did not reach it), a switch shows `Reconnecting` once and the server a second
    /// connection; with the default, the re-attach test above shows one. **Fails if** the bound
    /// is not applied (no `Reconnecting`, one connection) or reconnects every time (the other
    /// test).
    #[test]
    fn past_the_lag_bound_a_switch_reconnects_live() {
        capture_logs();
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        // Read at each open: the first output's guard takes 200 ms to drop.
        *lock(&out.drop_delay) = Duration::from_millis(200);
        let name = "ondar-audio:test-lag-bound";
        let (tx, ev_rx) = spawn_engine_configured(name, opener, |e| {
            e.max_lag = Duration::from_millis(100);
        });
        play(&tx, &server.url, "st-lag");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        out.default_changed("bt", false);
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::State(PlaybackState::Reconnecting { .. })
            )),
            "the switch past the lag bound did not reconnect"
        );
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Playing)),
            "the reconnected session never played"
        );
        assert_eq!(server.connections.load(Ordering::SeqCst), 2);
        assert_eq!(out.opens.load(Ordering::SeqCst), 2);
        let replaced = thread_lines(name, "output replaced");
        assert_eq!(replaced.len(), 1, "{replaced:?}");
        assert!(replaced[0].contains("reconnecting live"), "{replaced:?}");
        drop(tx);
    }

    /// OCR a4-1 (2026-11-23): an open that lands before the session's first attach (a Play inside
    /// a fresh device's wait, whose ring fills slower than the wait) must not make that session
    /// re-attach a second time: the first attach already reads the new output. **What it pins:**
    /// with a 1 s wait and a server paced so the half ring takes ~1.8 s, the second station's
    /// decode thread logs exactly one `attached` and no `output replaced` line, read 3 s after
    /// its `Playing` (time enough for a wrongful re-attach to refill and show). **Fails if** the
    /// attach does not record the generation of the output it read (mutation: `attach` stores
    /// the previous generation: the loop sees the open output as another, drops the
    /// just-attached `Player`, and a second `attached` follows). Until F6b this was a flag the
    /// attach arm cleared before its read of the slot.
    #[test]
    fn an_open_before_the_first_attach_does_not_reattach_twice() {
        capture_logs();
        let slow = paced_server(vec![Answer {
            head: Vec::new(),
            body: Arc::new(tone_wav_response(44_100, 2, 440.0, 60.0)),
            bytes_per_sec: 100_000,
            after: After::Hold,
        }]);
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine_configured("ondar-audio:test-one-attach", opener, |e| {
            e.fresh_wait = Duration::from_secs(1);
        });
        play(&tx, &slow.url, "st-one-attach-one");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the first station never played"
        );
        out.default_changed(JACK, true);
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Buffering));
        play(&tx, &slow.url, "st-one-attach-two");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { station_id } if station_id == "st-one-attach-two"
            )),
            "the second station never played"
        );
        assert_eq!(
            out.opens.load(Ordering::SeqCst),
            2,
            "the open did not precede the attach"
        );
        thread::sleep(Duration::from_secs(3));
        let decode = "ondar-decode:st-one-attach-two";
        let attached = thread_lines(decode, "attached");
        assert_eq!(attached.len(), 1, "{attached:?}");
        let replaced = thread_lines(decode, "output replaced");
        assert!(replaced.is_empty(), "{replaced:?}");
        drop(tx);
    }

    /// OCR a4-2 and a4-3 (2026-11-23): the time the output was away counts for a switch only, and
    /// only for a session that had attached (since F6c the discarded ring is not added at all:
    /// `quick_switches_do_not_reach_the_lag_bound`). A release whose switch never
    /// completed (here: the new output fails twice, `Error { Device }`) used to leave
    /// `switch_began` set; the next session's open on a fresh device then read the whole gap
    /// (plus a ring it never had) as that session's lag, past `max_lag`, and reconnected a
    /// session that had just connected. **What it pins:** with `max_lag` 1 s, a Play inside a
    /// fresh device's window 1.5 s after the failed switch plays with no `Reconnecting`, on the
    /// second connection (not a third), and no `reconnecting live` line. **Fails if**
    /// `switch_began` outlives the release it timed (mutation: do not clear it in
    /// `start_session`), or if a ring's 2 s are added for an open that replaced nothing (2 s
    /// alone passes the 1 s bound).
    #[test]
    fn a_play_after_a_failed_switch_does_not_inherit_its_lag() {
        capture_logs();
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let name = "ondar-audio:test-stale-switch-clock";
        let (tx, ev_rx) = spawn_engine_configured(name, opener, |e| {
            e.fresh_wait = Duration::from_secs(1);
            e.retry_delay = Duration::from_millis(100);
            e.max_lag = Duration::from_secs(1);
        });
        play(&tx, &server.url, "st-stale-clock-one");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the first station never played"
        );
        out.fail_next_open(2);
        out.default_changed("bt", false);
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::State(PlaybackState::Error {
                    code: ErrorCode::Device,
                    ..
                })
            )),
            "the failed switch did not end in Error"
        );
        thread::sleep(Duration::from_millis(1500));
        out.default_changed(JACK, true);
        // The engine drains the watcher's channel after each command: a Stop (Error → Idle)
        // answered puts the change before the Play, so the Play lands inside the fresh window.
        tx.send(AudioCommand::Stop).expect("send");
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Idle)),
            "no Idle after Stop"
        );
        play(&tx, &server.url, "st-stale-clock-two");
        let mut seen = Vec::new();
        let deadline = Instant::now() + GUARD;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(ev) = ev_rx.recv_timeout(left) else {
                panic!("the second station never played: {seen:?}");
            };
            let playing = ev == EngineEvent::State(PlaybackState::Playing);
            seen.push(ev);
            if playing {
                break;
            }
        }
        assert!(
            !states_of(&seen)
                .iter()
                .any(|s| matches!(s, PlaybackState::Reconnecting { .. })),
            "{seen:?}"
        );
        assert_eq!(server.connections.load(Ordering::SeqCst), 2, "a reconnect");
        assert_eq!(
            out.opens.load(Ordering::SeqCst),
            4,
            "one open, two failed, one more"
        );
        let replaced = thread_lines(name, "output replaced");
        assert!(replaced.is_empty(), "{replaced:?}");
        drop(tx);
    }

    /// F6b (OCR finding 1): a Resume while the output is being switched shows `Buffering`, and
    /// `Playing` only once the new output is open and the session is on it. **What it pins:**
    /// with `fresh_wait` 3 s (room for a slow runner to land the Resume inside it), a session
    /// paused, the jack plugged in (the old output's guard
    /// seen dropped, so the engine has acted on the change), then Resume inside the wait: the
    /// next state is `Buffering`, the one after is `Playing`, and two opens exist at that
    /// `Playing`. **Fails if** `resume` writes `Playing` whatever the output (the unfixed
    /// engine: `Paused` → `Playing` with one open, on a released output, for the rest of the
    /// wait).
    #[test]
    fn a_resume_inside_the_wait_shows_buffering_until_the_open() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine_configured("ondar-audio:test-resume-in-wait", opener, |e| {
            e.fresh_wait = Duration::from_secs(3);
        });
        play(&tx, &server.url, "st-resume-in-wait");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        tx.send(AudioCommand::Pause).expect("send");
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Paused));
        out.default_changed(JACK, true);
        assert!(
            eventually(GUARD, || out.closed(0)),
            "the engine never released the old output"
        );
        tx.send(AudioCommand::Resume).expect("send");
        assert_eq!(
            next_state(&ev_rx),
            Some(PlaybackState::Buffering),
            "the resume wrote something else than Buffering during the switch"
        );
        assert_eq!(out.opens.load(Ordering::SeqCst), 1, "the wait was over");
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Playing));
        assert_eq!(
            out.opens.load(Ordering::SeqCst),
            2,
            "Playing before the new output was open"
        );
        assert!(
            eventually(GUARD, || out.loud(1) > 0),
            "nothing heard on the new output"
        );
        drop(tx);
    }

    /// F6b (OCR finding 2; F4's a4-1 was incomplete): a session whose first attach waited on an
    /// empty slot through a failed start and its retry attaches once. **What it pins:** on an
    /// engine that has opened nothing, with the first open failing and the retry 1 s later, the
    /// session's decode thread (connected and filled long before the retry, so it is waiting in
    /// `await_output`) logs exactly one `attached` and no `output replaced` line, read 2 s after
    /// its `Playing`; two opens. **Fails if** the open marks an unattached session for a
    /// re-attach (the unfixed engine: `SessionReattach` set the flag while the thread waited,
    /// after the attach arm had cleared it: the just-attached `Player` dropped, the ring
    /// discarded, a second fill and a second `attached`).
    #[test]
    fn a_session_that_waited_for_the_retry_attaches_once() {
        capture_logs();
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        out.fail_next_open(1);
        let (tx, ev_rx) = spawn_engine("ondar-audio:test-retry-one-attach", opener);
        play(&tx, &server.url, "st-retry-one-attach");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        assert_eq!(out.opens.load(Ordering::SeqCst), 2, "one failed, one more");
        thread::sleep(Duration::from_secs(2));
        let decode = "ondar-decode:st-retry-one-attach";
        let attached = thread_lines(decode, "attached");
        assert_eq!(attached.len(), 1, "{attached:?}");
        let replaced = thread_lines(decode, "output replaced");
        assert!(replaced.is_empty(), "{replaced:?}");
        drop(tx);
    }

    /// F6b (OCR finding 4), the tick itself: in the wake after an open, the old ring is full and
    /// long past its dwell, and the session is still attached to the output that was released.
    /// **What it pins:** an `Engine` with a session in `Buffering`, a full ring, output 2 open
    /// and the session attached to output 1: fifteen ticks (past `DWELL_TICKS`) leave
    /// `Buffering`; once the session is attached to output 2, the dwell's ticks give `Playing`.
    /// **Fails if** the tick resumes on the ring alone (the unfixed tick: `Playing` at the
    /// tenth tick, on a `Player` connected to a mixer nobody pulls; a stream that then stalls
    /// leaves `Playing` with no watchdog and, 5 s on, a reopen of a healthy output).
    #[test]
    fn a_tick_never_resumes_a_session_that_is_not_on_the_open_output() {
        let (ev_tx, _ev_rx) = mpsc::channel();
        let ctx = test_ctx(ev_tx);
        let (ring, _source) = ring::ring(
            std::num::NonZero::new(44_100).expect("rate"),
            std::num::NonZero::new(2).expect("channels"),
        );
        ring.stats
            .fill
            .store(ring.stats.capacity, Ordering::Relaxed);
        *lock(&ctx.ring) = Some(ring.stats.clone());
        ctx.set_state(PlaybackState::Buffering);
        ctx.attached.store(1, Ordering::Relaxed);
        ctx.shared.open_generation.store(2, Ordering::Relaxed);
        let mut engine = Engine::new(ctx.shared.clone(), "Ondar/test");
        engine.session = Some(ctx.clone());
        for _ in 0..15 {
            // The decode thread's progress, so the watchdog has nothing to say.
            ring.stats.pushed.fetch_add(1024, Ordering::Relaxed);
            engine.tick();
        }
        assert_eq!(
            ctx.shared.state(),
            PlaybackState::Buffering,
            "Playing before the re-attach"
        );
        ctx.attached.store(2, Ordering::Relaxed);
        for _ in 0..=DWELL_TICKS {
            ring.stats.pushed.fetch_add(1024, Ordering::Relaxed);
            engine.tick();
        }
        assert_eq!(ctx.shared.state(), PlaybackState::Playing);
    }

    /// F7 (the F6 review's finding 1, 2026-11-23): a Resume whose session re-attaches on the open
    /// output while the Resume is being handled ends in `Playing`, not `Buffering` for ever.
    /// **What it pins:** a session `Paused` with its `Player` dropped for a re-attach (output 2
    /// open, the session attached to nothing); `resume` runs, and the decode thread's attach on
    /// output 2 lands in the seam before the resume's state write: the state is `Playing`
    /// afterwards. **Fails if** the resume reads the session's output before it takes the lock
    /// its write takes (mutation: `on_open_output` evaluated in `resume`, before the seam; the unfixed
    /// `resume`: `Buffering` decided before the attach, written after it, on a session that
    /// plays and stays `Buffering`).
    #[test]
    fn a_resume_does_not_overwrite_the_attach_that_lands_before_its_write() {
        let (ev_tx, _ev_rx) = mpsc::channel();
        let ctx = test_ctx(ev_tx);
        ctx.shared.open_generation.store(2, Ordering::Relaxed);
        ctx.shared.paused.store(true, Ordering::Relaxed);
        ctx.shared.set_state(PlaybackState::Paused);
        // A session that re-attaches has its ring (merge B: a resume with none is `Connecting`).
        let (ring, _source) = ring::ring(
            std::num::NonZero::new(44_100).expect("rate"),
            std::num::NonZero::new(2).expect("channels"),
        );
        ring.stats
            .fill
            .store(ring.stats.capacity, Ordering::Relaxed);
        *lock(&ctx.ring) = Some(ring.stats.clone());
        let mut engine = Engine::new(ctx.shared.clone(), "Ondar/test");
        engine.session = Some(ctx.clone());
        let attach = ctx.clone();
        RESUME_BEFORE_WRITE.set(Some(Box::new(move || {
            // The decode thread's attach on output 2, as `SessionCtx::attach` does it once the
            // resume has cleared `paused`: the generation, then the write.
            attach.attached.store(2, Ordering::Relaxed);
            attach.shared.write_attached(attach.generation, 2);
        })));
        engine.resume();
        RESUME_BEFORE_WRITE.set(None);
        assert_eq!(
            ctx.shared.state(),
            PlaybackState::Playing,
            "the resume overwrote the attach's Playing"
        );
    }

    /// F7 (the F6 review's finding 4, 2026-11-23): a Pause that lands while the decode thread
    /// attaches is kept. **What it pins:** output 1 open, the session `Buffering` and not paused;
    /// the attach runs, and the engine's pause (its three steps: the flag, the `Player`, the
    /// state) begins in the seam between the attach's read of `paused` and its state write; once
    /// the pause has finished the state is `Paused` and the attached `Player` is paused. **Fails
    /// if** the attach's read and write are not one step under the `Player`'s lock (mutation:
    /// the write after the lock is released; the unfixed attach: the pause finished in the
    /// window, and the attach then wrote `Playing` over it with the `Player` paused).
    #[test]
    fn a_pause_that_lands_during_the_attach_is_kept() {
        let (ev_tx, _ev_rx) = mpsc::channel();
        let ctx = test_ctx(ev_tx);
        ctx.shared.open_generation.store(1, Ordering::Relaxed);
        ctx.shared.set_state(PlaybackState::Buffering);
        let out = bare_output(1);
        let player = Player::connect_new(&out.mixer);
        player.pause();
        let done = Arc::new(AtomicBool::new(false));
        let pauser = ctx.clone();
        let finished = done.clone();
        ATTACH_BEFORE_WRITE.set(Some(Box::new(move || {
            // `Engine::pause`'s body, on the engine's thread.
            let p = pauser.clone();
            let done = finished.clone();
            thread::spawn(move || {
                p.shared.paused.store(true, Ordering::Relaxed);
                p.with_player(Player::pause);
                p.shared.set_state(PlaybackState::Paused);
                done.store(true, Ordering::SeqCst);
            });
            // The pause has begun; if nothing holds it, it also finishes here.
            assert!(
                eventually(GUARD, || pauser.shared.paused.load(Ordering::Relaxed)),
                "the pause never began"
            );
            let _ = eventually(Duration::from_millis(300), || {
                finished.load(Ordering::SeqCst)
            });
        })));
        assert!(ctx.attach(player, &out), "the attach was refused");
        ATTACH_BEFORE_WRITE.set(None);
        assert!(
            eventually(GUARD, || done.load(Ordering::SeqCst)),
            "the pause never finished"
        );
        assert_eq!(
            ctx.shared.state(),
            PlaybackState::Paused,
            "the pause was lost"
        );
        let mut player_paused = None;
        ctx.with_player(|p| player_paused = Some(p.is_paused()));
        assert_eq!(player_paused, Some(true), "the Player plays under Paused");
    }

    /// F6b (OCR finding 4), through the engine: a switch once the ring is long past its dwell
    /// (2 s of playback; the tests above switch within a second of `Started`). **What it pins:**
    /// after the switch the states are `Buffering` then `Playing`, and at that `Playing` the
    /// decode thread has logged its second `attached`: the re-attach came first. **Fails if**
    /// `Playing` is written on the old ring in the wake after the open (the unfixed engine: one
    /// `attached` line at `Playing`, the second ~60 ms later, as in `f5/ondar-dev-f5.log`). The
    /// count is read right after the event, so on the unfixed code this is a race the early
    /// `Playing` wins by those ~60 ms; the tick test above is the deterministic pin.
    #[test]
    fn a_switch_after_the_dwell_shows_no_playing_before_the_reattach() {
        capture_logs();
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine("ondar-audio:test-switch-after-dwell", opener);
        play(&tx, &server.url, "st-after-dwell");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        thread::sleep(Duration::from_secs(2));
        out.default_changed("bt", false);
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Buffering));
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Playing));
        let attached = thread_lines("ondar-decode:st-after-dwell", "attached");
        assert_eq!(
            attached.len(),
            2,
            "Playing before the re-attach: {attached:?}"
        );
        drop(tx);
    }

    /// F6b (OCR finding 5): a default output that moved while the engine was opening is
    /// followed. The watcher runs only from an open, so until F6b nobody saw a change made
    /// during the open (or during a failed start and its retry), and the watcher's first poll
    /// then took the new default as its seed: the audio stayed on a device that was no longer
    /// the default. **What it pins:** with the scripted default moved to `bt` from inside the
    /// first open (no watcher event: none runs yet), the engine opens `test-out`, then `bt`, and
    /// the session is heard on `bt`. **Fails if** the watcher is not seeded with the
    /// UID the engine opened (mutation: `WatchState::default()` in the opener: one open, the
    /// session on `test-out` for good). The seed's rule is pinned in `output::watch_tests`.
    #[test]
    fn a_default_that_moved_during_the_open_is_followed() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let devices = out.devices.clone();
        *lock(&out.during_open) = Some(Box::new(move || {
            let mut d = lock(&devices);
            d.default = Some("bt".into());
            d.present.push("bt".into());
        }));
        let (tx, ev_rx) = spawn_engine("ondar-audio:test-moved-during-open", opener);
        play(&tx, &server.url, "st-moved");
        assert!(
            eventually(GUARD, || out.opened().len() >= 2),
            "the moved default was never opened: {:?}",
            out.opened()
        );
        assert_eq!(out.opened(), vec![TEST_OUT.to_string(), "bt".to_string()]);
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        assert!(
            eventually(GUARD, || out.loud(1) > 0),
            "the session was not heard on the new default"
        );
        drop(tx);
    }

    /// F6b (OCR finding 3), the engine's half: "an open is coming" stays up until that open's
    /// output is in the slot, so `await_output`'s second read of the slot, made once the flag
    /// reads down, cannot come before the fill. **What it pins:** with the test holding the
    /// slot's lock while the engine opens (the open counted, so the engine is at the publish),
    /// `output_pending` still reads up and no output reads as open; once the lock is released
    /// the slot holds generation 1, that generation is open, and the flag goes down. **Fails
    /// if** the flag is lowered with the owner's state, before the actions (the unfixed `feed`:
    /// down while the slot is still empty, the window in which a waiting decode thread returns
    /// `None`), or if the generation is published before the slot's lock is taken.
    #[test]
    fn an_open_is_coming_until_its_output_is_in_the_slot() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (parts_tx, parts_rx) = mpsc::channel();
        let (tx, _ev_rx) = spawn_engine_configured("ondar-audio:test-publish-order", opener, {
            move |e| {
                let _ = parts_tx.send((e.shared.clone(), e.output_slot.clone()));
            }
        });
        let (shared, slot) = parts_rx.recv_timeout(GUARD).expect("the engine's parts");
        let held = lock(&slot);
        play(&tx, &server.url, "st-publish-order");
        assert!(
            eventually(GUARD, || out.opens.load(Ordering::SeqCst) == 1),
            "the engine never opened"
        );
        // Time for the engine to go from the open to the publish, where it waits for the lock.
        thread::sleep(Duration::from_millis(200));
        assert!(held.is_none(), "the slot was filled under the test's lock");
        assert!(
            shared.output_pending.load(Ordering::Relaxed),
            "no open reads as coming while the slot is still empty"
        );
        assert_eq!(
            shared.open_generation.load(Ordering::Relaxed),
            0,
            "the generation was published before the slot"
        );
        drop(held);
        assert!(
            eventually(GUARD, || !shared.output_pending.load(Ordering::Relaxed)),
            "the flag never went down"
        );
        assert_eq!(lock(&slot).as_ref().map(|o| o.generation), Some(1));
        assert_eq!(shared.open_generation.load(Ordering::Relaxed), 1);
        drop(tx);
    }

    /// A bare mixer as a published output of `generation`, for the slot tests.
    fn bare_output(generation: u64) -> Published {
        let (mixer, _pull) = rodio::mixer::mixer(
            std::num::NonZero::new(2).expect("channels"),
            std::num::NonZero::new(44_100).expect("rate"),
        );
        Published {
            mixer,
            format: OutputFormat {
                channels: std::num::NonZero::new(2).expect("channels"),
                sample_rate: std::num::NonZero::new(44_100).expect("rate"),
            },
            generation,
        }
    }

    /// OCR f2-1 (2026-11-23): the attach's wait for the slot ends when no open is coming, not
    /// when the owner is `Open`. "Not `Open`" holds for `Closed` too, and merge B's loss pause is
    /// `Closed` with a live paused session: on that the decode thread would spin at 20 ms for the
    /// whole pause. **What it pins:** with the slot empty, no output open (`open_generation` 0)
    /// and no open pending, `await_output` returns `None` within the guard; with an open pending
    /// it waits, and returns the output once the slot is filled. **Fails if** the wait reads "no
    /// output is open" (mutation: wait while `open_generation` is 0: the first call never
    /// returns; the guard trips).
    #[test]
    fn the_slot_wait_ends_when_no_open_is_pending() {
        let (ev_tx, _ev_rx) = mpsc::channel();
        let ctx = test_ctx(ev_tx);
        ctx.shared.open_generation.store(0, Ordering::Relaxed);
        ctx.shared.output_pending.store(false, Ordering::Relaxed);
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = ctx.clone();
        thread::spawn(move || {
            let _ = done_tx.send(waiter.await_output().is_none());
        });
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(2)),
            Ok(true),
            "await_output did not return with no open pending"
        );

        ctx.shared.output_pending.store(true, Ordering::Relaxed);
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = ctx.clone();
        thread::spawn(move || {
            let _ = done_tx.send(waiter.await_output().is_some());
        });
        assert!(
            done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "await_output returned while an open was pending"
        );
        *lock(&ctx.output) = Some(bare_output(1));
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(2)),
            Ok(true),
            "await_output did not return the filled slot"
        );
    }

    /// F6b (OCR finding 3): an open that lands between `await_output`'s read of the slot and its
    /// read of `output_pending` is not lost. **What it pins:** with the slot empty and an open
    /// pending, a hook run in that window (the thread-local seam in `await_output`) fills the
    /// slot and lowers the flag, in the engine's order; `await_output` returns that output.
    /// **Fails if** the slot is not read again once the flag reads down (the unfixed wait:
    /// `None`, the decode thread returns, and the engine keeps a session in `Buffering` with no
    /// ring until Stop).
    #[test]
    fn an_open_between_the_slot_read_and_the_flag_read_is_not_lost() {
        let (ev_tx, _ev_rx) = mpsc::channel();
        let ctx = test_ctx(ev_tx);
        ctx.shared.output_pending.store(true, Ordering::Relaxed);
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = ctx.clone();
        thread::spawn(move || {
            let engine = waiter.clone();
            BETWEEN_SLOT_AND_PENDING.set(Some(Box::new(move || {
                *lock(&engine.output) = Some(bare_output(7));
                engine.shared.output_pending.store(false, Ordering::Relaxed);
            })));
            let _ = done_tx.send(waiter.await_output().map(|o| o.generation));
        });
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(2)),
            Ok(Some(7)),
            "the open that landed between the two reads was lost"
        );
    }

    /// D5 (2026-11-23): the debug override of the fresh-device wait takes whole milliseconds and
    /// nothing else. **Fails if** `0` is not a zero wait, if `3000` is not 3 s, or if garbage or an
    /// unset variable is anything but `None` (the constant then stands).
    #[cfg(debug_assertions)]
    #[test]
    fn the_fresh_wait_override_parses_whole_milliseconds() {
        assert_eq!(parse_fresh_wait_ms(Some("0")), Some(Duration::ZERO));
        assert_eq!(
            parse_fresh_wait_ms(Some(" 3000 ")),
            Some(Duration::from_secs(3))
        );
        assert_eq!(parse_fresh_wait_ms(Some("3 s")), None);
        assert_eq!(parse_fresh_wait_ms(Some("")), None);
        assert_eq!(parse_fresh_wait_ms(None), None);
    }

    /// Beta item 1, A5 (plan §6): a failed start is retried once, after `retry_delay`, with the
    /// old unit gone. **What it pins:** a switch whose first open fails plays after the retry
    /// (three opens, `Playing`, the new output heard), with no `Error`. **Fails if** the first
    /// failure is final (mutation: `Fail` in the `!retry` arm: an `Error` and two opens) or the
    /// retry is not delayed (the third open inside `retry_delay`).
    #[test]
    fn a_failed_start_is_retried_once() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine_configured("ondar-audio:test-retry-once", opener, |e| {
            e.retry_delay = Duration::from_millis(500);
        });
        play(&tx, &server.url, "st-retry-once");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        out.fail_next_open(1);
        let changed_at = Instant::now();
        out.default_changed("bt", false);
        assert!(
            eventually(GUARD, || out.opens.load(Ordering::SeqCst) == 3),
            "no retry after the failed start"
        );
        assert!(
            changed_at.elapsed() >= Duration::from_millis(500),
            "the retry came before retry_delay"
        );
        assert_eq!(
            next_state(&ev_rx),
            Some(PlaybackState::Buffering),
            "the switch did not show Buffering"
        );
        assert_eq!(
            next_state(&ev_rx),
            Some(PlaybackState::Playing),
            "the retried open did not end in Playing"
        );
        assert!(
            eventually(GUARD, || out.loud(1) > 0),
            "nothing heard after the retry"
        );
        drop(tx);
    }

    /// Beta item 1, A5 (plan §6, the review's text): a second failure ends the session in
    /// `Error { code: Device }` naming the device, never `Playing`, and a Play afterwards opens
    /// again. **What it pins:** two failed opens → the Error with "No sound on bt: the output did
    /// not start. Reconnect it or pick another output, then press Play.", the slot empty (a Play
    /// then makes a fourth open and plays). **Fails if** the retry is unbounded (a third open on
    /// `bt` before the Error), if the message does not name the device, or if the state after the
    /// failures is `Playing`.
    #[test]
    fn two_failed_starts_end_in_a_device_error_naming_the_device() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine_configured("ondar-audio:test-retry-fail", opener, |e| {
            e.retry_delay = Duration::from_millis(100);
        });
        play(&tx, &server.url, "st-retry-fail");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        out.fail_next_open(2);
        out.default_changed("bt", false);
        let message = std::cell::RefCell::new(None);
        assert!(
            await_event(&ev_rx, GUARD, |ev| match ev {
                EngineEvent::State(PlaybackState::Playing) => {
                    panic!("Playing after the failed starts")
                }
                EngineEvent::State(PlaybackState::Error {
                    code: ErrorCode::Device,
                    message: m,
                }) => {
                    *message.borrow_mut() = Some(m.clone());
                    true
                }
                _ => false,
            }),
            "no Device error after two failed starts"
        );
        assert_eq!(
            message.borrow().as_deref(),
            Some(
                "No sound on bt: the output did not start. Reconnect it or pick another output, then press Play."
            )
        );
        assert_eq!(
            out.opens.load(Ordering::SeqCst),
            3,
            "the retry was not bounded"
        );
        play(&tx, &server.url, "st-retry-fail-two");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { station_id } if station_id == "st-retry-fail-two"
            )),
            "a Play after the error did not play"
        );
        assert_eq!(out.opens.load(Ordering::SeqCst), 4);
        drop(tx);
    }

    /// R2 (the 0.1.2 review of commits 1-5): a stall reopen lands on an output that never pulls
    /// either (the halt holds for every open), and the user then plays another station. Until
    /// this fix the latch was cleared only by a pull, so every later station on that output
    /// stalled with no reopen until a relaunch: the engine answered but was silent, F1's symptom.
    /// **What it pins:** a user's `play` starts a new stall episode, so its stall reopens again
    /// (a third open); within one episode the latch still holds (no third open before the
    /// `play`). **Fails if** `play` leaves the latch set: on `eecc815` with this test
    /// (`_handover/v012/plants/r2-test-on-eecc815.patch`), still two opens.
    #[test]
    fn a_new_station_starts_a_new_stall_episode() {
        capture_logs();
        let server = tone_server();
        let halted = Arc::new(AtomicBool::new(false));
        let opener = TestOpener::new(halted.clone());
        let out = opener.handles();
        let name = "ondar-audio:test-r2-episode";
        let (tx, ev_rx) = spawn_engine_with(name, opener, TEST_OUTPUT_STALL_TICKS);
        play(&tx, &server.url, "st-r2-one");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the first station never played"
        );
        halted.store(true, Ordering::SeqCst);
        assert!(
            eventually(GUARD, || out.opens.load(Ordering::SeqCst) == 2),
            "the first stall did not reopen the output"
        );
        assert!(
            eventually(GUARD, || thread_lines(name, "output stalled").len() >= 2),
            "the restarted session on the dead output did not warn"
        );
        assert_eq!(
            out.opens.load(Ordering::SeqCst),
            2,
            "the latch held within the episode"
        );
        play(&tx, &server.url, "st-r2-two");
        assert!(
            eventually(GUARD, || out.opens.load(Ordering::SeqCst) == 3),
            "the new station's stall was not reopened: the latch outlived the episode"
        );
        drop(tx);
    }

    /// R1 (the 0.1.2 review of commits 1-5), as merge B leaves it: a loss while a session is still
    /// before its first attach (`Buffering`, its ring filling at the stream's real pace), then a
    /// Resume with an open that takes 1.5 s. **What it pins:** the loss is `Paused`, and stays so
    /// while the ring fills and the decode thread attaches (its `attached` line awaited); the
    /// Resume plays, heard on the second output, with the session's one `Started`. **Fails if** the
    /// refill lifts the pause, or if the loss leaves the decode thread an empty slot with no open
    /// coming (mutation: the slot emptied at the pause: the thread ends, and the Resume buffers for
    /// ever; on `eecc815` the same emptied slot stopped the session mid-reopen).
    #[test]
    fn a_loss_during_the_first_buffering_stays_paused_and_resumes() {
        capture_logs();
        let server = paced_server(vec![Answer {
            head: Vec::new(),
            body: Arc::new(tone_wav_response(44_100, 2, 440.0, 60.0)),
            bytes_per_sec: 44_100 * 4,
            after: After::Hold,
        }]);
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine("ondar-audio:test-r1-slot", opener);
        play(&tx, &server.url, "st-r1-slot");
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Buffering)),
            "the session never reached Buffering"
        );
        *lock(&out.delay) = Duration::from_millis(1500);
        out.fire_loss();
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Paused));
        assert!(
            eventually(GUARD, || !thread_lines(
                "ondar-decode:st-r1-slot",
                "attached"
            )
            .is_empty()),
            "the decode thread ended: its attach read an empty output slot"
        );
        tx.send(AudioCommand::Resume).expect("send");
        assert_eq!(
            next_state(&ev_rx),
            Some(PlaybackState::Buffering),
            "the refill lifted the pause"
        );
        let started = events_through_playing(&tx, &ev_rx)
            .iter()
            .filter(|ev| matches!(ev, EngineEvent::Started { .. }))
            .count();
        assert_eq!(started, 1);
        tx.send(AudioCommand::Resume).expect("send");
        assert!(
            eventually(GUARD, || out.loud(1) > 0),
            "the session's audio never reached the new output"
        );
        drop(tx);
    }

    /// 7d after 0.1.2 (decision 5): the output stops pulling with no loss reported (a stream
    /// paused by something cpal does silently). **What it pins:** the stall WARN also reopens the
    /// output, once; the restarted session on the new output, still dead (the halt holds for
    /// every open), warns again but is **not** reopened again, so a dead system cannot loop; and
    /// the output pulling again ends the episode. Since beta item 1 (A6) the backstop reopen goes
    /// through the owner (`Reopen`): the same UID, opened only after the old guard's 300 ms drop
    /// (`prev_closed_at_open`), the session re-attached (`Buffering` then `Playing`, no
    /// `Reconnecting`). **Fails if** the stall never reopens (commit 4's tree: one open, recorded
    /// in the commit), if the latch resets with the session's ring (a reopen on every WARN: a
    /// third open), or if the reopen is made before the drop (mutation: `Action::Open` beside
    /// `Release` in the `Open` + `Reopen` cell: the second open sees the first guard alive).
    #[test]
    fn a_stalled_output_is_reopened_once_per_episode() {
        capture_logs();
        let server = tone_server();
        let halted = Arc::new(AtomicBool::new(false));
        let opener = TestOpener::new(halted.clone());
        let out = opener.handles();
        *lock(&out.drop_delay) = Duration::from_millis(300);
        let name = "ondar-audio:test-7d-reopen";
        let (tx, ev_rx) = spawn_engine_with(name, opener, TEST_OUTPUT_STALL_TICKS);
        play(&tx, &server.url, "st-7d-reopen");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        halted.store(true, Ordering::SeqCst);
        assert!(
            eventually(GUARD, || out.opens.load(Ordering::SeqCst) == 2),
            "the stall did not reopen the output"
        );
        assert_eq!(
            out.prev_closed_at_open(1),
            Some(true),
            "the stall reopened before the old unit was dropped"
        );
        assert_eq!(
            out.opened(),
            vec![TEST_OUT.to_string(), TEST_OUT.to_string()]
        );
        assert_eq!(
            next_state(&ev_rx),
            Some(PlaybackState::Buffering),
            "the reopen did not show Buffering"
        );
        assert_eq!(
            next_state(&ev_rx),
            Some(PlaybackState::Playing),
            "the re-attached session never played"
        );
        assert!(
            eventually(GUARD, || thread_lines(name, "output stalled").len() >= 2),
            "the dead new output did not warn"
        );
        thread::sleep(TICK_INTERVAL * TEST_OUTPUT_STALL_TICKS * 3);
        assert_eq!(
            out.opens.load(Ordering::SeqCst),
            2,
            "a second stall in one episode reopened again"
        );
        halted.store(false, Ordering::SeqCst);
        assert!(
            eventually(GUARD, || out.loud(1) > 0),
            "the output never pulled again"
        );
        drop(tx);
    }

    /// The shortened [`OUTPUT_IDLE_CLOSE`] the close tests run with.
    const TEST_IDLE_CLOSE: Duration = Duration::from_secs(1);

    /// M5e1 commit 1 (Part 0: an idle 0.1.2 held `coreaudiod`'s `PreventUserIdleSystemSleep`
    /// from its first play until quit). **What it pins:** after Stop, with no session, the engine
    /// closes its output once the limit passes (the open's guard dropped, awaited); the close sends
    /// no event of its own (the first event after `Idle` is the next play's `Connecting`, the
    /// review's Q6); and the next play opens the output again and is heard on it. **Fails if** the
    /// output is never closed (the hang guard fires: on `e2c1813` with this test), if the close
    /// writes a state (mutation: a `set_state(Error { code: Device, .. })` in the close; a repeat
    /// `Idle` would be dropped by `write_state` and is no test), or if the next play does not
    /// reopen (one open).
    #[test]
    fn an_idle_engine_closes_its_output_and_the_next_play_reopens_it() {
        capture_logs();
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let name = "ondar-audio:test-idle-close";
        let (tx, ev_rx) = spawn_engine_configured(name, opener, |e| {
            e.output_idle_close = TEST_IDLE_CLOSE;
        });
        play(&tx, &server.url, "st-idle-one");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        tx.send(AudioCommand::Stop).expect("send");
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Idle)),
            "no Idle after Stop"
        );
        assert!(
            eventually(GUARD, || out.closed(0)),
            "the output was never closed with no session"
        );
        play(&tx, &server.url, "st-idle-two");
        assert_eq!(
            ev_rx.recv_timeout(GUARD).ok(),
            Some(EngineEvent::State(PlaybackState::Connecting)),
            "the close sent an event of its own"
        );
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { station_id } if station_id == "st-idle-two"
            )),
            "the next play never played"
        );
        assert_eq!(
            out.opens.load(Ordering::SeqCst),
            2,
            "the next play reopened"
        );
        assert!(
            eventually(GUARD, || out.loud(1) > 0),
            "the next play was not heard on the reopened output"
        );
        assert_eq!(thread_lines(name, "output closed").len(), 1);
        drop(tx);
    }

    /// M5e1 commit 1: a play inside the close's window finds the output still open. **What it
    /// pins:** Stop, then a play at once, at the production limit: one open for both sessions.
    /// **Fails if** the output closes at Stop rather than after the limit (mutation: a limit of
    /// `Duration::ZERO`, two opens).
    #[test]
    fn a_play_inside_the_idle_window_keeps_the_output() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine("ondar-audio:test-idle-window", opener);
        play(&tx, &server.url, "st-window-one");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        tx.send(AudioCommand::Stop).expect("send");
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Idle)),
            "no Idle after Stop"
        );
        play(&tx, &server.url, "st-window-two");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { station_id } if station_id == "st-window-two"
            )),
            "the second play never played"
        );
        assert_eq!(out.opens.load(Ordering::SeqCst), 1, "the output was kept");
        assert!(!out.closed(0), "the output was closed inside the window");
        drop(tx);
    }

    /// Play `server` on a fresh engine with the shortened close, pause it once it plays, and await
    /// the paused close (the first open's guard dropped). Returns the engine's channels and the
    /// output's handles; every event up to the `Paused` has been read.
    fn play_pause_and_close(
        name: &str,
        server: &Paced,
        station_id: &str,
    ) -> (
        mpsc::Sender<AudioCommand>,
        Receiver<EngineEvent>,
        TestOutput,
    ) {
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine_configured(name, opener, |e| {
            e.output_idle_close = TEST_IDLE_CLOSE;
        });
        play(&tx, &server.url, station_id);
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        tx.send(AudioCommand::Pause).expect("send");
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Paused)),
            "no Paused after Pause"
        );
        assert!(
            eventually(GUARD, || out.closed(0)),
            "the output was never closed while paused"
        );
        (tx, ev_rx, out)
    }

    /// The events up to and including the first `State(Playing)`, in order, and everything the
    /// engine sent right behind it, read up to a sentinel; the hang guard is `GUARD`. A `Started`
    /// is sent under the session lock right after its `Playing` (`Shared::write_state`), so a
    /// reader woken by `Playing` can run between the two sends: `try_iter()` there misses the
    /// `Started` (M5e1 `/code-review` finding 3; shown with a 5 ms sleep between the sends, where
    /// the two-`Started` mutation passed 6 of 6). The sentinel is a `Pause`: the engine thread's
    /// `Paused` write takes the same lock, so it lands after any `Started` of the `Playing`. The
    /// sentinel's own `Paused` is not returned; the engine is left `Paused`, and a caller that needs
    /// playback sends `Resume`.
    fn events_through_playing(
        tx: &mpsc::Sender<AudioCommand>,
        rx: &Receiver<EngineEvent>,
    ) -> Vec<EngineEvent> {
        let deadline = Instant::now() + GUARD;
        let mut seen = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(ev) = rx.recv_timeout(left) else {
                panic!("no Playing within the guard: {seen:?}");
            };
            let playing = ev == EngineEvent::State(PlaybackState::Playing);
            seen.push(ev);
            if playing {
                break;
            }
        }
        tx.send(AudioCommand::Pause).expect("send the sentinel");
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(ev) = rx.recv_timeout(left) else {
                panic!("no Paused sentinel within the guard: {seen:?}");
            };
            if ev == EngineEvent::State(PlaybackState::Paused) {
                break;
            }
            seen.push(ev);
        }
        seen
    }

    fn states_of(events: &[EngineEvent]) -> Vec<PlaybackState> {
        events
            .iter()
            .filter_map(|ev| match ev {
                EngineEvent::State(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    /// M5e1 commit 2 (A2): a long pause ends the session, so the output can close (Part 0's (d):
    /// 0.1.2 held the sleep assertion across a Pause), and Resume replays the station live.
    /// **What it pins:** after the limit in `Paused`, the open's guard is dropped (awaited); the
    /// close sends no event (the first event after `Paused` is the resume's `Connecting`, Q6);
    /// the resume is a fresh session, `Connecting`, `Buffering`, `Playing` with no `Reconnecting`,
    /// on a second open and a second request. **Fails if** a paused session keeps the output (the
    /// hang guard: on commit 1's code with this test), if the close writes a state, or if the
    /// resume goes through the reconnect path or does not reconnect at all.
    #[test]
    fn a_paused_session_closes_and_resume_replays_it_live() {
        let server = tone_server();
        let (tx, ev_rx, out) =
            play_pause_and_close("ondar-audio:test-pause-close", &server, "st-pause-close");
        tx.send(AudioCommand::Resume).expect("send");
        let seen = events_through_playing(&tx, &ev_rx);
        assert_eq!(
            seen.first(),
            Some(&EngineEvent::State(PlaybackState::Connecting)),
            "the close sent an event of its own: {seen:?}"
        );
        assert_eq!(
            states_of(&seen),
            vec![
                PlaybackState::Connecting,
                PlaybackState::Buffering,
                PlaybackState::Playing
            ]
        );
        assert_eq!(out.opens.load(Ordering::SeqCst), 2, "the resume reopened");
        assert_eq!(
            server.connections.load(Ordering::SeqCst),
            2,
            "the resume reconnected"
        );
        // The sentinel left the replay paused; resume it, then listen on the reopened output.
        tx.send(AudioCommand::Resume).expect("send");
        assert!(
            eventually(GUARD, || out.loud(1) > 0),
            "the resume was not heard on the reopened output"
        );
        drop(tx);
    }

    /// M5e1 commit 2, audio.md 7 ("never on a resume"): the replay after a paused close is a
    /// resume, so it sends no second `Started` (a second radio-browser click and a recents
    /// reorder for one listening). **What it pins:** one `Started` across play, pause, close,
    /// resume and the replay's `Playing`. **Fails if** the replay begins its session with
    /// `started` down (mutation: `begin_session(…, false)` for the replay, two).
    #[test]
    fn a_resumed_replay_sends_no_second_started() {
        let server = tone_server();
        let (tx, ev_rx, _out) = play_pause_and_close(
            "ondar-audio:test-pause-started",
            &server,
            "st-pause-started",
        );
        tx.send(AudioCommand::Resume).expect("send");
        let seen = events_through_playing(&tx, &ev_rx);
        let started: Vec<_> = seen
            .iter()
            .filter(|ev| matches!(ev, EngineEvent::Started { .. }))
            .collect();
        assert!(started.is_empty(), "the replay sent Started: {seen:?}");
        drop(tx);
    }

    /// M5e1 commit 2: Stop after a paused close forgets the parked station. **What it pins:**
    /// pause, close, Stop (`Idle`), then Resume, then Stop again as a sentinel, then a play of a
    /// second server: the states from there are exactly the play's `Connecting`, `Buffering`,
    /// `Playing`, and the first server saw one request. **Fails if** `stop` leaves the parked
    /// play (mutation: no `parked = None` in `stop`): the Resume replays it, and its `Connecting`
    /// and the sentinel's `Idle` come first.
    #[test]
    fn stop_after_a_paused_close_forgets_the_station() {
        let first = tone_server();
        let second = tone_server();
        let (tx, ev_rx, _out) =
            play_pause_and_close("ondar-audio:test-pause-stop", &first, "st-pause-stop");
        tx.send(AudioCommand::Stop).expect("send");
        assert!(
            await_event(&ev_rx, GUARD, |ev| *ev
                == EngineEvent::State(PlaybackState::Idle)),
            "no Idle after Stop"
        );
        tx.send(AudioCommand::Resume).expect("send");
        tx.send(AudioCommand::Stop).expect("send");
        play(&tx, &second.url, "st-pause-stop-two");
        let seen = events_through_playing(&tx, &ev_rx);
        assert_eq!(
            states_of(&seen),
            vec![
                PlaybackState::Connecting,
                PlaybackState::Buffering,
                PlaybackState::Playing
            ],
            "{seen:?}"
        );
        assert_eq!(first.connections.load(Ordering::SeqCst), 1);
        drop(tx);
    }

    /// Merge B, B1 (finding 5, D2): a Pause in `Connecting` holds through everything the decode
    /// thread does next. **What it pins:** play, then Pause at once, on a server whose first
    /// stream ends after 1.5 s: the state goes to `Paused`, and nothing more is sent through
    /// the first attach, the stream's end, the reconnect and the second attach (both read off the
    /// decode thread's `attached` lines); then Resume's first state is `Playing`, with the
    /// session's one `Started` behind it. **Fails if** a session's `Buffering`, `Playing` or
    /// `Reconnecting` lands while the user has paused (mutation: no hold in `write_with`; the
    /// unfixed engine: `Buffering` after `Paused`).
    #[test]
    fn a_pause_while_connecting_holds_through_the_attach_and_a_reconnect() {
        capture_logs();
        let server = paced_server(vec![
            Answer {
                head: Vec::new(),
                body: Arc::new(wav_response(1.5)),
                bytes_per_sec: 0,
                after: After::Close,
            },
            Answer {
                head: Vec::new(),
                body: Arc::new(tone_wav_response(44_100, 2, 440.0, 60.0)),
                bytes_per_sec: 0,
                after: After::Hold,
            },
        ]);
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let (tx, ev_rx) = spawn_engine("ondar-audio:test-b1-hold", opener);
        play(&tx, &server.url, "st-b1-hold");
        tx.send(AudioCommand::Pause).expect("send");
        // The harness starts in `Connecting`, so the play's own write of it sends no event.
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Paused));
        assert!(
            eventually(GUARD, || thread_lines(
                "ondar-decode:st-b1-hold",
                "attached"
            )
            .len()
                == 2),
            "the paused session never attached again after its reconnect"
        );
        tx.send(AudioCommand::Resume).expect("send");
        let seen = events_through_playing(&tx, &ev_rx);
        assert_eq!(states_of(&seen), vec![PlaybackState::Playing], "{seen:?}");
        let started = seen
            .iter()
            .filter(|ev| matches!(ev, EngineEvent::Started { .. }))
            .count();
        assert_eq!(started, 1, "{seen:?}");
        drop(tx);
    }

    /// Merge B, B1 (finding 2): the parked play carries whether its session has sent `Started`.
    /// **What it pins:** a session paused in `Connecting`, so never heard, is ended by the paused
    /// close; its resume's replay sends the one `Started`; paused, closed and resumed again, it
    /// sends none. **Fails if** the replay always begins with `started` up (the unfixed engine:
    /// a station that is then heard sends no click and no recent) or always down (mutation:
    /// `false` at the replay: a second `Started` on the second resume).
    #[test]
    fn a_session_paused_before_it_played_sends_its_started_after_the_paused_close() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let out = opener.handles();
        let (tx, ev_rx) = spawn_engine_configured("ondar-audio:test-b1-started", opener, |e| {
            e.output_idle_close = TEST_IDLE_CLOSE;
        });
        play(&tx, &server.url, "st-b1-started");
        tx.send(AudioCommand::Pause).expect("send");
        for (closes, expected) in [(0, 1), (1, 0)] {
            assert!(
                eventually(GUARD, || out.closed(closes)),
                "the paused close {closes} never came"
            );
            tx.send(AudioCommand::Resume).expect("send");
            // Leaves the session paused (its sentinel), which is the next round's pause.
            let seen = events_through_playing(&tx, &ev_rx);
            let started = seen
                .iter()
                .filter(|ev| matches!(ev, EngineEvent::Started { .. }))
                .count();
            assert_eq!(started, expected, "after close {closes}: {seen:?}");
        }
        drop(tx);
    }

    /// Merge B, B1 (§5's Resume column; the F6 review's finding 3): what a Resume shows is what
    /// the session has. **What it pins:** resumed with no ring (connecting, or between a stream's
    /// end and its reconnect) the state is `Connecting`; with a ring and no attach on the open
    /// output, `Buffering`; attached to it, `Playing` with anything in the ring and `Buffering`
    /// with an empty one (the 0.1.7 review's finding 1). **Fails if** the ring is not asked
    /// (mutation: drop the ring's arm in `write_resumed`: a session between streams, still
    /// attached to the open output by its last `Player`, reads `Playing` in silence).
    #[test]
    fn a_resume_shows_what_the_session_has() {
        let (ring, _source) = ring::ring(
            std::num::NonZero::new(44_100).expect("rate"),
            std::num::NonZero::new(2).expect("channels"),
        );
        let full = ring.stats.capacity;
        for (has_ring, fill, attached, expected) in [
            (false, full, 0, PlaybackState::Connecting),
            (false, full, 2, PlaybackState::Connecting),
            (true, full, 0, PlaybackState::Buffering),
            (true, full, 1, PlaybackState::Buffering),
            (true, full, 2, PlaybackState::Playing),
            (true, 0, 2, PlaybackState::Buffering),
            (true, 1024, 2, PlaybackState::Playing),
        ] {
            ring.stats.fill.store(fill, Ordering::Relaxed);
            let (ev_tx, _ev_rx) = mpsc::channel();
            let ctx = test_ctx(ev_tx);
            ctx.shared.open_generation.store(2, Ordering::Relaxed);
            ctx.shared.paused.store(true, Ordering::Relaxed);
            ctx.shared.set_state(PlaybackState::Paused);
            *lock(&ctx.ring) = has_ring.then(|| ring.stats.clone());
            ctx.attached.store(attached, Ordering::Relaxed);
            let mut engine = Engine::new(ctx.shared.clone(), "Ondar/test");
            engine.owner = OutputState::Open {
                uid: TEST_OUT.into(),
            };
            engine.session = Some(ctx.clone());
            engine.resume();
            assert_eq!(
                ctx.shared.state(),
                expected,
                "ring {has_ring}, fill {fill}, attached to {attached}"
            );
        }
    }

    /// The 0.1.7 review's finding 1: a Pause and a Resume inside a stall. **What it pins:** a
    /// station that plays 3 s and goes silent: the ring runs dry, `Buffering`; Pause, `Paused`;
    /// Resume, `Buffering` again, from where the refill or the watchdog takes it. **Fails if** the
    /// resume writes `Playing` on the attach alone: the dry ring was counted as an underrun
    /// before the pause and is not counted twice, so nothing corrects it, and Ondar says
    /// `Playing` in silence.
    #[test]
    fn a_resume_inside_a_stall_stays_buffering() {
        // The second connection is `stream-download`'s own retry after 5 s of silence: answered
        // with more tone, a runner that plays the first 3 s slower than that never runs dry.
        let server = paced_server(vec![
            Answer {
                head: Vec::new(),
                body: Arc::new({
                    let mut body = tone_wav_response(44_100, 2, 440.0, 60.0);
                    body.truncate(44_100 * 4 * 3);
                    body
                }),
                bytes_per_sec: 0,
                after: After::Hold,
            },
            mute(),
        ]);
        let (tx, ev_rx, _out) =
            playing_engine("ondar-audio:test-stall-resume", &server, "st-stall", |_| {});
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Buffering));
        tx.send(AudioCommand::Pause).expect("send");
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Paused));
        tx.send(AudioCommand::Resume).expect("send");
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Buffering));
        drop(tx);
    }

    /// The 0.1.7 review's finding 3: after a loss, a Resume opens an output whatever the decode
    /// thread writes while the Resume is being handled. **What it pins:** a paused session with
    /// no output; its `Buffering` or `Reconnecting` lands once `paused` is lowered: an open is
    /// under way or done. **Fails if** the resume asks whether it is `Paused` after it has lowered
    /// the flag: it finds the other state, does nothing, and the session buffers for ever with
    /// no output (the watchdog waits for one).
    #[test]
    fn a_resume_after_a_loss_opens_an_output_whatever_lands_meanwhile() {
        for landing in [
            PlaybackState::Buffering,
            PlaybackState::Reconnecting { attempt: 1 },
        ] {
            let (ev_tx, _ev_rx) = mpsc::channel();
            let ctx = test_ctx(ev_tx);
            ctx.shared.paused.store(true, Ordering::Relaxed);
            ctx.shared.set_state(PlaybackState::Paused);
            let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
            let mut engine =
                Engine::with_opener(ctx.shared.clone(), "Ondar/test", Box::new(opener));
            engine.session = Some(ctx.clone());
            let decode = ctx.clone();
            let state = landing.clone();
            RESUME_BEFORE_WRITE.set(Some(Box::new(move || {
                decode
                    .shared
                    .write_state(Some(decode.generation), state.clone());
            })));
            engine.resume();
            RESUME_BEFORE_WRITE.set(None);
            assert!(
                !engine.owner.is_switching() || engine.owner.open_pending(),
                "no output is coming: {:?} after {landing:?}",
                engine.owner
            );
        }
    }

    /// A session that ends in an Error while a Resume is being handled stays in it. **Fails if**
    /// the resume writes over it: `Connecting` for ever, on a decode thread that has returned.
    #[test]
    fn a_resume_does_not_overwrite_an_error() {
        let (ev_tx, _ev_rx) = mpsc::channel();
        let ctx = test_ctx(ev_tx);
        ctx.shared.paused.store(true, Ordering::Relaxed);
        ctx.shared.set_state(PlaybackState::Paused);
        let mut engine = Engine::new(ctx.shared.clone(), "Ondar/test");
        engine.owner = OutputState::Open {
            uid: TEST_OUT.into(),
        };
        engine.session = Some(ctx.clone());
        let error = PlaybackState::Error {
            code: ErrorCode::Network,
            message: "gone".into(),
        };
        let decode = ctx.clone();
        let last = error.clone();
        // On the engine's side of the flag: the state is read as `Paused`, then the Error lands.
        RESUME_BEFORE_WRITE.set(Some(Box::new(move || {
            decode
                .shared
                .write_state(Some(decode.generation), last.clone());
        })));
        engine.resume();
        RESUME_BEFORE_WRITE.set(None);
        assert_eq!(ctx.shared.state(), error);
    }

    /// The 0.1.7 review's finding 4: a Resume after a loss is the user's, not another failure of
    /// the station's. **What it pins:** a session that has used its five attempts reconnects on the
    /// Resume with all of them again. **Fails if** the backoff is left: the Resume ends in "gave up
    /// after 5 attempts" with the server and the output fine, or waits up to 16 s.
    #[test]
    fn a_resume_after_a_loss_starts_a_new_count_of_attempts() {
        let (ev_tx, _ev_rx) = mpsc::channel();
        let ctx = test_ctx(ev_tx);
        ctx.shared.paused.store(true, Ordering::Relaxed);
        ctx.shared.set_state(PlaybackState::Paused);
        ctx.attached.store(1, Ordering::Relaxed);
        while lock(&ctx.backoff).next().is_some() {}
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let mut engine = Engine::with_opener(ctx.shared.clone(), "Ondar/test", Box::new(opener));
        engine.session = Some(ctx.clone());
        engine.resume();
        assert!(ctx.restart.load(Ordering::Relaxed), "no reconnect");
        assert_eq!(lock(&ctx.backoff).attempt(), 0);
    }

    /// Merge B, R3: a `Paused` session whose output was lost is ended at the limit like any
    /// other. **What it pins:** an engine with a live paused session, the owner `Closed` with no
    /// output and the watcher running (what a loss leaves behind): two ticks a limit apart end
    /// the session, park its play and leave `Paused`. **Fails if** the close needs an open output
    /// (mutation: drop `|| (self.watching && self.owner.at_rest())` in `tick`: the session, its
    /// decoder and its HTTP connection live until the user acts).
    #[test]
    fn a_paused_session_with_no_output_is_ended_and_parked() {
        let (ev_tx, _ev_rx) = mpsc::channel();
        let ctx = test_ctx(ev_tx);
        ctx.shared.paused.store(true, Ordering::Relaxed);
        ctx.shared.set_state(PlaybackState::Paused);
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let mut engine = Engine::with_opener(ctx.shared.clone(), "Ondar/test", Box::new(opener));
        engine.output_idle_close = Duration::from_millis(50);
        engine.watching = true;
        engine.session = Some(ctx.clone());
        engine.live_play = Some(PlayArgs {
            url: "http://127.0.0.1/none".into(),
            station_id: "st-r3".into(),
            bitrate_kbps: None,
        });
        engine.tick();
        assert!(engine.session.is_some(), "ended before the limit");
        thread::sleep(Duration::from_millis(60));
        engine.tick();
        assert!(ctx.cancelled(), "the paused session was not ended");
        assert!(engine.session.is_none());
        assert!(engine.parked.is_some(), "the play was not parked");
        assert_eq!(ctx.shared.state(), PlaybackState::Paused);
    }

    /// A session that ends closes its HTTP connection, whatever its download was doing (found by
    /// merge B's R3 test, 2026-12-29). `stream-download` 0.24.4 parks its task on a full buffer
    /// (256 KiB: 16 s of a pause at 128 kbit/s) waiting for a read, and does not look at its
    /// cancellation there; the reader was gone, so the task, its buffer and the connection stayed
    /// until the server gave up. **What it pins:** with a server that fills the buffer, both a
    /// paused close and a Stop end in a connection the server sees closed. **Fails if** the
    /// reader is dropped without waking the task (on `d5bd104`: neither ever closes).
    #[test]
    fn an_ended_session_closes_its_connection_though_its_buffer_is_full() {
        let paused = tone_server();
        let (tx, _ev_rx, _out) =
            play_pause_and_close("ondar-audio:test-close-paused", &paused, "st-close-paused");
        let closed = |s: &Paced| s.closed.load(Ordering::SeqCst) == 1;
        assert!(
            eventually(GUARD, || closed(&paused)),
            "the paused close left its connection open"
        );
        let stopped = tone_server();
        play(&tx, &stopped.url, "st-close-stopped");
        // The server's writes stand still once the ring, the buffer and the socket are full.
        let last = std::cell::Cell::new(0);
        assert!(eventually(GUARD, || {
            thread::sleep(Duration::from_millis(200));
            let sent = stopped.sent.load(Ordering::SeqCst);
            last.replace(sent) == sent && sent > crate::stream::BUFFER_BYTES as u64
        }));
        tx.send(AudioCommand::Stop).expect("send");
        assert!(
            eventually(GUARD, || closed(&stopped)),
            "the Stop left its connection open"
        );
        drop(tx);
    }

    /// The next `State` event, skipping the others; the hang guard is `GUARD`.
    fn next_state(rx: &Receiver<EngineEvent>) -> Option<PlaybackState> {
        let deadline = Instant::now() + GUARD;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(EngineEvent::State(s)) => return Some(s),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }

    /// M5e1 commit 3: `TogglePlayPause` through the engine's own command loop. **What it pins:**
    /// from `Playing` a toggle pauses, and from `Paused` the next toggle resumes, each the next
    /// state off the event stream. **Fails if** the command is not handled (on this commit's
    /// variant with an empty arm: no state within the guard), or resolves against the wrong
    /// state (a toggle that always pauses: no `Playing`).
    #[test]
    fn toggle_pauses_a_playing_session_and_resumes_a_paused_one() {
        let server = tone_server();
        let opener = TestOpener::new(Arc::new(AtomicBool::new(false)));
        let (tx, ev_rx) = spawn_engine("ondar-audio:test-toggle", opener);
        play(&tx, &server.url, "st-toggle");
        assert!(
            await_event(&ev_rx, GUARD, |ev| matches!(
                ev,
                EngineEvent::Started { .. }
            )),
            "the station never played"
        );
        tx.send(AudioCommand::TogglePlayPause).expect("send");
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Paused));
        tx.send(AudioCommand::TogglePlayPause).expect("send");
        assert_eq!(next_state(&ev_rx), Some(PlaybackState::Playing));
        drop(tx);
    }

    /// Merge B, B2 (findings 1 and 4, D2): the engine resolves every pause, play and toggle with a
    /// session against its own state. **What it pins,** per state on a live session: a Pause and a
    /// Toggle in `Connecting`, `Buffering`, `Reconnecting` and `Playing` end in `Paused`; a second
    /// Pause (macOS's, then ours) sends no second `Paused`; a Resume there changes nothing; and a
    /// Pause on a session that is over (`Error`, `Idle`) leaves its state. **Fails if** the toggle
    /// ignores an in-flight state (the unfixed `toggle_action`), if a Pause overwrites an `Error`
    /// (the unfixed `pause`: a dead session shown as `Paused`, which a Resume cannot revive), or if
    /// a Resume acts outside `Paused`.
    #[test]
    fn a_pause_from_any_source_counts_in_every_state_with_a_session() {
        type Command = fn(&mut Engine);
        let on = |state: &PlaybackState, commands: &[Command]| {
            let (ev_tx, ev_rx) = mpsc::channel();
            let ctx = test_ctx(ev_tx);
            ctx.shared.set_state(state.clone());
            while ev_rx.try_recv().is_ok() {}
            let mut engine = Engine::new(ctx.shared.clone(), "Ondar/test");
            engine.session = Some(ctx.clone());
            for command in commands {
                command(&mut engine);
            }
            let sent = ev_rx.try_iter().count();
            (ctx.shared.state(), sent)
        };
        for state in [
            PlaybackState::Connecting,
            PlaybackState::Buffering,
            PlaybackState::Reconnecting { attempt: 1 },
            PlaybackState::Playing,
        ] {
            assert_eq!(
                on(&state, &[Engine::pause, Engine::pause]),
                (PlaybackState::Paused, 1),
                "two pauses in {state:?}"
            );
            assert_eq!(
                on(&state, &[Engine::toggle]),
                (PlaybackState::Paused, 1),
                "a toggle in {state:?}"
            );
            assert_eq!(
                on(&state, &[Engine::resume]),
                (state.clone(), 0),
                "a play in {state:?}"
            );
        }
        let error = PlaybackState::Error {
            code: ErrorCode::Network,
            message: "gone".into(),
        };
        for over in [error, PlaybackState::Idle] {
            for command in [Engine::pause as Command, Engine::toggle, Engine::resume] {
                assert_eq!(on(&over, &[command]), (over.clone(), 0), "{over:?}");
            }
        }
    }

    /// F1 (0.1.2), the decode thread's side (Step 0 A1, row 3): a stream ends and reconnects
    /// while the output is halted. Until 0.1.2 the reattach called `Player::clear()` before
    /// `append`, and with the first stream's source still current in a queue nobody pulls, that
    /// waited for ever: the session never left `Buffering`. **What it pins:** the reconnect's
    /// attach reaches `Playing` again with the output halted. **Fails if** the attach waits on the
    /// output (a `clear()`, `sleep_until_end`, or `append` on a stopped player): it failed on
    /// `c898e56` with this test's plant (`_handover/v012/plants/f1-reattach-c898e56.patch`).
    #[test]
    fn a_reconnect_reattaches_while_the_output_is_halted() {
        let (url, requests) = counting_server_owned(wav_response(1.5));
        let h = start_session(&url);
        let seen = states_until(&h, GUARD, |s| *s == PlaybackState::Playing || is_error(s));
        assert_eq!(last(&seen), PlaybackState::Playing, "{seen:?}");
        h.output_halted.store(true, Ordering::SeqCst);
        let seen = states_until(&h, GUARD, |s| *s == PlaybackState::Playing || is_error(s));
        assert!(
            seen.iter()
                .any(|s| matches!(s, PlaybackState::Reconnecting { .. })),
            "the stream reconnected ({seen:?})"
        );
        assert_eq!(
            last(&seen),
            PlaybackState::Playing,
            "the reattach waited on the halted output ({seen:?})"
        );
        assert!(requests.load(Ordering::SeqCst) >= 2, "two requests");
        h.ctx.cancel();
    }

    /// 0.1.1 item 9c: every entry into `PlaybackState::Error` writes one WARN with the code, the
    /// message and the station, from the one place a state is written (`Shared::write_state`).
    /// Before it an Error reached the page and no log, so in a tester's log a bad URL or a
    /// device that would not open read like F1's wedge. **What it pins:** a play of an
    /// unparsable URL leaves exactly one `playback error` WARN for that station, with its code.
    /// **Fails if** the line is dropped, demoted, or written per attempt rather than per entry.
    #[test]
    fn an_error_state_is_logged_once_at_warn() {
        capture_logs();
        let (ev_tx, _ev_rx) = mpsc::channel();
        let mut engine = Engine::new(test_ctx(ev_tx).shared, "Ondar/test");
        engine.play("not a url", "st-9c-error", None);
        let lines = lines_containing("playback error", "st-9c-error");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, log::Level::Warn);
        assert!(lines[0].1.contains("code=InvalidUrl"), "{lines:?}");
    }

    /// Record one engine event: a state is returned, `Started` and `StreamInfo` are kept on
    /// the harness in order.
    fn record(h: &Harness, ev: EngineEvent) -> Option<PlaybackState> {
        match ev {
            EngineEvent::State(s) => return Some(s),
            EngineEvent::Started { station_id } => h.started.lock().unwrap().push(station_id),
            EngineEvent::StreamInfo(info) => h
                .infos
                .lock()
                .unwrap()
                .push((info.sample_rate, info.channels)),
            EngineEvent::Reconnect(info) => h.reconnects.lock().unwrap().push(info.count),
            EngineEvent::Metadata(IcyMetadata { title: Some(t) }) => {
                h.titles.lock().unwrap().push(t);
            }
            _ => {}
        }
        None
    }

    /// After a helper's stopping point: pick up the events the engine sends right behind a
    /// state — `Started` follows `State(Playing)` under the same lock — until the next state,
    /// which is held for the next call, or 50 ms of quiet. Nothing to do while a state is
    /// already held: what the stopping state brought behind it was picked up before that
    /// state, and reading on would overwrite it (round-3 review, finding 3).
    fn grace(h: &Harness) {
        if h.held.lock().unwrap().is_some() {
            return;
        }
        while let Ok(ev) = h.events.recv_timeout(Duration::from_millis(50)) {
            if let Some(s) = record(h, ev) {
                *h.held.lock().unwrap() = Some(s);
                return;
            }
        }
    }

    /// The next engine event within `left`, the held state first. What is already queued is
    /// taken at once; `poll_delay` runs before each wait on an empty channel — a consumer that
    /// wakes late, as the old sampling loop did per poll. A late consumer loses nothing: the
    /// channel keeps every event, in order.
    fn next_event(h: &Harness, left: Duration) -> Option<EngineEvent> {
        if let Some(s) = h.held.lock().unwrap().take() {
            return Some(EngineEvent::State(s));
        }
        if let Ok(ev) = h.events.try_recv() {
            return Some(ev);
        }
        poll_delay();
        h.events.recv_timeout(left).ok()
    }

    /// Every state the session emitted, in order, up to and including the first one `done`
    /// accepts — or until `within` elapses. Decided on the **event stream**, not on a sample of
    /// the current state: a state that begins and ends between two samples cannot be missed
    /// (review 2, 2026-09-25: on a slow CI runner T18's `Playing` did, and the test read
    /// `Reconnecting`). A test reads the state it stopped at as `seen.last()`.
    fn states_until(
        h: &Harness,
        within: Duration,
        done: impl Fn(&PlaybackState) -> bool,
    ) -> Vec<PlaybackState> {
        let deadline = Instant::now() + within;
        let mut seen = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Some(ev) = next_event(h, left) else {
                return seen;
            };
            if let Some(s) = record(h, ev) {
                let hit = done(&s);
                seen.push(s);
                if hit {
                    grace(h);
                    return seen;
                }
            }
            if Instant::now() >= deadline {
                return seen;
            }
        }
    }

    /// Every state emitted, in order, until `cond` — a condition outside the event stream,
    /// such as a server's request count, which only grows — holds, or `within` elapses.
    fn states_while_waiting_for(
        h: &Harness,
        within: Duration,
        cond: impl Fn() -> bool,
    ) -> Vec<PlaybackState> {
        let deadline = Instant::now() + within;
        let mut seen = Vec::new();
        loop {
            if cond() {
                grace(h);
                return seen;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return seen;
            }
            if let Some(ev) = next_event(h, left.min(Duration::from_millis(20)))
                && let Some(s) = record(h, ev)
            {
                seen.push(s);
            }
        }
    }

    /// The state a helper stopped at.
    fn last(seen: &[PlaybackState]) -> PlaybackState {
        seen.last().cloned().unwrap_or(PlaybackState::Connecting)
    }

    /// How long a test waits for an event it expects. A hang guard, not a claim: nothing is
    /// asserted about when the event came, so a slow runner only makes the test slower.
    const GUARD: Duration = Duration::from_secs(20);

    /// Wait for the session's `Started`, returning the states seen meanwhile. A test that
    /// stopped **at** a `Playing` reads `started` only after this: `write_state` sends
    /// `Started` right behind `State(Playing)` under the session lock, so a test that stopped at
    /// any later state has it already, but one stopped at that `Playing` may not.
    fn await_started(h: &Harness) -> Vec<PlaybackState> {
        states_while_waiting_for(h, GUARD, || !h.started.lock().unwrap().is_empty())
    }

    /// The harness's own promise, "no state is lost between calls" (round-3 review, finding
    /// 3). No session: the events are queued by hand, all before the first call,
    /// so the order the helpers see is fixed. `states_until(Playing)` stops at `Playing`, and
    /// its grace picks up `Started` and holds `Buffering`. `await_started` finds `Started`
    /// already recorded, so its condition holds on entry and it runs `grace` again, which
    /// reads `Reconnecting` within its 50 ms. Fails if that grace overwrites the held
    /// `Buffering`: the next call then sees `[Reconnecting]` only.
    #[test]
    fn grace_never_overwrites_a_held_state() {
        let (ev_tx, ev_rx) = mpsc::channel();
        let h = Harness {
            ctx: test_ctx(ev_tx.clone()),
            events: ev_rx,
            held: Mutex::new(None),
            started: Mutex::new(Vec::new()),
            infos: Mutex::new(Vec::new()),
            titles: Mutex::new(Vec::new()),
            decode_thread: String::new(),
            tick_thread: String::new(),
            output_halted: Arc::new(AtomicBool::new(false)),
            reconnects: Mutex::new(Vec::new()),
            supervisor: None,
            bound_seen: Arc::new(Mutex::new(None)),
            bound_gap: Arc::new(Mutex::new(None)),
            _rt: tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime"),
        };
        for ev in [
            EngineEvent::State(PlaybackState::Playing),
            EngineEvent::Started {
                station_id: "u1".into(),
            },
            EngineEvent::State(PlaybackState::Buffering),
            EngineEvent::State(PlaybackState::Reconnecting { attempt: 1 }),
        ] {
            ev_tx.send(ev).expect("send");
        }
        let mut seen = states_until(&h, GUARD, |s| *s == PlaybackState::Playing);
        seen.extend(await_started(&h));
        seen.extend(states_until(&h, GUARD, |s| {
            matches!(s, PlaybackState::Reconnecting { .. })
        }));
        assert_eq!(
            seen,
            [
                PlaybackState::Playing,
                PlaybackState::Buffering,
                PlaybackState::Reconnecting { attempt: 1 },
            ]
        );
        assert_eq!(*h.started.lock().unwrap(), ["u1"]);
    }

    /// `ONDAR_TEST_POLL_DELAY_MS`: a sleep added to every step of a waiting helper, standing
    /// in for a slow CI runner.
    fn poll_delay() {
        if let Some(ms) = std::env::var("ONDAR_TEST_POLL_DELAY_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            thread::sleep(Duration::from_millis(ms));
        }
    }

    /// `ONDAR_TEST_SERVER_DELAY_MS`: a sleep before every answer of `routed_server`, standing
    /// in for a slow runner's open chain.
    fn server_delay() {
        if let Some(ms) = std::env::var("ONDAR_TEST_SERVER_DELAY_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            thread::sleep(Duration::from_millis(ms));
        }
    }

    /// `ONDAR_TEST_LATE_REQUEST_DELAY_MS`: a sleep before `routed_server` **records** the third
    /// and every later segment request — the request arrives late, as the log sees it, while
    /// the first two segments (enough for `Playing`) are served at once. It stands in for a
    /// runner slow to schedule the fetch task's next request (`4a388f5`'s CI run read T12's
    /// log at `Playing` without its third start segment).
    fn late_request_delay() {
        if let Some(ms) = std::env::var("ONDAR_TEST_LATE_REQUEST_DELAY_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            thread::sleep(Duration::from_millis(ms));
        }
    }

    /// A segment request as the test servers name them.
    fn is_segment_path(path: &str) -> bool {
        let p = path.split('?').next().unwrap_or(path);
        p.ends_with(".aac") || p.ends_with(".ts")
    }

    fn is_error(s: &PlaybackState) -> bool {
        matches!(s, PlaybackState::Error { .. })
    }

    fn reconnecting(seen: &[PlaybackState]) -> Vec<u32> {
        seen.iter()
            .filter_map(|s| match s {
                PlaybackState::Reconnecting { attempt } => Some(*attempt),
                _ => None,
            })
            .collect()
    }

    /// Fails on a cause-blind policy: the first state after the open would be
    /// `Reconnecting { 1 }` (the terminal `Error` only arrives after 31 s) and the server would
    /// see a second request at ~1.2 s. The request count after 1.3 s is a window that a slow
    /// runner cannot break: after a terminal `Error` no request is ever made, so lateness can
    /// only delay the check, never add a request.
    #[test]
    fn an_icy_server_fails_the_session_on_the_first_attempt() {
        let (url, requests) = counting_server(
            b"ICY 200 OK\r\nicy-name: synthetic shoutcast v1\r\ncontent-type: audio/mpeg\r\n\r\n\
              0123456789abcdef0123456789abcdef",
        );
        let h = start_session(&url);
        // Stops at the first `Error` or `Reconnecting`, whichever the engine emits first: the
        // cause-blind policy's `Reconnecting { 1 }` is caught by order, not by a window.
        let seen = states_until(&h, GUARD, |s| {
            is_error(s) || matches!(s, PlaybackState::Reconnecting { .. })
        });
        let state = last(&seen);
        assert!(
            matches!(
                &state,
                PlaybackState::Error {
                    code: ErrorCode::Http,
                    ..
                }
            ),
            "expected Error {{ Http }} before any Reconnecting, got {state:?}"
        );
        assert_eq!(
            reconnecting(&seen),
            Vec::<u32>::new(),
            "no Reconnecting state"
        );
        // Let a would-be second attempt (1 s backoff) show itself before counting.
        thread::sleep(Duration::from_millis(1300));
        assert_eq!(requests.load(Ordering::SeqCst), 1, "one request, no retry");
        h.ctx.cancel();
    }

    /// Same shape for a 404 on the first open: the resource is not there for us — `Error {
    /// Http }` with one request and no `Reconnecting`. Fails with the terminal branch disabled,
    /// as the ICY test does: a `Reconnecting` state and a second request.
    #[test]
    fn a_404_fails_the_session_on_the_first_attempt() {
        let (url, requests) = counting_server(
            b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        );
        let h = start_session(&url);
        // Stops at the first `Error` or `Reconnecting`, whichever the engine emits first: the
        // cause-blind policy's `Reconnecting { 1 }` is caught by order, not by a window.
        let seen = states_until(&h, GUARD, |s| {
            is_error(s) || matches!(s, PlaybackState::Reconnecting { .. })
        });
        let state = last(&seen);
        assert!(
            matches!(
                &state,
                PlaybackState::Error {
                    code: ErrorCode::Http,
                    ..
                }
            ),
            "expected Error {{ Http }} before any Reconnecting, got {state:?}"
        );
        assert_eq!(
            reconnecting(&seen),
            Vec::<u32>::new(),
            "no Reconnecting state"
        );
        thread::sleep(Duration::from_millis(1300));
        assert_eq!(requests.load(Ordering::SeqCst), 1, "one request, no retry");
        h.ctx.cancel();
    }

    /// A 5xx keeps the backoff. Fails if 5xx were made terminal (an `Error` before any
    /// `Reconnecting`, one request) or if the backoff's first delay were under 1 s (the gap
    /// between the two requests, on the server's clock — slowness only lengthens it).
    #[test]
    fn a_503_is_retried_through_the_backoff() {
        let (url, requests, times) = timed_scripted_server(vec![
            b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                .to_vec(),
        ]);
        let h = start_session(&url);
        let mut seen = states_until(&h, GUARD, |s| {
            is_error(s) || matches!(s, PlaybackState::Reconnecting { .. })
        });
        assert_eq!(
            reconnecting(&seen).first(),
            Some(&1),
            "Reconnecting {{ 1 }} before any Error: {seen:?}"
        );
        seen.extend(states_while_waiting_for(&h, GUARD, || {
            requests.load(Ordering::SeqCst) >= 2
        }));
        assert!(
            requests.load(Ordering::SeqCst) >= 2,
            "a second request (saw {})",
            requests.load(Ordering::SeqCst)
        );
        let t = times.lock().unwrap().clone();
        assert!(
            t[1] - t[0] >= Duration::from_secs(1),
            "the backoff's first delay: {:?}",
            t[1] - t[0]
        );
        assert!(
            !seen.iter().any(is_error),
            "not failed after one 5xx: {seen:?}"
        );
        h.ctx.cancel();
    }

    /// A 429 on the first open keeps the backoff, and `Retry-After` stretches its delay.
    /// Fails on the "every 4xx is terminal" rule (an `Error { Http }` before any
    /// `Reconnecting`, one request) and if the header is ignored (the backoff alone sends the
    /// second request ~1.1 s after the first; the gap, on the server's clock, must be at least
    /// the header's 3 s — a slow runner only lengthens it). An earlier form, "no second request
    /// by 2 s", a late check could break on a correct build.
    #[test]
    fn a_429_is_retried_after_its_retry_after() {
        let (url, requests, times) = timed_scripted_server(vec![
            b"HTTP/1.1 429 Too Many Requests\r\nretry-after: 3\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                .to_vec(),
        ]);
        let h = start_session(&url);
        let mut seen = states_until(&h, GUARD, |s| {
            is_error(s) || matches!(s, PlaybackState::Reconnecting { .. })
        });
        assert_eq!(
            reconnecting(&seen).first(),
            Some(&1),
            "Reconnecting {{ 1 }} before any Error: {seen:?}"
        );
        seen.extend(states_while_waiting_for(&h, GUARD, || {
            requests.load(Ordering::SeqCst) >= 2
        }));
        assert!(!seen.iter().any(is_error), "not failed on a 429: {seen:?}");
        assert!(
            requests.load(Ordering::SeqCst) >= 2,
            "a second request once Retry-After elapsed"
        );
        let t = times.lock().unwrap().clone();
        assert!(
            t[1] - t[0] >= Duration::from_secs(3),
            "the second request waited for Retry-After: {:?}",
            t[1] - t[0]
        );
        h.ctx.cancel();
    }

    /// A 404 on a reconnect keeps the backoff: the first connection serves 1.5 s of WAV that
    /// ends (`Reconnecting { 1 }`), every later one answers 404 — a mount mid-restart. Fails on
    /// the "every 4xx is terminal" rule: `Error { Http }` right after the reconnect's 404 and
    /// never `Reconnecting { 2 }`.
    #[test]
    fn a_404_on_a_reconnect_keeps_the_backoff() {
        let (url, requests) = scripted_server(vec![
            wav_response(1.5),
            b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_vec(),
        ]);
        let h = start_session(&url);
        let seen = states_until(&h, GUARD, |s| {
            matches!(s, PlaybackState::Reconnecting { attempt: 2 }) || is_error(s)
        });
        let state = last(&seen);
        assert!(!is_error(&state), "ended on the reconnect's 404: {state:?}");
        assert_eq!(
            reconnecting(&seen),
            vec![1, 2],
            "the 404 after playback went through the backoff ({seen:?})"
        );
        assert!(
            requests.load(Ordering::SeqCst) >= 2,
            "the reconnect asked the server (saw {})",
            requests.load(Ordering::SeqCst)
        );
        h.ctx.cancel();
    }

    /// M3b commit 5, the click rule at session level: a stream that plays, ends and plays
    /// again through the backoff is **one** session, so `Started` is sent once — on the first
    /// `Playing` — with the id `begin_session` was given. Fails if `Started` is per-`Playing`
    /// (two ids), or if the id is lost (an empty string).
    #[test]
    fn started_is_sent_once_per_session_across_a_reconnect() {
        let (url, requests) = counting_server_owned(wav_response(1.5));
        let h = start_session(&url);
        let seen = states_until(&h, GUARD, |s| {
            matches!(s, PlaybackState::Reconnecting { attempt: 2 }) || is_error(s)
        });
        let playing = seen
            .iter()
            .filter(|s| **s == PlaybackState::Playing)
            .count();
        assert!(
            playing >= 2,
            "the WAV played twice across the reconnect ({seen:?})"
        );
        assert!(requests.load(Ordering::SeqCst) >= 2, "two requests");
        assert_eq!(
            *h.started.lock().unwrap(),
            vec!["u1".to_string()],
            "one Started, with the session's id, across {playing} Playing states"
        );
        h.ctx.cancel();
    }

    /// `counting_server` for a response built at runtime (a WAV is not a `&'static [u8]`).
    fn counting_server_owned(response: Vec<u8>) -> (String, Arc<AtomicUsize>) {
        scripted_server(vec![response])
    }

    // ---- Defect B: the build phase ----

    /// What a paced answer does once its body is sent.
    #[derive(Clone, Copy, Debug)]
    enum After {
        /// Close the connection: the stream ends.
        Close,
        /// Keep the connection open and send nothing more: a silent server.
        Hold,
    }

    /// One connection's answer: `head` at once, then `body` at `bytes_per_sec` (0: as fast as
    /// the client reads), then `after`.
    #[derive(Clone)]
    struct Answer {
        head: Vec<u8>,
        body: Arc<Vec<u8>>,
        bytes_per_sec: u64,
        after: After,
    }

    fn answer(content_type: &str, body: Vec<u8>, bytes_per_sec: u64, after: After) -> Answer {
        Answer {
            head: format!(
                "HTTP/1.0 200 OK\r\ncontent-type: {content_type}\r\nconnection: close\r\n\r\n"
            )
            .into_bytes(),
            body: Arc::new(body),
            bytes_per_sec,
            after,
        }
    }

    /// A server that paces its bodies on its own clock and counts what it did: `connections`
    /// accepted and body bytes `sent`, both only growing, so a wait bounded by either cannot
    /// be broken by a slow runner (the server's pace is fixed; slowness only means the client
    /// read less of it). Connection `i` gets `answers[i]`, the last one repeated; each
    /// connection has its own thread, so a held one never delays the next accept. Dropping it
    /// ends every held connection.
    struct Paced {
        url: String,
        connections: Arc<AtomicUsize>,
        /// Connections the client closed, while the server was sending or holding them.
        closed: Arc<AtomicUsize>,
        sent: Arc<AtomicU64>,
        stop: Arc<AtomicBool>,
    }

    impl Drop for Paced {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    fn paced_server(answers: Vec<Answer>) -> Paced {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let connections = Arc::new(AtomicUsize::new(0));
        let sent = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (conns, total, halt) = (connections.clone(), sent.clone(), stop.clone());
        let closed = Arc::new(AtomicUsize::new(0));
        let closes = closed.clone();
        thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(mut sock) = sock else { break };
                if halt.load(Ordering::SeqCst) {
                    break;
                }
                let n = conns.fetch_add(1, Ordering::SeqCst);
                let a = answers[n.min(answers.len() - 1)].clone();
                let (total, halt, closes) = (total.clone(), halt.clone(), closes.clone());
                thread::spawn(move || {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf);
                    if sock.write_all(&a.head).is_err() {
                        return;
                    }
                    let started = Instant::now();
                    let mut at = 0usize;
                    while at < a.body.len() {
                        if halt.load(Ordering::SeqCst) {
                            return;
                        }
                        // At most 4 KiB at a time, so `sent` tracks what the client took; paced,
                        // no more than the pace allows by now.
                        let mut chunk = (a.body.len() - at).min(4096);
                        if a.bytes_per_sec > 0 {
                            let due =
                                (started.elapsed().as_secs_f64() * a.bytes_per_sec as f64) as usize;
                            if due <= at {
                                thread::sleep(Duration::from_millis(5));
                                continue;
                            }
                            chunk = chunk.min(due - at);
                        }
                        if sock.write_all(&a.body[at..at + chunk]).is_err() {
                            closes.fetch_add(1, Ordering::SeqCst);
                            return;
                        }
                        at += chunk;
                        total.fetch_add(chunk as u64, Ordering::SeqCst);
                    }
                    match a.after {
                        After::Close => {
                            let _ = sock.flush();
                            let _ = sock.shutdown(std::net::Shutdown::Write);
                            thread::sleep(Duration::from_millis(200));
                        }
                        After::Hold => {
                            let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
                            while !halt.load(Ordering::SeqCst) {
                                // The client sends nothing more: a read ends only in its close.
                                match sock.read(&mut buf) {
                                    Err(e)
                                        if matches!(
                                            e.kind(),
                                            std::io::ErrorKind::WouldBlock
                                                | std::io::ErrorKind::TimedOut
                                                | std::io::ErrorKind::Interrupted
                                        ) => {}
                                    _ => {
                                        closes.fetch_add(1, Ordering::SeqCst);
                                        return;
                                    }
                                }
                            }
                        }
                    }
                });
            }
        });
        Paced {
            url: format!("http://{addr}/stream"),
            connections,
            closed,
            sent,
            stop,
        }
    }

    /// A seeded xorshift64 stream, for fixtures generated in the test (nothing new is
    /// committed).
    fn xorshift(seed: u64) -> impl FnMut() -> u64 {
        let mut x = seed.max(1);
        move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        }
    }

    /// F-nosync (defect B Step 0, A7): `len` seeded bytes drawn from `0x00–0x3F`. Every probe
    /// marker of the formats rodio 0.22 registers holds a byte ≥ `0x40` or `0xFF`, so no reader
    /// can sync on it by construction, and Symphonia gives up only after its 1 MiB search.
    fn f_nosync(len: usize) -> Vec<u8> {
        let mut next = xorshift(0x0DDB_0B5E);
        (0..len).map(|_| (next() & 0x3F) as u8).collect()
    }

    /// The false ADTS header of F-falsesync (review A8): LC, sample-rate index 6 (24 000),
    /// channel configuration 1, `frame_length` 16 — a header whose frame is followed by junk.
    const FALSE_ADTS: [u8; 7] = [0xFF, 0xF1, 0x58, 0x40, 0x02, 0x1F, 0xFC];

    /// F-falsesync: F-nosync with [`FALSE_ADTS`] planted at 4 096.
    fn f_falsesync(len: usize) -> Vec<u8> {
        let mut b = f_nosync(len);
        b[4096..4096 + FALSE_ADTS.len()].copy_from_slice(&FALSE_ADTS);
        b
    }

    /// 128 KiB/s, the pace of the defect B tests (S1's stuck mounts pull 10–28 KB/s; faster
    /// only shortens the tests, and the bound is on time, not bytes).
    const PACE: u64 = 128 * 1024;

    /// Every state emitted, in order, up to the first one `done` accepts, or until the server
    /// has sent `limit` body bytes, or `within` elapses. The byte count is the defect B tests'
    /// bound: on `main` a stuck build keeps reading, so the wait ends on the count and the
    /// assertion on the state fails; the count only grows, and at the server's fixed pace a
    /// slow runner only reaches it later.
    fn states_until_sent(
        h: &Harness,
        sent: &AtomicU64,
        limit: u64,
        within: Duration,
        done: impl Fn(&PlaybackState) -> bool,
    ) -> Vec<PlaybackState> {
        let deadline = Instant::now() + within;
        let mut seen = Vec::new();
        loop {
            if sent.load(Ordering::SeqCst) >= limit {
                grace(h);
                return seen;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return seen;
            }
            if let Some(ev) = next_event(h, left.min(Duration::from_millis(20)))
                && let Some(s) = record(h, ev)
            {
                let hit = done(&s);
                seen.push(s);
                if hit {
                    grace(h);
                    return seen;
                }
            }
        }
    }

    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;

    /// "The bound fired below 512 KiB": 2 s at [`PACE`] plus the prefetch (32 KiB) is about
    /// 290 KiB; the slack (almost 2 s at the pace) is for late ticks on a slow runner. The
    /// unbounded paths read 1 MiB (the search) or never stop.
    const BOUNDED_BELOW: u64 = 512 * KIB;

    fn ends(s: &PlaybackState) -> bool {
        is_error(s) || matches!(s, PlaybackState::Reconnecting { .. })
    }

    /// The final state as `(code, message)`, or a panic naming what the session did instead.
    fn final_error(seen: &[PlaybackState], sent: u64) -> (ErrorCode, String) {
        match last(seen) {
            PlaybackState::Error { code, message } => (code, message),
            other => panic!("no Error: stopped at {other:?} with {sent} B sent ({seen:?})"),
        }
    }

    /// T-B1a′ (defect B C1, at the bound since C2): a session that **produced audio** — 1.5 s
    /// of WAV, played, then ended — and whose every reconnect answers F-nosync keeps the
    /// backoff on the reconnect's format failure, as a 404 there does: a mount that once played
    /// had a valid format. Since C2 the failure is the build bound's `UnsupportedFormat` cause
    /// (fewer than 512 KiB of F-nosync sent), not Symphonia's 1 MiB search. Fails on `main`'s
    /// rule, where the arm is terminal whatever came before: `Error { UnsupportedFormat }`
    /// after the reconnect's search, never `Reconnecting { 2 }`.
    #[test]
    fn t_b1a_prime_an_unrecognised_format_after_audio_keeps_the_backoff() {
        let wav = wav_response(1.5);
        let wav_len = wav.len() as u64;
        let server = paced_server(vec![
            Answer {
                head: Vec::new(),
                body: Arc::new(wav),
                bytes_per_sec: 0,
                after: After::Close,
            },
            answer("audio/mpeg", f_nosync(2 * MIB as usize), PACE, After::Close),
        ]);
        let h = start_session_supervised(&server.url);
        let seen = states_until_sent(&h, &server.sent, wav_len + MIB, GUARD, |s| {
            matches!(s, PlaybackState::Reconnecting { attempt: 2 }) || is_error(s)
        });
        let nosync_sent = server.sent.load(Ordering::SeqCst) - wav_len;
        let state = last(&seen);
        assert!(
            !is_error(&state),
            "the reconnect's unrecognised format ended the session: {state:?} ({seen:?})"
        );
        assert_eq!(
            reconnecting(&seen),
            vec![1, 2],
            "the WAV's end, then the reconnect's format failure, through the backoff ({seen:?})"
        );
        assert!(
            nosync_sent < BOUNDED_BELOW,
            "the reconnect failed at the bound, not the search: {nosync_sent} B of F-nosync sent"
        );
        assert_eq!(
            *h.started.lock().unwrap(),
            ["u1"],
            "one Started, from the WAV"
        );
        h.ctx.cancel();
    }

    /// Review round 7, P1: the B2 fact is "has produced audio", not "has built a decoder".
    /// The first connection sends a false ADTS header in 8 KiB of junk and closes: `build()`
    /// returns `Ok` with a decoder that yields nothing (S3's empty `Ok` — the `StreamInfo`
    /// below is the proof it built), the stream "ends", `Reconnecting { 1 }`. The reconnect
    /// answers F-falsesync, whose build never ends on its own: the bound's `UnsupportedFormat`
    /// cause must end the session, since no audio was ever produced. Fails on `main`, where the
    /// reconnect's build runs unbounded (the wait ends at 1 MiB sent, in `Reconnecting { 1 }`),
    /// and on a flag set at `build()`'s `Ok`, which reads `Reconnecting { 2 }`.
    #[test]
    fn p1_a_decoder_that_built_but_never_produced_audio_does_not_protect_the_session() {
        let server = paced_server(vec![
            answer("audio/aac", f_falsesync(8 * KIB as usize), 0, After::Close),
            answer(
                "audio/aac",
                f_falsesync(2 * MIB as usize),
                PACE,
                After::Close,
            ),
        ]);
        let h = start_session_supervised(&server.url);
        let seen = states_until_sent(&h, &server.sent, 8 * KIB + MIB, GUARD, |s| {
            matches!(s, PlaybackState::Reconnecting { attempt: 2 }) || is_error(s)
        });
        let sent = server.sent.load(Ordering::SeqCst);
        assert!(
            !h.infos.lock().unwrap().is_empty(),
            "the first connection built a decoder (S3's empty Ok): no StreamInfo in {seen:?}"
        );
        assert_eq!(
            reconnecting(&seen),
            vec![1],
            "only the empty stream's end went through the backoff ({seen:?})"
        );
        let (code, message) = final_error(&seen, sent);
        assert_eq!(code, ErrorCode::UnsupportedFormat, "{message}");
        assert!(
            message.contains("first 2 s"),
            "the bound's cause: {message}"
        );
        assert!(h.started.lock().unwrap().is_empty(), "no audio, no Started");
        h.ctx.cancel();
    }

    /// T-B1a (defect B C2): F-falsesync as `audio/aac` — S1's shape, a false ADTS header the
    /// ADTS and MP3 readers resync on for ever (S1: 2.49 MB read, then `Ok` on Stop). The bound
    /// ends it: `Error { UnsupportedFormat }` naming the bound, one connection, no `Started`.
    /// Fails on `main`: `Connecting` when the server has sent 1 MiB. Mutations: the bound never
    /// firing reads the same; the phase checked on `Err` only (not on `Ok`) reads `Buffering`
    /// with `StreamInfo` 24 000/1 and then `Reconnecting { 1 }` (S3's empty `Ok`); the cause
    /// rule inverted reads `Reconnecting { 1 }`; the engine's bound check placed behind the
    /// ring's early return fails this and the other five bound tests.
    #[test]
    fn t_b1a_a_false_adts_header_is_bounded() {
        let server = paced_server(vec![answer(
            "audio/aac",
            f_falsesync(2 * MIB as usize),
            PACE,
            After::Close,
        )]);
        let h = start_session_supervised(&server.url);
        let seen = states_until_sent(&h, &server.sent, MIB, GUARD, ends);
        let sent = server.sent.load(Ordering::SeqCst);
        let (code, message) = final_error(&seen, sent);
        assert_eq!(code, ErrorCode::UnsupportedFormat, "{message}");
        assert!(
            message.contains("no decodable audio in the first 2 s")
                && message.contains("audio/aac"),
            "the message names the bound and the content type: {message}"
        );
        assert!(sent < BOUNDED_BELOW, "{sent} B sent before the bound");
        assert_eq!(
            server.connections.load(Ordering::SeqCst),
            1,
            "one connection"
        );
        assert!(
            h.infos.lock().unwrap().is_empty(),
            "no decoder: {:?}",
            h.infos
        );
        assert!(h.started.lock().unwrap().is_empty(), "no Started");
        // Review 2, finding 5: the bound's message line is logged (`build_lines`) but is not a
        // second warning beside the engine's `fail_build` line (on `dc9200d` it was `warn`).
        assert!(
            build_lines(&h)
                .iter()
                .any(|l| l.starts_with("build bound: no decodable audio")),
            "{:?}",
            build_lines(&h)
        );
        assert_eq!(
            decode_warn_lines(&h, "build bound"),
            Vec::<String>::new(),
            "a second warn for one bound"
        );
    }

    /// C4b (defect B, review round 10), measured since F1 from the build's first byte: the
    /// bound counts **elapsed time**, not ticks. Each supervised tick is slowed by 50 ms, a
    /// 150 ms tick period, and the format bound is 2 s (20 ticks at `TICK_INTERVAL`). The
    /// supervisor reads the time from the decode thread's first-byte stamp to the tick whose
    /// swap bounded the build, and counts the ticks that saw it probing with a first byte.
    ///
    /// - An elapsed-time bound fires at the first tick at or past 2 s after the stamp: at least
    ///   2 s and at most one tick period over, after about 14 ticks.
    /// - A tick-counted bound fires on the 20th tick, about 2.9 s in (fails so: 2.908 s after
    ///   20 ticks).
    ///
    /// Asserted: at least the bound, below 1.25 × it (2.5 s), and fewer ticks than 20. The tick
    /// count cannot be broken by a slow runner, which only makes each tick longer and the count
    /// smaller.
    #[test]
    fn c4b_the_build_bound_counts_elapsed_time_not_ticks() {
        let server = paced_server(vec![answer(
            "audio/aac",
            f_falsesync(2 * MIB as usize),
            PACE,
            After::Close,
        )]);
        let h = start_session_supervised_slow(&server.url, Duration::from_millis(50));
        let seen = states_until_sent(&h, &server.sent, MIB, GUARD, ends);
        let (code, message) = final_error(&seen, server.sent.load(Ordering::SeqCst));
        assert_eq!(code, ErrorCode::UnsupportedFormat, "{message}");
        let _ = states_while_waiting_for(&h, GUARD, || h.bound_seen.lock().unwrap().is_some());
        let (took, ticks) = h
            .bound_seen
            .lock()
            .unwrap()
            .expect("the supervisor saw the bound");
        let ticks_at_interval = (TEST_FORMAT.as_millis() / TICK_INTERVAL.as_millis()) as u32;
        assert!(
            took >= TEST_FORMAT,
            "fired early: {took:?} < {TEST_FORMAT:?} ({ticks} ticks)"
        );
        assert!(
            took < TEST_FORMAT * 5 / 4,
            "fired at {took:?} after {ticks} slowed ticks: the bound counted ticks, not \
             {TEST_FORMAT:?}"
        );
        assert!(
            ticks < ticks_at_interval,
            "{ticks} ticks: a tick-counted bound fires on the {ticks_at_interval}th"
        );
    }

    /// Review fixes F1 (e), finding 6: each build carries its own clock, stamped by the decode
    /// thread, so nothing separates two builds but their seq — not a tick that sees the phase
    /// between them, not the backoff's ≥ 1 s sleep. A real `Engine` ticked by hand, the builds
    /// driven through the clock as `run_session` drives it, a 1 s format bound.
    ///
    /// 1. Build N gets a first byte, a tick sees it, and it ages past the bound.
    /// 2. Build N returns (`BUILT`) and build N+1 begins, with **no tick in between**; N+1 is
    ///    ticked before and after its first byte: still `PROBING` (fails too if `begin_build`
    ///    keeps N's first-byte stamp). Fails with the build's start kept on the engine and
    ///    reset only by a tick that saw another phase: `left: 3` (`BOUND`) — N+1 read build
    ///    N's `probing_since`.
    /// 3. A bound decided from N's word, after N+1 began: N+1 is still `PROBING` and its
    ///    download's token is not cancelled. Fails on a swap that compares the phase alone.
    #[test]
    fn f1_each_build_carries_its_own_clock() {
        let format = Duration::from_secs(1);
        let (ev_tx, _ev_rx) = mpsc::channel();
        let mut ctx = test_ctx(ev_tx);
        ctx.clock = Arc::new(BuildClock::new(test_bounds(format)));
        let mut engine = Engine::new(ctx.shared.clone(), "Ondar/test");
        engine.session = Some(ctx.clone());
        let first_byte = |ctx: &SessionCtx| {
            let mut r =
                ClockedReader::new(std::io::Cursor::new(vec![0u8; 4]), ctx.clock.clone(), 0);
            let mut b = [0u8; 4];
            r.read_exact(&mut b).expect("read");
        };

        let n = ctx.clock.begin_build(0, Arc::new(Arrivals::new()));
        first_byte(&ctx);
        engine.tick();
        thread::sleep(format + Duration::from_millis(150));
        assert_eq!(
            ctx.clock.finish_build(n),
            Ok(()),
            "N returned before any tick bounded it"
        );
        let n1 = ctx.clock.begin_build(0, Arc::new(Arrivals::new()));
        engine.tick();
        assert_eq!(
            ctx.clock.word(),
            n1,
            "build N+1, before its first byte, read N's stamps"
        );
        first_byte(&ctx);
        engine.tick();
        assert_eq!(ctx.clock.word(), n1, "build N+1 read build N's clock");

        let token = CancellationToken::new();
        *ctx.download.lock().unwrap() = Some(token.clone());
        let inputs = ctx.clock.inputs(0);
        Engine::fail_build(&ctx, n, BuildCause::Format, &inputs);
        assert_eq!(ctx.clock.word(), n1, "a decision about N bounded N+1");
        assert!(
            !token.is_cancelled(),
            "a decision about N cancelled N+1's download"
        );
    }

    /// T-B1b (defect B C2): F-nosync as `audio/mpeg`. On `main` Symphonia refuses it only after
    /// its 1 MiB search, 8 s at the pace; the bound sits below that. Fails on `main`: the wait
    /// ends at 1 MiB sent, before the search's `Error` (and that error does not name the
    /// bound). Mutations: the bound never firing reads the same; so does the phase checked
    /// after the `UnrecognizedFormat` arm.
    #[test]
    fn t_b1b_no_marker_is_bounded_below_the_search() {
        let server = paced_server(vec![answer(
            "audio/mpeg",
            f_nosync(2 * MIB as usize),
            PACE,
            After::Close,
        )]);
        let h = start_session_supervised(&server.url);
        let seen = states_until_sent(&h, &server.sent, MIB, GUARD, ends);
        let sent = server.sent.load(Ordering::SeqCst);
        let (code, message) = final_error(&seen, sent);
        assert_eq!(code, ErrorCode::UnsupportedFormat, "{message}");
        assert!(
            message.contains("first 2 s"),
            "the bound's cause: {message}"
        );
        assert!(sent < BOUNDED_BELOW, "{sent} B sent before the bound");
        assert_eq!(
            server.connections.load(Ordering::SeqCst),
            1,
            "one connection"
        );
    }

    /// T-B1c (defect B C2): a silent server — 96 KiB of F-nosync, then nothing, and every
    /// connection re-sent from byte 0 (S1 (iii): stream-download's internal reconnect re-feeds
    /// it every `retry_timeout`, so bytes keep "arriving" and `read_timeout` never fires). The
    /// cause is the network, not the format: at the bound the internal reconnect count has
    /// moved (and the bytes stopped for `retry_timeout` between re-feeds) → `Reconnecting { 1 }`,
    /// no `Error`. The bound here is the production relation,
    /// `max(2 s, 3 × retry_timeout)` = 15 s at the default 5 s (review P2), because the cause
    /// needs the re-feeds; `ONDAR_RETRY_TIMEOUT_SECS` is resolved once per process, so it
    /// cannot be shortened per test. Fails on `main`: `Error { UnsupportedFormat }` when the
    /// re-fed scan reaches 1 MiB, about 50 s in (the wrong cause). Mutations: a cause rule
    /// "bytes flowing ⇒ format" reads `Error { UnsupportedFormat }`; so does the phase checked
    /// after the `UnrecognizedFormat` arm. The bound must have been decided on a gap ≥
    /// `retry_timeout` (review 2, G1): with the gap dropped from the rule, "decided on a 0ns
    /// gap".
    #[test]
    fn t_b1c_a_silent_server_is_a_network_cause() {
        let bound = (stream::retry_timeout() * 3).max(Duration::from_secs(2));
        let server = paced_server(vec![answer(
            "audio/mpeg",
            f_nosync(96 * KIB as usize),
            0,
            After::Hold,
        )]);
        let h = start_session_bounded(&server.url, None, test_bounds(bound));
        let seen = states_until_sent(&h, &server.sent, MIB, Duration::from_secs(90), ends);
        let sent = server.sent.load(Ordering::SeqCst);
        let state = last(&seen);
        assert_eq!(
            state,
            PlaybackState::Reconnecting { attempt: 1 },
            "{sent} B sent ({seen:?})"
        );
        assert!(
            !h.reconnects.lock().unwrap().is_empty(),
            "the internal reconnect ran during the build"
        );
        assert!(
            server.connections.load(Ordering::SeqCst) >= 2,
            "the server saw the re-feed"
        );
        // Review 2, G1: the bound was decided on a real arrival gap, the server's silence up to
        // stream-download's idle timeout — not on a read's fill time.
        let gap = h.bound_gap.lock().unwrap().expect("the bound's tick");
        assert!(gap >= stream::retry_timeout(), "decided on a {gap:?} gap");
        h.ctx.cancel();
    }

    /// T-B1d (defect B C2): F-nosync with an MP3 frame header `FF FB 90 C4` planted at 4 096,
    /// as `audio/mpeg` — the MP3 demuxer's unbounded "skipping junk" resync (Amendment 3; every
    /// stuck live mount in S2 was caught this way). The bound is reader-agnostic. Fails on
    /// `main`: `Connecting` at 1 MiB sent. Mutation: the bound never firing reads the same.
    #[test]
    fn t_b1d_an_mp3_resync_is_bounded() {
        let mut body = f_nosync(2 * MIB as usize);
        body[4096..4100].copy_from_slice(&[0xFF, 0xFB, 0x90, 0xC4]);
        let server = paced_server(vec![answer("audio/mpeg", body, PACE, After::Close)]);
        let h = start_session_supervised(&server.url);
        let seen = states_until_sent(&h, &server.sent, MIB, GUARD, ends);
        let sent = server.sent.load(Ordering::SeqCst);
        let (code, message) = final_error(&seen, sent);
        assert_eq!(code, ErrorCode::UnsupportedFormat, "{message}");
        assert!(
            message.contains("first 2 s"),
            "the bound's cause: {message}"
        );
        assert!(sent < BOUNDED_BELOW, "{sent} B sent before the bound");
    }

    // ---- Defect B, review fixes F1: the build clock ----

    /// A connection accepted, its request read, and never answered: a reconnect that hangs.
    fn mute() -> Answer {
        Answer {
            head: Vec::new(),
            body: Arc::new(Vec::new()),
            bytes_per_sec: 0,
            after: After::Hold,
        }
    }

    /// F1 (a), finding 1: a reconnect that **hangs** is the network, not the format. The first
    /// connection sends 40 KiB of F-nosync as `audio/mpeg` (above the 32 KiB prefetch, so the
    /// build has a first byte) and holds; every later connection is accepted and never answered.
    /// stream-download's reconnect is cut by its own `retry_timeout` and never calls
    /// `on_reconnect` (0.24.4 `source/mod.rs:272–287`), so the count stays at 0 — the gap
    /// decides. The format bound is T-B1c's 15 s, since the gap must reach `retry_timeout`
    /// inside it. Asserted: `Reconnecting { 1 }`; no `Reconnect` event (this is the hung case,
    /// not T-B1c's); a reconnect was attempted. Fails with the longest gap dropped from the
    /// rule: `Error { UnsupportedFormat, "no decodable audio in the first 15 s of the stream
    /// (audio/mpeg)" }`, terminal. ~16 s.
    #[test]
    fn f1_a_hung_reconnect_is_a_network_cause() {
        let format = (stream::retry_timeout() * 3).max(Duration::from_secs(2));
        let server = paced_server(vec![
            answer("audio/mpeg", f_nosync(40 * KIB as usize), 0, After::Hold),
            mute(),
        ]);
        let h = start_session_bounded(&server.url, None, test_bounds(format));
        let seen = states_until(&h, Duration::from_secs(60), ends);
        assert_eq!(
            last(&seen),
            PlaybackState::Reconnecting { attempt: 1 },
            "{seen:?}"
        );
        assert!(
            h.reconnects.lock().unwrap().is_empty(),
            "an internal reconnect completed: {:?}",
            h.reconnects
        );
        assert!(
            server.connections.load(Ordering::SeqCst) >= 2,
            "a reconnect was attempted"
        );
        assert!(
            build_lines(&h)
                .iter()
                .any(|l| l.contains("the connection stalled")),
            "{:?}",
            build_lines(&h)
        );
        // Review 2, finding 5: one warning per bound (the network cause's line too).
        assert_eq!(
            decode_warn_lines(&h, "build bound"),
            Vec::<String>::new(),
            "a second warn for one bound"
        );
        h.ctx.cancel();
    }

    // ---- Defect B, review 2, G1: starvation on network arrival ----

    /// G1, review 2 finding 1: an unsyncable body served **steadily** at 32 kbit/s (4 000 B/s,
    /// in the paced server's small writes), no ICY metadata, never pausing, is a format cause:
    /// terminal `Error { UnsupportedFormat }` at the format bound, no `Reconnecting`, one
    /// connection, and the bound decided on a longest gap under 1 s. A 4 KiB prefetch, the
    /// production `starved` (5 s) and T-B1c's 15 s format bound. Fails with the gaps measured
    /// per decoder read instead of by `on_progress` on the open — `on_progress` off on the HTTP
    /// open, or each decoder read stamping the arrival: Symphonia's 32 KiB read takes 8.2 s at
    /// this rate, so the build reads `Starved` and backs off, `Reconnecting { 1 }`, "the
    /// connection stalled (8.1 s without data)". ~16 s.
    #[test]
    fn g1_a_steady_32_kbit_unsyncable_is_a_format_cause() {
        const RATE: u64 = 4_000;
        let server = paced_server(vec![answer(
            "audio/mpeg",
            f_nosync(256 * KIB as usize),
            RATE,
            After::Hold,
        )]);
        g1_assert_format_cause(&server, "audio/mpeg");
    }

    /// G1, review 2 finding 1, behind ICY metadata: the same body at 20 kbit/s (2 500 B/s) with
    /// `icy-metaint: 16000`, where `IcyReader` caps a read at 16 000 B — 6.4 s per read at this
    /// rate (at the finding's ~26 kbit/s a read takes 4.9 s and the per-read mutation would
    /// pass, proving nothing). The same assertions as (a); fails as (a) does, on a 6.4 s "gap".
    /// ~16 s.
    #[test]
    fn g1_b_icy_16000_below_26_kbit_is_a_format_cause() {
        let server = paced_server(vec![Answer {
            bytes_per_sec: 2_500,
            ..icy_answer(
                "audio/mpeg",
                16_000,
                with_metaint(&f_nosync(256 * KIB as usize), 16_000, "Artist - Title"),
            )
        }]);
        g1_assert_format_cause(&server, "audio/mpeg");
    }

    fn g1_assert_format_cause(server: &Paced, content_type: &str) {
        let format = (stream::retry_timeout() * 3).max(Duration::from_secs(2));
        let h = start_session_bounded(&server.url, Some(4 * KIB), test_bounds(format));
        let seen = states_until(&h, Duration::from_secs(60), ends);
        let sent = server.sent.load(Ordering::SeqCst);
        let (code, message) = final_error(&seen, sent);
        assert_eq!(code, ErrorCode::UnsupportedFormat, "{message} ({seen:?})");
        assert_eq!(
            message,
            format!(
                "no decodable audio in the first {} of the stream ({content_type})",
                format_secs(format)
            )
        );
        assert!(
            !seen
                .iter()
                .any(|s| matches!(s, PlaybackState::Reconnecting { .. })),
            "{seen:?}"
        );
        assert_eq!(
            server.connections.load(Ordering::SeqCst),
            1,
            "one connection"
        );
        let gap = h.bound_gap.lock().unwrap().expect("the bound's tick");
        assert!(gap < Duration::from_secs(1), "decided on a {gap:?} gap");
        h.ctx.cancel();
    }

    /// F1 (b), finding 2: a slow healthy stream whose prefetch outlasts the format bound plays,
    /// because the bound counts from the first byte, not from `open`. The finding's shape
    /// scaled by 1/10: there, an 80 000 B prefetch at 3 KB/s is 26.7 s against 20 s; here a
    /// tone WAV at 8 kHz mono 16-bit (16 000 B/s) paced at that rate with no burst, a 64 000 B
    /// prefetch (4 s to meet), a 2 s format bound and an 8 s no-bytes bound. Fails with the
    /// format bound run from the build's start, before any first byte: `Error {
    /// UnsupportedFormat, "no decodable audio in the first 2 s of the stream (audio/wav)" }`,
    /// terminal, never `Playing`. (The format bound read from the build's start only once a
    /// first byte exists survives here —
    /// the WAV builds within microseconds of its first byte, before any tick — and is pinned by
    /// `format_fires_at_its_bound_from_the_first_byte_and_not_before`.)
    #[test]
    fn f1_an_overstated_bitrate_on_a_slow_stream_plays() {
        const RATE: u64 = 16_000;
        let wav = tone_wav_response(8_000, 1, 440.0, 30.0);
        let server = paced_server(vec![Answer {
            head: Vec::new(),
            body: Arc::new(wav),
            bytes_per_sec: RATE,
            after: After::Hold,
        }]);
        let h = start_session_bounded(
            &server.url,
            Some(4 * RATE),
            BuildBounds {
                format: TEST_FORMAT,
                starved: stream::retry_timeout(),
                no_bytes: Duration::from_secs(8),
            },
        );
        let seen = states_until(&h, GUARD, is_playing_or_ended);
        assert_eq!(last(&seen), PlaybackState::Playing, "{seen:?}");
        assert_eq!(*h.infos.lock().unwrap(), [(8_000, 1)]);
        let _ = await_started(&h);
        assert_eq!(*h.started.lock().unwrap(), ["u1"], "one Started");
        h.ctx.cancel();
    }

    /// F1 (c), finding 3: an HLS session whose segments stall before the prefetch is met is the
    /// network. A static live window of five 10 s segments; the first fetched (seq 3, three
    /// from the end) is station 10's head alone, below the 32 KiB prefetch; every later segment
    /// request sleeps 15 s (the routed server is serial, so the host stalls as a dead network
    /// does). No byte reaches the decoder, and HLS's `retry_timeout` (≥ 55 s) means no internal
    /// reconnect either: the no-bytes bound (3 s here) ends the build as the network. Fails
    /// with `NoBytes` mapped to `Format`, or the format bound run before the first byte:
    /// `Error { UnsupportedFormat, "no decodable audio in the first 2 s of the stream
    /// (audio/aac)" }`, terminal.
    #[test]
    fn f1_an_hls_stall_before_the_first_byte_is_a_network_cause() {
        let head = fixture("10-seg-head.aac");
        assert!(
            (head.len() as u64) < stream::PREFETCH_FLOOR_BYTES,
            "the first segment must not meet the prefetch"
        );
        let playlist = live_playlist(10, 10.0, 1, 5, Duration::from_secs(40));
        let (base, paths) = routed_server(move |path| {
            if path == "/live/playlist.m3u8" {
                return Some(routed(
                    "application/vnd.apple.mpegurl",
                    playlist.clone().into_bytes(),
                ));
            }
            let seq = seg_seq(path)?;
            if seq > 3 {
                thread::sleep(Duration::from_secs(15));
            }
            Some(routed("audio/aac", head.clone()))
        });
        let h = start_session_bounded(
            &format!("{base}/live/playlist.m3u8"),
            None,
            BuildBounds {
                format: TEST_FORMAT,
                starved: stream::retry_timeout(),
                no_bytes: Duration::from_secs(3),
            },
        );
        let seen = states_until(&h, GUARD, ends);
        assert_eq!(
            last(&seen),
            PlaybackState::Reconnecting { attempt: 1 },
            "{seen:?}"
        );
        assert!(
            paths
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.ends_with("seg-3.aac")),
            "the open fetched the first segment"
        );
        assert!(
            build_lines(&h)
                .iter()
                .any(|l| l.contains("no audio arrived within 3 s of connecting")),
            "{:?}",
            build_lines(&h)
        );
        assert!(h.infos.lock().unwrap().is_empty(), "no decoder");
        h.ctx.cancel();
    }

    // ---- Defect B, review fixes F2: a cancelled build emits nothing ----

    /// F2 (finding 5): a build the **user** cancelled (Stop, or `play` of another station)
    /// emits nothing. Session A builds on 8 KiB of F-falsesync (served as `audio/mpeg`, then
    /// held) with a 4 KiB prefetch, so its decoder has read the false header and waits for
    /// more. (Reshaped before the fix: as `audio/aac` the ADTS front end holds the 8 KiB, the
    /// decoder has read nothing, and the cancel makes `build()` return `UnrecognizedFormat`,
    /// not the empty `Ok`; `application/octet-stream` does the same, `audio/mpeg` and an
    /// unknown type give the `Ok`.) Then B is
    /// played as `Engine::play` does it — A cancelled, B's session begun, `Connecting`. After a
    /// cancel `build()` returns an empty `Ok` (Step 0, S3), and `StreamInfo` is not
    /// generation-gated, so A's would land on B's row. B never builds, as a server that never
    /// answers, so any `StreamInfo` after B's play is A's. (B's `Connecting` sends no event
    /// here: the state is already `Connecting`, as it is in production when A was still
    /// connecting; the boundary is read at the cancel.) The events are read after A's decode
    /// thread has exited (its handle on the context dropped), never inside a window. Fails
    /// with the check placed after the `StreamInfo` emit, or absent: A's 24 000/1
    /// `StreamInfo` after B's play — S3's empty `Ok` after the cancel.
    #[test]
    fn f2_a_cancelled_build_emits_no_stream_info() {
        let server = paced_server(vec![answer(
            "audio/mpeg",
            f_falsesync(8 * KIB as usize),
            0,
            After::Hold,
        )]);
        let h = start_session_with(&server.url, None, Some(4 * KIB), None);
        let _ = states_while_waiting_for(&h, GUARD, || {
            server.sent.load(Ordering::SeqCst) >= 8 * KIB
                && build::phase_of(h.ctx.clock.word()) == build::phase::PROBING
        });
        // Shape only, never the claim: let the decoder read the 8 KiB it was sent, so the
        // cancel meets a decoder past the false header (S3's empty `Ok`).
        thread::sleep(Duration::from_millis(300));
        assert!(
            h.infos.lock().unwrap().is_empty(),
            "A had not built before B"
        );
        // Everything A sent so far is before B; A cannot emit `StreamInfo` without `build()`
        // returning, which on this held body takes the cancel.
        while h.events.try_recv().is_ok() {}

        h.ctx.cancel();
        let _b = h.ctx.shared.begin_session("u2".into(), false);
        h.ctx.shared.set_state(PlaybackState::Connecting);

        let deadline = Instant::now() + GUARD;
        while Arc::strong_count(&h.ctx.cancel) > 1 {
            assert!(Instant::now() < deadline, "A's decode thread did not exit");
            thread::sleep(Duration::from_millis(10));
        }
        let after_b: Vec<String> = h.events.try_iter().map(|ev| format!("{ev:?}")).collect();
        assert!(
            !after_b.iter().any(|e| e.starts_with("StreamInfo")),
            "A's StreamInfo landed after B's play: {after_b:?}"
        );
    }

    // ---- Defect B C4: the ADTS front end, wired ----

    /// Station 02's head after its ID3 tag: 16 whole `FFF9` frames, 24 000/1.
    fn frames_02() -> Vec<u8> {
        let head = fixture("02-seg-head.aac");
        let body = head[test_id3_end(&head)..].to_vec();
        assert_eq!(crate::hls::segment::normalise_adts(&body).frames, 16);
        body
    }

    /// `audio` with an ICY metadata block after every `metaint` bytes: `StreamTitle` in the
    /// first, empty ones after (a length byte of 0), none after a short tail.
    fn with_metaint(audio: &[u8], metaint: usize, title: &str) -> Vec<u8> {
        let mut block = format!("StreamTitle='{title}';").into_bytes();
        block.resize(block.len().div_ceil(16) * 16, 0);
        let mut out = Vec::new();
        for (i, chunk) in audio.chunks(metaint).enumerate() {
            out.extend_from_slice(chunk);
            if chunk.len() == metaint {
                if i == 0 {
                    out.push((block.len() / 16) as u8);
                    out.extend_from_slice(&block);
                } else {
                    out.push(0);
                }
            }
        }
        out
    }

    fn icy_answer(content_type: &str, metaint: usize, body: Vec<u8>) -> Answer {
        Answer {
            head: format!(
                "HTTP/1.0 200 OK\r\ncontent-type: {content_type}\r\nicy-metaint: {metaint}\r\n\r\n"
            )
            .into_bytes(),
            body: Arc::new(body),
            bytes_per_sec: 0,
            after: After::Hold,
        }
    }

    /// How long the `FFF9` body is: 64 × 16 frames, about 44 s of audio and above the 32 KiB
    /// prefetch, so the open returns while the server holds the connection, as a live mount.
    const REPEATS_02: usize = 64;

    fn is_playing_or_ended(s: &PlaybackState) -> bool {
        *s == PlaybackState::Playing || ends(s)
    }

    /// T-B2a (defect B C4): an Icecast `audio/aac` mount sending `FFF9` frames (station 02's,
    /// repeated), with `icy-metaint: 1024` and a `StreamTitle` in the first block. The front
    /// end aligns at 0 and rewrites every header: `Playing`, `StreamInfo` 24 000/1, one
    /// `Started`, one title. Without the front end the build never ends on its own (S1 (i):
    /// `Connecting` for 150 s live). Mutations: the front end off → the build bound's `Error {
    /// UnsupportedFormat }`; the front end placed **before** `IcyReader` (review P4) → not
    /// both a `Metadata` event and `Playing` (`[Buffering, Reconnecting { 1 }]`).
    #[test]
    fn t_b2a_an_fff9_icecast_mount_plays_through_the_front_end() {
        let audio = frames_02().repeat(REPEATS_02);
        let server = paced_server(vec![icy_answer(
            "audio/aac",
            1024,
            with_metaint(&audio, 1024, "Artist - Title"),
        )]);
        let h = start_session_supervised(&server.url);
        let seen = states_until(&h, GUARD, is_playing_or_ended);
        assert_eq!(last(&seen), PlaybackState::Playing, "{seen:?}");
        let _ = await_started(&h);
        assert_eq!(*h.started.lock().unwrap(), ["u1"], "one Started");
        assert_eq!(
            *h.infos.lock().unwrap(),
            [(24_000, 1)],
            "the rewritten headers' format"
        );
        assert_eq!(
            *h.titles.lock().unwrap(),
            ["Artist - Title"],
            "the metadata block reached IcyReader"
        );
        assert_eq!(adts_lines(&h), ["adts front end: aligned at 0 B"]);
        h.ctx.cancel();
    }

    /// T-B2b (defect B C4): the same `FFF9` body, starting 100 B into its first frame, with an
    /// MP3 frame header `FF FB 90 C4` planted 10 B into that partial — S2's live shape, where
    /// the probe met a false MP3 marker first and resynced for ever. The front end realigns to
    /// the first whole header: `Playing` at 24 000/1, one `Started`, `aligned at` the partial's
    /// length. Without the front end: `Connecting`, never `Playing` (the MP3 marker wins).
    /// Mutation: realign off (a rewrite only at offset 0) → the build bound's `Error`.
    #[test]
    fn t_b2b_a_mid_frame_fff9_start_with_a_false_mp3_marker_realigns() {
        let frames = frames_02();
        let len1 = crate::hls::segment::frame_length(*frames.first_chunk().expect("a header"));
        let mut body = frames.repeat(REPEATS_02)[100..].to_vec();
        body[10..14].copy_from_slice(&[0xFF, 0xFB, 0x90, 0xC4]);
        let server = paced_server(vec![answer("audio/aac", body, 0, After::Hold)]);
        let h = start_session_supervised(&server.url);
        let seen = states_until(&h, GUARD, is_playing_or_ended);
        assert_eq!(last(&seen), PlaybackState::Playing, "{seen:?}");
        let _ = await_started(&h);
        assert_eq!(*h.started.lock().unwrap(), ["u1"], "one Started");
        assert_eq!(*h.infos.lock().unwrap(), [(24_000, 1)]);
        assert_eq!(
            adts_lines(&h),
            [format!("adts front end: aligned at {} B", len1 - 100)]
        );
        h.ctx.cancel();
    }

    /// F4 (finding 7): T-B2b's shape — station 02's `FFF9` frames, held open — served as
    /// `audio/x-aac`, a type real servers send (Antena 1's HLS segments, `m3c-plan.md:769`).
    /// The front end aligns at 0: `Playing` at 24 000/1, one `Started`. Fails without the
    /// front end on `audio/x-aac`: the build bound's `Error { UnsupportedFormat, "…first 2
    /// s…(audio/x-aac)" }`.
    #[test]
    fn f4_an_x_aac_fff9_mount_plays() {
        let body = frames_02().repeat(REPEATS_02);
        let server = paced_server(vec![answer("audio/x-aac", body, 0, After::Hold)]);
        let h = start_session_supervised(&server.url);
        let seen = states_until(&h, GUARD, is_playing_or_ended);
        assert_eq!(last(&seen), PlaybackState::Playing, "{seen:?}");
        let _ = await_started(&h);
        assert_eq!(*h.started.lock().unwrap(), ["u1"], "one Started");
        assert_eq!(*h.infos.lock().unwrap(), [(24_000, 1)]);
        assert_eq!(adts_lines(&h), ["adts front end: aligned at 0 B"]);
        h.ctx.cancel();
    }

    /// Which streams get the front end: HTTP `audio/aac`, `audio/aacp` and (review fixes F4,
    /// finding 7) `audio/x-aac`, in any case and with parameters; never another type — not
    /// `audio/x-aiff`, whose prefix `audio/x-a` a loose match would take — a missing one, or
    /// the HLS source (review P3). Fails on an exact `audio/aac` match, on a filter that
    /// ignores the source kind, on `audio/x-aac` dropped and on a loose `audio/x-a` prefix.
    #[test]
    fn the_front_end_applies_to_http_aac_only() {
        use stream::SourceKind::{Hls, Http};
        for ct in [
            "audio/aac",
            "audio/aacp",
            "Audio/AAC",
            "audio/aacp; charset=x",
            "audio/x-aac",
            "AUDIO/X-AAC; charset=x",
        ] {
            assert!(wants_adts_front_end(Http, Some(ct)), "{ct}");
            assert!(!wants_adts_front_end(Hls, Some(ct)), "HLS, {ct}");
        }
        for ct in [
            Some("audio/mpeg"),
            Some("audio/x-aiff"),
            Some("application/ogg"),
            None,
        ] {
            assert!(!wants_adts_front_end(Http, ct), "{ct:?}");
        }
    }

    // ---- Defect A: every session plays at its own rate and channel count ----

    /// An HTTP 200 carrying `secs` of a 16-bit sine at `hz`, amplitude 0.5, `channels` identical
    /// channels at `rate`, then the connection closes.
    fn tone_wav_response(rate: u32, channels: u16, hz: f32, secs: f32) -> Vec<u8> {
        let frames = (rate as f32 * secs) as u32;
        let block = 2 * u32::from(channels);
        let data_len = frames * block;
        let mut w = Vec::new();
        w.extend_from_slice(
            b"HTTP/1.0 200 OK\r\ncontent-type: audio/wav\r\nconnection: close\r\n\r\n",
        );
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&(36 + data_len).to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes()); // PCM
        w.extend_from_slice(&channels.to_le_bytes());
        w.extend_from_slice(&rate.to_le_bytes());
        w.extend_from_slice(&(rate * block).to_le_bytes()); // byte rate
        w.extend_from_slice(&(block as u16).to_le_bytes()); // block align
        w.extend_from_slice(&16u16.to_le_bytes()); // bits
        w.extend_from_slice(b"data");
        w.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..frames {
            let t = i as f32 / rate as f32;
            let v = (16_384.0 * (2.0 * std::f32::consts::PI * hz * t).sin()) as i16;
            for _ in 0..channels {
                w.extend_from_slice(&v.to_le_bytes());
            }
        }
        w
    }

    /// Two stations in a row on **one** `Player` and one bare mixer, as `Engine::play` does for
    /// the second: the first session cancelled, a new generation, `clear()`, a new decode
    /// thread. Returns the mixer's output from the second session's creation on, holding at
    /// least `frames` frames from its tone's onset. The pull runs at about twice real time,
    /// like `start_session`'s.
    fn two_sessions(
        first: Vec<u8>,
        second: Vec<u8>,
        mixer_rate: u32,
        mixer_ch: u16,
        frames: usize,
    ) -> Vec<f32> {
        let (ev_tx, ev_rx) = mpsc::channel();
        let shared = Shared {
            state: Arc::new(Mutex::new(PlaybackState::Idle)),
            events: ev_tx,
            gains: EqGains::default(),
            paused: Arc::new(AtomicBool::new(false)),
            open_generation: Arc::new(AtomicU64::new(0)),
            output_pending: Arc::new(AtomicBool::new(false)),
            session: Arc::new(Mutex::new(Session::default())),
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let (mixer, mixer_out) = rodio::mixer::mixer(
            std::num::NonZero::new(mixer_ch).expect("channels"),
            std::num::NonZero::new(mixer_rate).expect("rate"),
        );
        let capture: Arc<Mutex<Option<Vec<f32>>>> = Arc::new(Mutex::new(None));
        let cap = capture.clone();
        let chunk = mixer_rate as usize * mixer_ch as usize / 20;
        thread::spawn(move || {
            let mut out = mixer_out;
            loop {
                // Only a chunk begun while the capture was on is kept: one pulled before could
                // carry the first station's tail, cleared by the time the capture starts.
                let on = cap.lock().unwrap().is_some();
                let pulled: Vec<f32> = out.by_ref().take(chunk).collect();
                if on && let Some(v) = cap.lock().unwrap().as_mut() {
                    v.extend_from_slice(&pulled);
                }
                thread::sleep(Duration::from_millis(25));
            }
        });
        let client = stream::build_client("Ondar/test");
        let start = |body: Vec<u8>, station: &str| -> SessionCtx {
            let (url, _) = scripted_server(vec![body]);
            let generation = shared.begin_session(station.into(), false);
            let ctx = SessionCtx {
                cancel: Arc::new(AtomicBool::new(false)),
                download: Arc::new(Mutex::new(None)),
                ring: Arc::new(Mutex::new(None)),
                backoff: Arc::new(Mutex::new(Backoff::default())),
                reconnect_count: Arc::new(AtomicU64::new(0)),
                generation,
                clock: Arc::new(BuildClock::new(BuildBounds::for_prefetch(
                    stream::prefetch_bytes(None),
                ))),
                player: Arc::new(Mutex::new(None)),
                volume: Arc::new(AtomicU32::new(1.0_f32.to_bits())),
                output: Arc::new(Mutex::new(Some(stand_open(
                    &shared,
                    mixer.clone(),
                    OutputFormat {
                        channels: std::num::NonZero::new(mixer_ch).expect("channels"),
                        sample_rate: std::num::NonZero::new(mixer_rate).expect("rate"),
                    },
                )))),
                restart: Arc::new(AtomicBool::new(false)),
                attached: Arc::new(AtomicU64::new(0)),
                shared: shared.clone(),
            };
            shared.set_state(PlaybackState::Connecting);
            let session = ctx.clone();
            let url = stream::parse_url(&url).expect("url");
            let client = client.clone();
            let handle = rt.handle().clone();
            let prefetch = stream::prefetch_bytes(None);
            thread::spawn(move || {
                run_session(&session, &url, &client, &handle, prefetch);
            });
            ctx
        };
        // A session's first `Playing` is read off the event stream as its `Started`, which
        // names the station: a 1.5 s tone pulled at twice real time plays for ~0.75 s, short
        // enough for a sample of the state to miss on a slow runner, and a sample could not
        // tell the two sessions apart.
        let wait_started = |station: &str| {
            let deadline = Instant::now() + GUARD;
            loop {
                let ev = if let Ok(ev) = ev_rx.try_recv() {
                    Ok(ev)
                } else {
                    poll_delay();
                    let left = deadline.saturating_duration_since(Instant::now());
                    ev_rx.recv_timeout(left)
                };
                match ev {
                    Ok(EngineEvent::Started { station_id }) if station_id == station => return,
                    Ok(_) => {}
                    Err(_) => panic!("the {station} session never reached Playing"),
                }
            }
        };

        let one = start(first, "first");
        wait_started("first");
        thread::sleep(Duration::from_millis(300));
        one.cancel();
        let _two = start(second, "second");
        // Captured from here: `one.cancel()` has dropped the first station's player, and the
        // second cannot sound before its prefetch. Starting at its `Started` instead made the
        // capture depend on how soon the test woke — a late wake missed the tone.
        *capture.lock().unwrap() = Some(Vec::new());
        wait_started("second");
        let ch = mixer_ch as usize;
        let deadline = Instant::now() + GUARD;
        loop {
            let after_onset = capture.lock().unwrap().as_ref().map_or(0, |v| {
                v.iter()
                    .step_by(ch)
                    .position(|x| x.abs() > 0.05)
                    .map_or(0, |onset| v.len() / ch - onset)
            });
            if after_onset >= frames {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "captured only {after_onset} frames of the tone"
            );
            thread::sleep(Duration::from_millis(20));
        }
        capture.lock().unwrap().take().expect("capture")
    }

    const WINDOW: usize = 12_000;

    /// The window the tone is read over: `channel`'s samples from the first non-silent frame
    /// (found on channel 0, so every channel's window is aligned) plus 1 000 frames, past any
    /// converter onset, `WINDOW` frames long.
    fn tone_window(out: &[f32], ch: usize, channel: usize) -> Vec<f32> {
        let frames: Vec<f32> = out.iter().skip(channel).step_by(ch).copied().collect();
        let onset = out
            .iter()
            .step_by(ch)
            .position(|v| v.abs() > 0.05)
            .expect("no tone in the capture");
        assert!(
            frames.len() >= onset + 1_000 + WINDOW,
            "capture too short: onset {onset}, {} frames",
            frames.len()
        );
        frames[onset + 1_000..onset + 1_000 + WINDOW].to_vec()
    }

    /// The tone's frequency from rising zero crossings over the window, in Hz at `rate`.
    /// 1 kHz at 48 kHz is 250 cycles in 12 000 frames; ±1 crossing is ±4 Hz (0.4 %).
    fn tone_hz(window: &[f32], rate: u32) -> f64 {
        let rising = window
            .windows(2)
            .filter(|p| p[0] < 0.0 && p[1] >= 0.0)
            .count();
        rising as f64 * f64::from(rate) / window.len() as f64
    }

    /// Defect A. The second station's output tone over its source tone is the pulled-to-output
    /// ratio, read as heard. Fails at ~0.50 when the mixer's one resampler keeps the first
    /// station's 22 050 Hz: 44 100 Hz content consumed at 22 050 frames/s plays at half speed,
    /// 1 000 Hz heard as 500. The tolerance (±5 %) is ten times the window's resolution and a
    /// tenth of the failing error.
    #[test]
    fn a_later_session_plays_at_its_own_rate() {
        let out = two_sessions(
            tone_wav_response(22_050, 2, 440.0, 1.5),
            tone_wav_response(44_100, 2, 1_000.0, 1.5),
            48_000,
            2,
            28_800,
        );
        let ratio = tone_hz(&tone_window(&out, 2, 0), 48_000) / 1_000.0;
        assert!(
            (ratio - 1.0).abs() < 0.05,
            "second station's output/source frequency ratio {ratio:.3}, expected 1.00"
        );
    }

    /// Defect A, the channel count. A mono station after a stereo one: fails at ~2.0 per
    /// channel, with L ≠ R, when the mixer's resampler keeps the first station's two channels
    /// and reads the mono samples as interleaved pairs, each channel taking every other one.
    #[test]
    fn a_mono_session_after_stereo_is_not_read_as_stereo() {
        let out = two_sessions(
            tone_wav_response(48_000, 2, 440.0, 1.5),
            tone_wav_response(48_000, 1, 1_000.0, 1.5),
            48_000,
            2,
            28_800,
        );
        let left = tone_window(&out, 2, 0);
        let right = tone_window(&out, 2, 1);
        let l = tone_hz(&left, 48_000) / 1_000.0;
        let r = tone_hz(&right, 48_000) / 1_000.0;
        let worst = left
            .iter()
            .zip(&right)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            (l - 1.0).abs() < 0.05 && (r - 1.0).abs() < 0.05 && worst < 1e-6,
            "mono after stereo: ratios L {l:.3} R {r:.3}, max |L-R| {worst:.4}; expected 1.00, 1.00, 0"
        );
    }

    // ---------------------------------------------------------------------------------------
    // HLS (M3c commit 4): T12–T17 against a path-routed server serving the census fixtures.
    //
    // The server hands out playlists byte for byte (10's media as the gzip bytes it was
    // served) and synthesises segments from the fixture heads by repeating a head's 16 ADTS
    // frames to the `EXTINF` duration (plan §4, R3): the decoder sees ordinary segments, and the
    // prefetch, the fill target and the pacing are production's. Nothing in this block names
    // `crate::hls`, so the same text ran on `b7e050a` for the recorded failures.

    const HLS_FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/hls/");

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{HLS_FIXTURES}{name}"))
            .unwrap_or_else(|e| panic!("fixture {name}: {e}"))
    }

    struct Routed {
        status: u16,
        content_type: &'static str,
        gzip: bool,
        /// Extra header lines, each ending in `\r\n`.
        headers: &'static str,
        body: Vec<u8>,
    }

    fn routed(content_type: &'static str, body: Vec<u8>) -> Routed {
        Routed {
            status: 200,
            content_type,
            gzip: false,
            headers: "",
            body,
        }
    }

    /// A path-routed HTTP/1.0 server on 127.0.0.1: `handler(path_and_query)` answers each
    /// request (or `None` → 404), and every path is recorded in order. Connections close after
    /// one response, as `scripted_server`'s do.
    fn routed_server(
        handler: impl Fn(&str) -> Option<Routed> + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let paths = Arc::new(Mutex::new(Vec::new()));
        let seen = paths.clone();
        let mut segments_seen = 0usize;
        thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(mut sock) = sock else { break };
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                if is_segment_path(&path) {
                    if segments_seen >= 2 {
                        late_request_delay();
                    }
                    segments_seen += 1;
                }
                seen.lock().unwrap().push(path.clone());
                server_delay();
                let response = handler(&path).unwrap_or(Routed {
                    status: 404,
                    content_type: "text/plain",
                    gzip: false,
                    headers: "",
                    body: b"not found".to_vec(),
                });
                let mut out = format!(
                    "HTTP/1.0 {} X\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n",
                    response.status,
                    response.content_type,
                    response.body.len()
                )
                .into_bytes();
                if response.gzip {
                    out.extend_from_slice(b"content-encoding: gzip\r\n");
                }
                out.extend_from_slice(response.headers.as_bytes());
                out.extend_from_slice(b"\r\n");
                out.extend_from_slice(&response.body);
                let _ = sock.write_all(&out);
                let _ = sock.flush();
                thread::sleep(Duration::from_millis(20));
            }
        });
        (format!("http://{addr}"), paths)
    }

    /// The offset after every leading `ID3v2` tag (the test-side copy; the crate's own lives in
    /// `hls::segment`, which this block must not name).
    fn test_id3_end(b: &[u8]) -> usize {
        let mut off = 0;
        while b.len() >= off + 10 && &b[off..off + 3] == b"ID3" {
            let size = ((b[off + 6] as usize & 0x7F) << 21)
                | ((b[off + 7] as usize & 0x7F) << 14)
                | ((b[off + 8] as usize & 0x7F) << 7)
                | (b[off + 9] as usize & 0x7F);
            off += 10 + size + if b[off + 5] & 0x10 != 0 { 10 } else { 0 };
        }
        off.min(b.len())
    }

    /// A segment of `secs` seconds synthesised from a fixture head: its ID3 tag(s), then its
    /// 16 frames repeated `ceil(secs × rate / 1024 / 16)` times. Repeated ADTS frames are a
    /// valid stream — each frame is self-contained.
    fn synth_segment(head: &[u8], secs: f64) -> Vec<u8> {
        const RATES: [f64; 13] = [
            96000., 88200., 64000., 48000., 44100., 32000., 24000., 22050., 16000., 12000., 11025.,
            8000., 7350.,
        ];
        let tags = test_id3_end(head);
        let frames = &head[tags..];
        let sri = ((frames[2] >> 2) & 0x0F) as usize;
        let rate = RATES[sri];
        let k = (secs * rate / 1024.0 / 16.0).ceil() as usize;
        let mut out = head[..tags].to_vec();
        for _ in 0..k {
            out.extend_from_slice(frames);
        }
        out
    }

    /// A live media playlist as a server would publish it at `elapsed` since it started: one
    /// segment of `dur` seconds per `dur` elapsed, a sliding window of `window` segments ending
    /// at the current sequence number, URIs `seg-<seq>.aac`.
    fn live_playlist(
        td: u64,
        dur: f64,
        first_seq: u64,
        window: usize,
        elapsed: Duration,
    ) -> String {
        let now_seq = first_seq + (elapsed.as_secs_f64() / dur).floor() as u64;
        let from = now_seq.saturating_sub(window as u64 - 1).max(first_seq);
        let mut s = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{td}\n#EXT-X-MEDIA-SEQUENCE:{from}\n"
        );
        for seq in from..=now_seq {
            s.push_str(&format!("#EXTINF:{dur:.3},\nseg-{seq}.aac\n"));
        }
        s
    }

    fn seg_seq(path: &str) -> Option<u64> {
        path.rsplit('/')
            .next()?
            .strip_prefix("seg-")?
            .strip_suffix(".aac")?
            .parse()
            .ok()
    }

    fn is_playing(s: &PlaybackState) -> bool {
        matches!(s, PlaybackState::Playing)
    }

    fn error_message(s: &PlaybackState) -> String {
        match s {
            PlaybackState::Error { message, .. } => message.clone(),
            other => format!("{other:?}"),
        }
    }

    fn count_prefix(paths: &[String], prefix: &str) -> usize {
        paths.iter().filter(|p| p.starts_with(prefix)).count()
    }

    /// T12: Antena 1's shape as captured — a master with a relative variant URI, a media
    /// playlist served gzip, ADTS segments — reaches `Playing` with `StreamInfo` 48 000 / 2
    /// and one `Started`. The master is requested **twice** (the `HttpStream` GET, then
    /// `hls::open`'s own — review R1), then the media playlist, then the start segments
    /// 97880–97882 (three from the end, D5). Without the HLS path (F7): `Error {
    /// UnsupportedFormat }` after one request, no `Playing`. Fails without gunzip — the parser
    /// refuses the media playlist's compressed bytes as `NotPlaylist` ("not a playlist (no
    /// #EXTM3U)"), so the session ends `Error { UnsupportedFormat }` (the census probe's run-1
    /// bug was the other shape: garbage URIs, because its parser had no `#EXTM3U` check) — or
    /// without the dispatch.
    #[test]
    fn t12_adts_hls_behind_a_gzipped_media_playlist_plays() {
        let master = fixture("10-master.m3u8");
        let media_gz = fixture("10-media.m3u8.gz");
        let head = fixture("10-seg-head.aac");
        let (base, paths) = routed_server(move |path| match path {
            "/liveradio/antena180a/playlist.m3u8" => {
                Some(routed("application/vnd.apple.mpegurl", master.clone()))
            }
            "/liveradio/antena180a/chunklist.m3u8" => Some(Routed {
                status: 200,
                content_type: "application/vnd.apple.mpegurl",
                gzip: true,
                headers: "",
                body: media_gz.clone(),
            }),
            p if p.starts_with("/liveradio/antena180a/media_") && p.ends_with(".aac") => {
                Some(routed("audio/x-aac", synth_segment(&head, 4.0)))
            }
            _ => None,
        });
        let h = start_session(&format!("{base}/liveradio/antena180a/playlist.m3u8"));
        let seen = states_until(&h, GUARD, is_playing);
        let state = last(&seen);
        assert_eq!(state, PlaybackState::Playing, "states: {seen:?}");
        assert!(reconnecting(&seen).is_empty(), "no backoff: {seen:?}");
        assert_eq!(*h.infos.lock().unwrap(), vec![(48_000, 2)], "StreamInfo");
        // Stopped at `Playing`: its `Started` is awaited, not assumed.
        let _ = await_started(&h);
        assert_eq!(
            *h.started.lock().unwrap(),
            vec!["u1".to_string()],
            "one Started"
        );
        // Review 2, G1: `hls::open` attaches the arrival clock (no other test sees its wiring;
        // fails with its `on_progress` removed).
        assert!(
            h.ctx.clock.arrivals().is_some_and(|a| a.any()),
            "no arrival stamped on the HLS open"
        );
        let h_paths = paths;
        let paths = h_paths.lock().unwrap().clone();
        assert_eq!(
            &paths[..4],
            &[
                "/liveradio/antena180a/playlist.m3u8".to_string(),
                "/liveradio/antena180a/playlist.m3u8".to_string(),
                "/liveradio/antena180a/chunklist.m3u8".to_string(),
                "/liveradio/antena180a/media_97880.aac".to_string(),
            ],
            "two requests for the master (R1), then the media playlist, then the start segment: {paths:?}"
        );
        // The third start segment is requested once the task's two-segment channel has room —
        // after the reader has taken one — so it is waited for, not sampled at `Playing`
        // (4a388f5's CI run read the log with 97880 and 97881 only).
        let log = h_paths.clone();
        let _ = states_while_waiting_for(&h, GUARD, move || {
            log.lock()
                .unwrap()
                .contains(&"/liveradio/antena180a/media_97882.aac".to_string())
        });
        let paths = h_paths.lock().unwrap().clone();
        assert!(
            paths.contains(&"/liveradio/antena180a/media_97882.aac".to_string()),
            "the three start segments are fetched: {paths:?}"
        );
        h.ctx.cancel();
    }

    /// T13: a media playlist given directly whose segments are MPEG-TS (Известия, 09) → one
    /// terminal `Error { UnsupportedFormat, "…MPEG-TS…" }`, no `Reconnecting`, **3** requests
    /// (the playlist twice — R1 — and one segment, read only to its head), no `Started`.
    /// Without the HLS path the state passes, but the count is 1 and the message the generic
    /// one (F7).
    /// Fails if the refusal is not terminal (`Reconnecting { 1 }` inside the window), or if a
    /// third playlist request is made.
    #[test]
    fn t13_mpeg_ts_segments_are_refused_terminally_after_one_segment_head() {
        let media = fixture("09-media.m3u8");
        let ts = fixture("09-seg-head.mpegts");
        let (base, paths) = routed_server(move |path| match path {
            "/igi/radio1/tracks-a1/mono.m3u8" => {
                Some(routed("application/vnd.apple.mpegurl", media.clone()))
            }
            p if p.contains("-06016.ts?hls_proxy_host=") => Some(routed("video/MP2T", ts.clone())),
            _ => None,
        });
        let h = start_session(&format!("{base}/igi/radio1/tracks-a1/mono.m3u8"));
        let seen = states_until(&h, GUARD, is_error);
        let state = last(&seen);
        assert!(
            matches!(
                &state,
                PlaybackState::Error {
                    code: ErrorCode::UnsupportedFormat,
                    ..
                }
            ),
            "state: {state:?}"
        );
        assert_eq!(
            error_message(&state),
            "HLS with MPEG-TS segments is not supported yet"
        );
        assert!(
            reconnecting(&seen).is_empty(),
            "terminal, no backoff: {seen:?}"
        );
        assert!(h.started.lock().unwrap().is_empty(), "no vote");
        thread::sleep(Duration::from_millis(300));
        let paths = paths.lock().unwrap().clone();
        assert_eq!(paths.len(), 3, "2 playlist + 1 segment head: {paths:?}");
        assert_eq!(count_prefix(&paths, "/igi/radio1/tracks-a1/mono.m3u8"), 2);
        assert!(paths[2].contains(".ts?hls_proxy_host="), "{paths:?}");
    }

    /// T14: a master whose variants are all video (Fox, 03) → `Error { UnsupportedFormat,
    /// "…video only…" }` after **2** requests (the master twice, R1) and none for a media
    /// playlist. Without the HLS path: 1 request, the generic message. Fails with the
    /// video-only filter dropped: a media playlist (on the real host — the fixture's URIs are
    /// absolute) and its segment would be fetched.
    #[test]
    fn t14_a_video_only_master_is_refused_after_two_requests() {
        let master = fixture("03-master.m3u8");
        let (base, paths) = routed_server(move |path| match path {
            "/hls/live/2020027/fncv3preview/primary.m3u8" => {
                Some(routed("application/x-mpegURL", master.clone()))
            }
            _ => None,
        });
        let h = start_session(&format!(
            "{base}/hls/live/2020027/fncv3preview/primary.m3u8"
        ));
        let seen = states_until(&h, GUARD, is_error);
        let state = last(&seen);
        assert_eq!(
            error_message(&state),
            "HLS stream has no audio variant (video only: avc1.42c020)",
            "state: {state:?}"
        );
        assert!(reconnecting(&seen).is_empty(), "{seen:?}");
        assert!(h.started.lock().unwrap().is_empty());
        thread::sleep(Duration::from_millis(300));
        let paths = paths.lock().unwrap().clone();
        assert_eq!(paths.len(), 2, "the master twice, nothing else: {paths:?}");
    }

    /// A live server: `live_playlist` at the elapsed time (frozen at `freeze_after` if set),
    /// segments synthesised from the head `head_for(seq)` picks.
    fn live_server(
        td: u64,
        dur: f64,
        window: usize,
        freeze_after: Option<Duration>,
        head_for: impl Fn(u64) -> Vec<u8> + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let started = Instant::now();
        routed_server(move |path| {
            if path == "/live/playlist.m3u8" {
                let mut elapsed = started.elapsed();
                if let Some(f) = freeze_after {
                    elapsed = elapsed.min(f);
                }
                return Some(routed(
                    "application/vnd.apple.mpegurl",
                    live_playlist(td, dur, 1, window, elapsed).into_bytes(),
                ));
            }
            let seq = seg_seq(path)?;
            Some(routed("audio/aac", synth_segment(&head_for(seq), dur)))
        })
    }

    /// T15 (finding F4): a live playlist with 6 s segments, refreshed every 6 s, plays 13 s
    /// with **no** internal reconnect and no `Reconnecting`. With the ICY `Settings` (a 5 s
    /// `retry_timeout` and its `on_reconnect`) every normal wait between segments would count
    /// as an internal reconnect and bump `reconnect_count` — the mutation. Costs 13 s.
    #[test]
    fn t15_a_normal_hls_wait_is_not_an_internal_reconnect() {
        let head = fixture("10-seg-head.aac");
        let (base, paths) = live_server(6, 6.0, 5, None, move |_| head.clone());
        let h = start_session(&format!("{base}/live/playlist.m3u8"));
        // A claim window: over 13 s of a healthy live playlist, no `Reconnecting`, no `Error`
        // and no internal reconnect. Slowness cannot add one of those to a correct build; it
        // can only delay events, which the window then does not see — never a false failure.
        let seen = states_until(&h, Duration::from_secs(13), |_| false);
        assert!(
            seen.contains(&PlaybackState::Playing),
            "it played: {seen:?}"
        );
        assert!(!seen.iter().any(is_error), "{seen:?}");
        assert!(reconnecting(&seen).is_empty(), "{seen:?}");
        assert_eq!(
            h.ctx.reconnect_count.load(Ordering::Relaxed),
            0,
            "stream-download's idle timeout fired during a normal HLS wait"
        );
        // An upper bound read at the window's end — slowness only delays reloads — then the
        // lower bound awaited: the first refresh (the third playlist request) is waited for,
        // not expected inside the window.
        let reloads = count_prefix(&paths.lock().unwrap(), "/live/playlist.m3u8");
        assert!(
            reloads <= 5,
            "2 for the open + at most a refresh per ~6 s in 13 s at TD 6: {reloads}"
        );
        let log = paths.clone();
        let _ = states_while_waiting_for(&h, GUARD, move || {
            count_prefix(&log.lock().unwrap(), "/live/playlist.m3u8") >= 3
        });
        assert!(
            count_prefix(&paths.lock().unwrap(), "/live/playlist.m3u8") >= 3,
            "the media playlist was refreshed"
        );
        let _ = await_started(&h);
        assert_eq!(*h.started.lock().unwrap(), vec!["u1".to_string()]);
        // Review P3 (defect B C4): the segments are `audio/aac`, so a content-type filter would
        // put the front end on this HLS session too; the source kind keeps it off. Fails with
        // `wants_adts_front_end` ignoring the kind ("adts front end: aligned at 0 B").
        assert_eq!(
            adts_lines(&h),
            Vec::<String>::new(),
            "an HLS session gets no ADTS front end"
        );
        h.ctx.cancel();
    }

    /// T16: the window stops advancing → the stall bound (3 × TD) ends the source → the
    /// session's own backoff, `Reconnecting { 1 }` → the playlist is requested again → `Playing`
    /// — and **one `Started` in total**: a reopen is inside the session. Without the HLS path:
    /// `Error`, 0 `Started`. Fails without the stall bound (the task waits for ever; nothing
    /// ends the source, and the watchdog does not see a full ring under `Playing`).
    #[test]
    fn t16_a_stalled_window_reopens_inside_the_session_with_one_started() {
        let head = fixture("10-seg-head.aac");
        let (base, paths) = live_server(1, 1.0, 4, Some(Duration::from_secs(2)), move |_| {
            head.clone()
        });
        let h = start_session(&format!("{base}/live/playlist.m3u8"));
        let seen = states_until(&h, GUARD, is_playing);
        assert_eq!(last(&seen), PlaybackState::Playing, "first play: {seen:?}");
        let opens_before = count_prefix(&paths.lock().unwrap(), "/live/playlist.m3u8");
        // The stall → Reconnecting → Playing again, read in order off the event stream: the
        // reopen's `Playing` lasts only until the still-stalled window ends it again, and a
        // sample of the state could miss it and see `Reconnecting { 2 }`.
        let mut all = seen;
        all.extend(states_until(&h, GUARD, |s| {
            matches!(s, PlaybackState::Reconnecting { .. })
        }));
        all.extend(states_until(&h, GUARD, is_playing));
        assert_eq!(last(&all), PlaybackState::Playing, "no reopen: {all:?}");
        assert_eq!(reconnecting(&all), vec![1], "one backoff step: {all:?}");
        assert_eq!(
            *h.started.lock().unwrap(),
            vec!["u1".to_string()],
            "one Started across the reopen"
        );
        let paths = paths.lock().unwrap().clone();
        let opens_after = count_prefix(&paths, "/live/playlist.m3u8");
        assert!(
            opens_after >= opens_before + 2,
            "the reopen requested the playlist again (twice, R1): {opens_before} → {opens_after}"
        );
        h.ctx.cancel();
    }

    /// T17: a segment whose ADTS format differs from the session's first (48 000 / 2, then
    /// 08's 22 050 / 2) ends the source; the reopen builds a new decoder, ring and converter,
    /// so `StreamInfo` is emitted twice — 48 000 then 22 050 — and `Started` once. The
    /// guard-off mutation still passes: Symphonia's ADTS reader ends the stream on a header
    /// whose rate differs, so the reopen happens either way; the guard is the first line (T10
    /// pins it), the decoder the second, and this test pins the outcome.
    #[test]
    fn t17_a_format_change_reopens_with_a_new_stream_info_and_one_started() {
        let head48 = fixture("10-seg-head.aac");
        let head22 = fixture("08-seg-head.aac");
        // A one-segment window, so the reopen (three from the end = the newest) lands past the
        // switch at seq 4; with a wider window it starts inside the old 48 000 segments and
        // sees a third `StreamInfo` (measured: `[48000, 48000, 22050]` with a window of 4).
        let (base, _paths) = live_server(1, 1.0, 1, None, move |seq| {
            if seq < 4 {
                head48.clone()
            } else {
                head22.clone()
            }
        });
        let h = start_session(&format!("{base}/live/playlist.m3u8"));
        // First play, the format change's reopen, the reopened play — in order.
        let mut all = states_until(&h, GUARD, is_playing);
        all.extend(states_until(&h, GUARD, |s| {
            matches!(s, PlaybackState::Reconnecting { .. })
        }));
        all.extend(states_until(&h, GUARD, is_playing));
        assert_eq!(
            last(&all),
            PlaybackState::Playing,
            "no reopened play in time: {all:?} infos {:?}",
            h.infos.lock().unwrap()
        );
        assert_eq!(*h.infos.lock().unwrap(), vec![(48_000, 2), (22_050, 2)]);
        assert_eq!(reconnecting(&all), vec![1], "{all:?}");
        assert_eq!(*h.started.lock().unwrap(), vec!["u1".to_string()]);
        h.ctx.cancel();
    }

    /// A static media playlist of `n` one-second segments from `first_seq`, segments
    /// synthesised from `head` unless `status_for(seq, playlist_requests)` says otherwise —
    /// `playlist_requests` is how many times the playlist had been asked for, so a test can
    /// key an answer to the open it belongs to rather than to a clock.
    fn eviction_server(
        first_seq: u64,
        n: usize,
        head: Vec<u8>,
        status_for: impl Fn(u64, usize) -> Option<u16> + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let playlist_requests = AtomicUsize::new(0);
        routed_server(move |path| {
            if path == "/live/playlist.m3u8" {
                playlist_requests.fetch_add(1, Ordering::SeqCst);
                return Some(routed(
                    "application/vnd.apple.mpegurl",
                    live_playlist(1, 1.0, first_seq, n, Duration::from_secs(n as u64 - 1))
                        .into_bytes(),
                ));
            }
            let seq = seg_seq(path)?;
            match status_for(seq, playlist_requests.load(Ordering::SeqCst)) {
                Some(status) => Some(Routed {
                    status,
                    content_type: "text/plain",
                    gzip: false,
                    headers: "",
                    body: b"gone".to_vec(),
                }),
                None => Some(routed("audio/aac", synth_segment(&head, 1.0))),
            }
        })
    }

    /// Review finding 4 (fix B): a 404 on the **first** segment means the origin evicted it —
    /// the next pending segment is tried and plays. Fails with the playlist policy applied to
    /// a segment: the session ends `Error { Http, "…answered HTTP 404 Not Found" }`, terminal,
    /// after one chain.
    #[test]
    fn t18_an_evicted_first_segment_is_skipped_for_the_next_one() {
        let head = fixture("10-seg-head.aac");
        // Window 1..5; the start is three from the end = 3; 3 is gone, 4 and 5 are there.
        let (base, paths) = eviction_server(1, 5, head, |seq, _| (seq == 3).then_some(404));
        let h = start_session(&format!("{base}/live/playlist.m3u8"));
        let seen = states_until(&h, GUARD, is_playing);
        assert_eq!(last(&seen), PlaybackState::Playing, "states: {seen:?}");
        assert!(
            reconnecting(&seen).is_empty(),
            "no backoff for one evicted segment: {seen:?}"
        );
        // Stopped at `Playing`: its `Started` is awaited, not assumed.
        let _ = await_started(&h);
        assert_eq!(*h.started.lock().unwrap(), vec!["u1".to_string()]);
        let paths = paths.lock().unwrap().clone();
        let segs: Vec<u64> = paths.iter().filter_map(|p| seg_seq(p)).collect();
        assert_eq!(&segs[..2], &[3, 4], "3 tried (404), then 4: {paths:?}");
        h.ctx.cancel();
    }

    /// Fix B, the other half: every start segment evicted → not terminal — the session's
    /// backoff reopens (`Reconnecting { 1 }`), and once the window has moved on it plays. Fails
    /// with the playlist policy applied to a segment: `Error { Http }` at once, no
    /// `Reconnecting`. The segments are gone for the
    /// **first open** — while the playlist has been asked for at most twice (R1: the
    /// `HttpStream` GET, then `hls::open`'s own) — and back for the reopen, the third and
    /// fourth requests. Keyed to requests, not to a clock (review 2, finding 6: an 800 ms window
    /// from before `start_session` read `[]` once the open chain took longer — reproduced with
    /// `ONDAR_TEST_SERVER_DELAY_MS=300`).
    #[test]
    fn t19_all_start_segments_evicted_reopens_through_the_backoff() {
        let head = fixture("10-seg-head.aac");
        let (base, _paths) = eviction_server(1, 5, head, |_, playlist_requests| {
            (playlist_requests <= 2).then_some(410)
        });
        let h = start_session(&format!("{base}/live/playlist.m3u8"));
        let seen = states_until(&h, GUARD, is_playing);
        assert_eq!(last(&seen), PlaybackState::Playing, "states: {seen:?}");
        assert_eq!(
            reconnecting(&seen),
            vec![1],
            "one backoff step, then it plays: {seen:?}"
        );
        // Stopped at `Playing`: its `Started` is awaited, not assumed.
        let _ = await_started(&h);
        assert_eq!(*h.started.lock().unwrap(), vec!["u1".to_string()]);
        h.ctx.cancel();
    }

    /// Review 2, finding 5: every start segment gone is an answer the server sent, so the
    /// open's error is `Http` — retriable (`terminal: false`, the backoff reopens on a fresher
    /// window) and carrying the server's `Retry-After` — not `Network`, which put `network: …
    /// 404 …` on the page after the fifth attempt, code and message disagreeing. `hls::open`
    /// is called directly: `run_session` shows its error only after 31 s of backoff. Fails with
    /// the gone segments read as a transport failure: `(Network, false, None)`.
    #[test]
    fn t26_start_segments_gone_is_a_retriable_http_error_with_its_retry_after() {
        let (base, _paths) = routed_server(|path| {
            if path == "/live/playlist.m3u8" {
                return Some(routed(
                    "application/vnd.apple.mpegurl",
                    live_playlist(1, 1.0, 1, 5, Duration::from_secs(4)).into_bytes(),
                ));
            }
            seg_seq(path).map(|_| Routed {
                status: 410,
                content_type: "text/plain",
                gzip: false,
                headers: "retry-after: 7\r\n",
                body: b"gone".to_vec(),
            })
        });
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let client = stream::build_client("Ondar/test");
        let url = stream::parse_url(&format!("{base}/live/playlist.m3u8")).expect("url");
        let e = match rt.block_on(crate::hls::open(
            &client,
            url,
            Arc::new(AtomicU64::new(0)),
            Arc::new(Arrivals::new()),
            stream::PREFETCH_FLOOR_BYTES,
        )) {
            Ok(_) => panic!("open succeeded with every start segment gone"),
            Err(e) => e,
        };
        assert_eq!(
            (e.code, e.terminal, e.retry_after),
            (ErrorCode::Http, false, Some(Duration::from_secs(7))),
            "{}",
            e.message
        );
        assert!(e.message.contains("410"), "{}", e.message);
    }

    /// Fix B keeps 401/403 terminal: access denial (a geo-block) does not change with a retry,
    /// and five backoff attempts before the same answer would be worse than the honest error
    /// now. One chain: the playlist twice, the segment once. Unchanged by fix B.
    #[test]
    fn t20_a_forbidden_first_segment_is_terminal_after_one_chain() {
        let head = fixture("10-seg-head.aac");
        let (base, paths) = eviction_server(1, 5, head, |_, _| Some(403));
        let h = start_session(&format!("{base}/live/playlist.m3u8"));
        let seen = states_until(&h, GUARD, is_error);
        let state = last(&seen);
        assert!(
            matches!(
                &state,
                PlaybackState::Error {
                    code: ErrorCode::Http,
                    ..
                }
            ),
            "state: {state:?}"
        );
        assert!(error_message(&state).contains("403"), "{state:?}");
        assert!(reconnecting(&seen).is_empty(), "{seen:?}");
        assert!(h.started.lock().unwrap().is_empty());
        thread::sleep(Duration::from_millis(300));
        let paths = paths.lock().unwrap().clone();
        assert_eq!(paths.len(), 3, "playlist ×2 + one segment: {paths:?}");
    }

    /// Review finding 5 (fix C): a **gzip-encoded** first segment must still be sniffed after
    /// inflating. Fails with one flag serving both the early sniff and the post-inflate one —
    /// a gzipped body gets neither — so a gzipped MPEG-TS segment reads the generic "HLS
    /// segment format not recognised" instead of the MPEG-TS message T13 pins for the plain
    /// case.
    #[test]
    fn t21_a_gzipped_ts_first_segment_is_refused_as_mpeg_ts() {
        let media = fixture("09-media.m3u8");
        let ts = fixture("09-seg-head.mpegts");
        let gz = {
            use std::io::Write;
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(&ts).unwrap();
            e.finish().unwrap()
        };
        let (base, paths) = routed_server(move |path| match path {
            "/igi/radio1/tracks-a1/mono.m3u8" => {
                Some(routed("application/vnd.apple.mpegurl", media.clone()))
            }
            p if p.contains("-06016.ts?hls_proxy_host=") => Some(Routed {
                status: 200,
                content_type: "video/MP2T",
                gzip: true,
                headers: "",
                body: gz.clone(),
            }),
            _ => None,
        });
        let h = start_session(&format!("{base}/igi/radio1/tracks-a1/mono.m3u8"));
        let seen = states_until(&h, GUARD, is_error);
        let state = last(&seen);
        assert_eq!(
            error_message(&state),
            "HLS with MPEG-TS segments is not supported yet",
            "state: {state:?}"
        );
        assert!(reconnecting(&seen).is_empty(), "{seen:?}");
        assert!(h.started.lock().unwrap().is_empty());
        thread::sleep(Duration::from_millis(300));
        assert_eq!(paths.lock().unwrap().len(), 3);
    }

    /// Review 2, finding 1, through a caller: a gzip-encoded media playlist whose body is a
    /// few KB but inflates past `PLAYLIST_MAX_BYTES` (a 2 MiB comment line) is refused as the
    /// over-cap body already was — terminal, after the two requests of R1. Fails with the
    /// inflate unbounded (the session plays: `[Buffering, Playing]`), or if a caller passes a
    /// cap other than the playlist's.
    #[test]
    fn t22_a_gzipped_playlist_that_inflates_past_the_cap_is_refused() {
        let head = fixture("10-seg-head.aac");
        let text = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:1\n#{}\n#EXTINF:1.0,\nseg-1.aac\n#EXTINF:1.0,\nseg-2.aac\n#EXTINF:1.0,\nseg-3.aac\n",
            " ".repeat(2 * 1024 * 1024)
        );
        let gz = {
            use std::io::Write;
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
            e.write_all(text.as_bytes()).unwrap();
            e.finish().unwrap()
        };
        assert!(gz.len() < 64 * 1024, "compressed {} bytes", gz.len());
        let (base, paths) = routed_server(move |path| match path {
            "/live/playlist.m3u8" => Some(Routed {
                status: 200,
                content_type: "application/vnd.apple.mpegurl",
                gzip: true,
                headers: "",
                body: gz.clone(),
            }),
            p if seg_seq(p).is_some() => Some(routed("audio/aac", synth_segment(&head, 1.0))),
            _ => None,
        });
        let h = start_session(&format!("{base}/live/playlist.m3u8"));
        let seen = states_until(&h, GUARD, |s| is_error(s) || is_playing(s));
        let state = last(&seen);
        assert!(
            matches!(
                &state,
                PlaybackState::Error {
                    code: ErrorCode::UnsupportedFormat,
                    ..
                }
            ),
            "state: {state:?} after {seen:?}"
        );
        assert!(
            error_message(&state).contains("over 1048576 bytes"),
            "{state:?}"
        );
        assert!(reconnecting(&seen).is_empty(), "{seen:?}");
        thread::sleep(Duration::from_millis(300));
        assert_eq!(paths.lock().unwrap().len(), 2, "the playlist twice (R1)");
        h.ctx.cancel();
    }

    /// A static window 1..=5 of one-second segments under `TARGETDURATION:10`: the open takes
    /// seq 3 (three from the end), the fetch task seq 4 then 5. `status_for(seq, n)` answers
    /// the `n`th request (from 1) for `seq`, `None` for a segment.
    fn task_segment_server(
        status_for: impl Fn(u64, usize) -> Option<u16> + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let head = fixture("10-seg-head.aac");
        let counts: Mutex<std::collections::HashMap<u64, usize>> = Mutex::default();
        routed_server(move |path| {
            if path == "/live/playlist.m3u8" {
                return Some(routed(
                    "application/vnd.apple.mpegurl",
                    live_playlist(10, 1.0, 1, 5, Duration::from_secs(4)).into_bytes(),
                ));
            }
            let seq = seg_seq(path)?;
            let n = {
                let mut c = counts.lock().unwrap();
                let n = c.entry(seq).or_insert(0);
                *n += 1;
                *n
            };
            match status_for(seq, n) {
                Some(status) => Some(Routed {
                    status,
                    content_type: "text/plain",
                    gzip: false,
                    headers: "",
                    body: b"gone".to_vec(),
                }),
                None => Some(routed("audio/aac", synth_segment(&head, 1.0))),
            }
        })
    }

    /// The segment sequence numbers requested once seq 5 has been, or after `within`.
    fn segs_until_seq5(paths: &Arc<Mutex<Vec<String>>>, within: Duration) -> Vec<u64> {
        let deadline = Instant::now() + within;
        loop {
            let segs: Vec<u64> = paths
                .lock()
                .unwrap()
                .iter()
                .filter_map(|p| seg_seq(p))
                .collect();
            if segs.contains(&5) || Instant::now() >= deadline {
                return segs;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Review 2, finding 4 as triaged: a **410** in the fetch task is permanent — one request,
    /// then the next segment. Fails with a 410 on the transient path: retried at 1 s steps for
    /// the whole TD (10 s here) before the gap, ten requests for seq 4 (`[3, 4 ×10, 5]`).
    #[test]
    fn t23_a_gone_segment_in_the_task_is_skipped_after_one_request() {
        let (base, paths) = task_segment_server(|seq, _| (seq == 4).then_some(410));
        let h = start_session(&format!("{base}/live/playlist.m3u8"));
        let segs = segs_until_seq5(&paths, GUARD);
        h.ctx.cancel();
        assert!(segs.contains(&5), "seq 5 was never requested: {segs:?}");
        assert_eq!(
            segs.iter().filter(|&&s| s == 4).count(),
            1,
            "410 → one request: {segs:?}"
        );
    }

    /// Finding 4, the 404 half: a 404 at the live edge is often CDN propagation lag, so it is
    /// retried — at most twice, at 1 s. Answered 404 twice then 200, the segment plays: three
    /// requests, no gap. Fails if a 404 is skipped at once (one request).
    #[test]
    fn t24_a_404_that_heals_on_the_second_retry_is_not_a_gap() {
        let (base, paths) = task_segment_server(|seq, n| (seq == 4 && n <= 2).then_some(404));
        let h = start_session(&format!("{base}/live/playlist.m3u8"));
        let segs = segs_until_seq5(&paths, GUARD);
        h.ctx.cancel();
        assert!(segs.contains(&5), "seq 5 was never requested: {segs:?}");
        assert_eq!(
            segs.iter().filter(|&&s| s == 4).count(),
            3,
            "404, 404, 200: {segs:?}"
        );
    }

    /// Round-3 review, finding 2: the two 404 retries are counted apart from other failures.
    /// Seq 4 answers 503, 503, then 404 for good: two transient retries, then the first 404 and
    /// its **two** retries — five requests — then the gap and seq 5. Fails with one counter
    /// serving both: the first 404 finds it at 2 and skips at once — `[3, 4, 4, 4, 5]`, three
    /// requests, and no retry for a CDN edge that was about to have the segment.
    #[test]
    fn t27_404_retries_are_not_used_up_by_earlier_transient_failures() {
        let (base, paths) = task_segment_server(|seq, n| match (seq, n) {
            (4, 1 | 2) => Some(503),
            (4, _) => Some(404),
            _ => None,
        });
        let h = start_session(&format!("{base}/live/playlist.m3u8"));
        let segs = segs_until_seq5(&paths, GUARD);
        h.ctx.cancel();
        assert!(segs.contains(&5), "seq 5 was never requested: {segs:?}");
        assert_eq!(
            segs.iter().filter(|&&s| s == 4).count(),
            5,
            "503, 503, 404 + two 404 retries: {segs:?}"
        );
    }

    /// Finding 4: a 404 that does not heal is a gap after the two retries — three requests,
    /// then the next segment — never a whole-TD retry. Fails with the 404 on the whole-TD
    /// transient path: ten requests over the TD of 10 s (`[3, 4 ×10, 5]`).
    #[test]
    fn t25_a_404_that_stays_is_a_gap_after_two_retries() {
        let (base, paths) = task_segment_server(|seq, _| (seq == 4).then_some(404));
        let h = start_session(&format!("{base}/live/playlist.m3u8"));
        let segs = segs_until_seq5(&paths, GUARD);
        h.ctx.cancel();
        assert!(segs.contains(&5), "seq 5 was never requested: {segs:?}");
        assert_eq!(
            segs.iter().filter(|&&s| s == 4).count(),
            3,
            "404 ×3, then the gap: {segs:?}"
        );
    }
}

#[cfg(test)]
mod started_tests {
    //! The click rule's pure part (M3b commit 5): `Shared::write_state` sends `Started` on the
    //! first `Playing` of a session and never again until `begin_session`, and only for a
    //! write from the live session (`/code-review` finding 1, 2026-09-23). Each test names
    //! what makes it fail.
    use std::sync::mpsc::Receiver;

    use super::*;

    fn shared() -> (Shared, Receiver<EngineEvent>) {
        let (tx, rx) = mpsc::channel();
        let s = Shared {
            state: Arc::new(Mutex::new(PlaybackState::Idle)),
            events: tx,
            gains: EqGains::default(),
            paused: Arc::new(AtomicBool::new(false)),
            open_generation: Arc::new(AtomicU64::new(0)),
            output_pending: Arc::new(AtomicBool::new(false)),
            session: Arc::new(Mutex::new(Session::default())),
        };
        (s, rx)
    }

    /// A decode thread's handle on the session `generation`, as `Engine::play` builds it.
    fn ctx(s: &Shared, generation: u64) -> SessionCtx {
        SessionCtx {
            cancel: Arc::new(AtomicBool::new(false)),
            download: Arc::new(Mutex::new(None)),
            ring: Arc::new(Mutex::new(None)),
            backoff: Arc::new(Mutex::new(Backoff::default())),
            reconnect_count: Arc::new(AtomicU64::new(0)),
            generation,
            clock: Arc::new(BuildClock::new(BuildBounds::for_prefetch(
                stream::prefetch_bytes(None),
            ))),
            player: Arc::new(Mutex::new(None)),
            volume: Arc::new(AtomicU32::new(1.0_f32.to_bits())),
            output: Arc::new(Mutex::new(None)),
            restart: Arc::new(AtomicBool::new(false)),
            attached: Arc::new(AtomicU64::new(0)),
            shared: s.clone(),
        }
    }

    fn drive(s: &Shared, states: &[PlaybackState]) {
        for st in states {
            s.set_state(st.clone());
        }
    }

    fn started_ids(rx: &Receiver<EngineEvent>) -> Vec<String> {
        let mut ids = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let EngineEvent::Started { station_id } = ev {
                ids.push(station_id);
            }
        }
        ids
    }

    use PlaybackState::{Buffering, Connecting, Paused, Playing, Reconnecting};

    /// A `StreamInfo` as the decode thread emits it, tagged by `station_name` for the reader.
    fn info(tag: &str) -> EngineEvent {
        EngineEvent::StreamInfo(StreamInfo {
            content_type: None,
            bitrate_kbps: None,
            station_name: Some(tag.into()),
            sample_rate: 48_000,
            channels: 2,
        })
    }

    /// Every `StreamInfo` and `Metadata` on the channel, as `info:<tag>` and `title:<title>`.
    fn session_events(rx: &Receiver<EngineEvent>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                EngineEvent::StreamInfo(i) => {
                    out.push(format!("info:{}", i.station_name.unwrap_or_default()));
                }
                EngineEvent::Metadata(m) => {
                    out.push(format!("title:{}", m.title.unwrap_or_default()));
                }
                _ => {}
            }
        }
        out
    }

    /// Review 2, G2 (finding 2): a session event from a session that is over never reaches the
    /// channel — decided under the session lock, as a state write is. Deterministic: the
    /// interleaving the finding names (a cancel between F2's check and the emit) leaves the
    /// decode thread emitting with a generation that is no longer live, and that is what is
    /// driven here, for `StreamInfo` and for the ICY title callback. Session 1's events after
    /// session 2 began, and session 2's after its own cancel with no successor (a Stop), are
    /// dropped; session 2's while live land. Fails with the generation check removed from
    /// `emit_from` — `SessionCtx::emit` and `title_sink` as pass-throughs to an ungated
    /// `Shared::emit`: `["info:A", "title:A"]` on the channel. (F2's session test passes with
    /// its `cancelled()` check removed — the gate alone covers it.)
    #[test]
    fn g2_a_stale_session_emits_nothing() {
        let (s, rx) = shared();
        let a = ctx(&s, s.begin_session("u1".into(), false));
        let mut a_title = title_sink(&a);
        let b = ctx(&s, s.begin_session("u2".into(), false));
        let mut b_title = title_sink(&b);

        a.emit(info("A"));
        a_title("A".into());
        assert_eq!(
            session_events(&rx),
            Vec::<String>::new(),
            "session 1 is over"
        );

        b.emit(info("B"));
        b_title("B".into());
        assert_eq!(
            session_events(&rx),
            ["info:B", "title:B"],
            "session 2 is live"
        );

        b.cancel();
        b.emit(info("B2"));
        b_title("B2".into());
        assert_eq!(
            session_events(&rx),
            Vec::<String>::new(),
            "session 2 was stopped"
        );
    }

    /// Fails if the flag is missing (four `Started`), or if the decision looks at the previous
    /// state instead of the flag (a resume or a reconnect's `Playing` would count).
    #[test]
    fn started_fires_once_per_session_whatever_the_route_back_to_playing() {
        let (s, rx) = shared();
        s.begin_session("u1".into(), false);
        drive(&s, &[Connecting, Buffering, Playing]);
        assert_eq!(started_ids(&rx), vec!["u1"]);
        drive(&s, &[Buffering, Playing]); // an underrun's refill
        drive(&s, &[Paused, Playing]); // a resume
        drive(&s, &[Reconnecting { attempt: 1 }, Buffering, Playing]); // a reconnect
        assert_eq!(started_ids(&rx), Vec::<String>::new());
    }

    /// Fails if `begin_session` skips the reset when the id is unchanged.
    #[test]
    fn a_second_play_for_the_same_station_starts_again() {
        let (s, rx) = shared();
        s.begin_session("u1".into(), false);
        drive(&s, &[Connecting, Buffering, Playing, Paused]);
        assert_eq!(started_ids(&rx), vec!["u1"]);
        s.begin_session("u1".into(), false);
        drive(&s, &[Connecting, Buffering, Playing]);
        assert_eq!(started_ids(&rx), vec!["u1"]);
    }

    /// Fails if `Reconnecting` anywhere in the history suppresses the click.
    #[test]
    fn a_session_that_reconnected_before_ever_playing_starts_on_its_first_playing() {
        let (s, rx) = shared();
        s.begin_session("u1".into(), false);
        drive(
            &s,
            &[Connecting, Reconnecting { attempt: 1 }, Buffering, Playing],
        );
        assert_eq!(started_ids(&rx), vec!["u1"]);
    }

    /// Fails if `Paused → Playing` is excluded categorically, or if `Started` is sent before
    /// `State(Playing)`.
    #[test]
    fn paused_while_buffering_starts_on_resume() {
        let (s, rx) = shared();
        s.begin_session("u1".into(), false);
        drive(&s, &[Connecting, Buffering, Paused, Playing]);
        let events: Vec<EngineEvent> = rx.try_iter().collect();
        let playing_at = events
            .iter()
            .position(|e| matches!(e, EngineEvent::State(Playing)))
            .expect("State(Playing)");
        let started_at = events
            .iter()
            .position(|e| matches!(e, EngineEvent::Started { .. }))
            .expect("one Started");
        assert!(started_at > playing_at, "Started after State(Playing)");
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, EngineEvent::Started { .. }))
                .count(),
            1
        );
    }

    /// F6b, the invariant's write: an attach on an output that is not the one open now writes
    /// `Buffering` and sends no `Started`; on the open output it writes `Playing` and `Started`;
    /// and the owner's `SessionBuffering` demotes `Playing` and nothing else. **Fails if**
    /// `write_attached` writes `Playing` whatever the open generation (a click and a recent for a
    /// station nobody hears), if generation 0 ("no output open") is taken for a match with an
    /// unattached session, or if `hold_buffering` overwrites `Paused`.
    #[test]
    fn an_attach_writes_playing_only_on_the_open_output() {
        let (s, rx) = shared();
        let generation = s.begin_session("u1".into(), false);
        drive(&s, &[Connecting, Buffering]);
        s.open_generation.store(0, Ordering::Relaxed);
        s.write_attached(generation, 1);
        s.open_generation.store(2, Ordering::Relaxed);
        s.write_attached(generation, 1);
        assert_eq!(s.state(), Buffering);
        assert!(
            started_ids(&rx).is_empty(),
            "Started for an output not open"
        );
        s.write_attached(generation, 2);
        assert_eq!(s.state(), Playing);
        assert_eq!(started_ids(&rx), vec!["u1".to_string()]);
        s.hold_buffering();
        assert_eq!(s.state(), Buffering);
        drive(&s, &[Paused]);
        s.hold_buffering();
        assert_eq!(s.state(), Paused);
        // A stale session's attach writes nothing.
        s.write_attached(generation + 1, 2);
        assert_eq!(s.state(), Paused);
    }

    /// Merge B, B1: `Paused` holds against the session's own writes and nothing else. **What it
    /// pins:** with `paused` up, a session's `Buffering`, `Playing`, `Reconnecting` and its
    /// attach's `Playing` all land as `Paused`, with no `Started`; its `Error` lands (a failed
    /// session must say so), and so does the engine thread's own `Connecting`. **Fails if** the
    /// hold is dropped for any of the three, covers `Error`, or applies to a write that carries no
    /// generation (mutation: no `from.is_some()` in the hold: a new play's `Connecting` or a
    /// Stop's `Idle` swallowed).
    #[test]
    fn paused_holds_against_the_sessions_writes_but_not_its_error() {
        let (s, rx) = shared();
        let c = ctx(&s, s.begin_session("u1".into(), false));
        s.open_generation.store(1, Ordering::Relaxed);
        s.set_state(Connecting);
        s.paused.store(true, Ordering::Relaxed);
        for w in [Buffering, Playing, Reconnecting { attempt: 1 }] {
            c.set_state(w.clone());
            assert_eq!(s.state(), Paused, "{w:?} landed under a pause");
        }
        s.write_attached(c.generation, 1);
        assert_eq!(s.state(), Paused);
        assert!(started_ids(&rx).is_empty(), "Started under a pause");
        let error = PlaybackState::Error {
            code: ErrorCode::Network,
            message: "gone".into(),
        };
        c.set_state(error.clone());
        assert_eq!(s.state(), error);
        s.set_state(Connecting);
        assert_eq!(s.state(), Connecting);
        s.set_state(Buffering);
        assert_eq!(s.state(), Buffering);
    }

    /// Fails if the setter's no-op return is bypassed for the flag check (a second `State`
    /// or `Started` for the same state).
    #[test]
    fn a_repeated_playing_is_a_no_op() {
        let (s, rx) = shared();
        s.begin_session("u1".into(), false);
        drive(&s, &[Playing, Playing]);
        let events: Vec<EngineEvent> = rx.try_iter().collect();
        assert_eq!(events.len(), 2, "one State and one Started: {events:?}");
    }

    /// `/code-review` finding 1: the engine thread's `cancel` + `begin_session`
    /// can run between a decode thread's cancel check and its write. Modelled from the
    /// writer's side — its check passed, so the write reaches `Shared` — with the next session
    /// already begun. Fails if the write is gated on a flag read before the lock (the code
    /// before this test: the stale `Playing` lands, `Started { "u2" }` goes out for a station
    /// that has not opened, and the real first `Playing` then sends nothing), or if
    /// `begin_session` does not move the generation.
    #[test]
    fn a_stale_sessions_playing_cannot_take_the_new_sessions_started() {
        let (s, rx) = shared();
        let stale = ctx(&s, s.begin_session("u1".into(), false));
        stale.set_state(Connecting);
        let live = ctx(&s, s.begin_session("u2".into(), false));
        s.set_state(Connecting); // the engine thread, as `play` does
        stale.set_state(Playing); // the race: its cancel check passed before `begin_session`
        assert_eq!(s.state(), Connecting, "the stale write is dropped");
        assert_eq!(started_ids(&rx), Vec::<String>::new());
        live.set_state(Buffering);
        live.set_state(Playing);
        assert_eq!(started_ids(&rx), vec!["u2"]);
    }

    /// A session that ended with no successor (`stop`: cancel, then the engine's `Idle`): its
    /// late write is dropped too. Fails if only `begin_session` moves the generation.
    #[test]
    fn a_cancelled_sessions_write_is_dropped_before_any_successor() {
        let (s, rx) = shared();
        let old = ctx(&s, s.begin_session("u1".into(), false));
        old.set_state(Connecting);
        old.cancel();
        s.set_state(PlaybackState::Idle);
        old.set_state(Playing);
        assert_eq!(s.state(), PlaybackState::Idle, "the late write is dropped");
        assert_eq!(started_ids(&rx), Vec::<String>::new());
    }
}

#[cfg(test)]
mod tick_tests {
    use super::*;

    const CAP: usize = 1000;
    // Comfortably above the 75% resume threshold at CAP = 1000.
    const REFILLED: usize = 800;
    // Stand-in for watchdog_ticks(), which is 150 at the default retry_timeout.
    const WD: u32 = 150;

    /// F1 instrument 7d: in `Playing`, the stall warning comes exactly at the threshold and not
    /// one tick before. **Fails if** the comparison is off by one or the threshold is ignored.
    #[test]
    fn output_stall_warns_at_the_threshold_in_playing() {
        let n = OUTPUT_STALL_TICKS;
        assert_eq!(
            output_stall(&PlaybackState::Playing, n - 1, n, false),
            StallAction::None
        );
        assert_eq!(
            output_stall(&PlaybackState::Playing, n, n, false),
            StallAction::Warn
        );
    }

    /// F1 instrument 7d: no state but `Playing` warns, even at ten times the threshold —
    /// `Paused` and `Buffering` stop pulling the ring by design, the others have none pulled.
    /// **Fails if** the gate admits any of them.
    #[test]
    fn output_stall_never_warns_outside_playing() {
        let n = OUTPUT_STALL_TICKS;
        for state in [
            PlaybackState::Paused,
            PlaybackState::Buffering,
            PlaybackState::Idle,
            PlaybackState::Connecting,
            PlaybackState::Reconnecting { attempt: 1 },
        ] {
            assert_eq!(
                output_stall(&state, n * 10, n, false),
                StallAction::None,
                "{state:?}"
            );
        }
    }

    /// F1 instrument 7d: warned, nothing more while the output stays stalled, whatever the
    /// state; `Resumed` once it pulls again; then a new stall can warn. **Fails if** the latch
    /// repeats the WARN, never clears, or reports a resume without progress.
    #[test]
    fn output_stall_warns_once_then_resumes_then_can_warn_again() {
        let n = OUTPUT_STALL_TICKS;
        assert_eq!(
            output_stall(&PlaybackState::Playing, n + 1, n, true),
            StallAction::None
        );
        assert_eq!(
            output_stall(&PlaybackState::Paused, n * 3, n, true),
            StallAction::None
        );
        assert_eq!(
            output_stall(&PlaybackState::Playing, 0, n, true),
            StallAction::Resumed
        );
        assert_eq!(
            output_stall(&PlaybackState::Playing, n, n, false),
            StallAction::Warn
        );
    }

    /// 7d's reopen latch (0.1.2, decision 5): the first WARN of an episode reopens; a WARN while
    /// latched does not; progress ends the episode, and the next WARN reopens again. **Fails if**
    /// the latch is dropped (a reopen per WARN, the loop on a dead system), never clears (one
    /// reopen for the app's life), or a reopen follows progress.
    #[test]
    fn a_stall_reopens_once_per_episode() {
        assert_eq!(stall_reopen(StallAction::Warn, false, false), (true, true));
        assert_eq!(stall_reopen(StallAction::Warn, false, true), (false, true));
        assert_eq!(stall_reopen(StallAction::None, false, true), (false, true));
        assert_eq!(stall_reopen(StallAction::None, true, true), (false, false));
        assert_eq!(
            stall_reopen(StallAction::Resumed, true, true),
            (false, false)
        );
        assert_eq!(stall_reopen(StallAction::Warn, false, false), (true, true));
        assert_eq!(
            stall_reopen(StallAction::None, false, false),
            (false, false)
        );
    }

    /// M5e1 commits 1 and 2, the close's decision: per state and session, with the output open
    /// or not, just before the limit and at it. Closable (an open output with no session, one in
    /// `Idle` / `Error`, or a `Paused` one) keeps its start and, at the limit, releases (a
    /// `Paused` session: releases and parks); everything else keeps the output and restarts the
    /// count. **Fails if** the comparison is off at the limit, a playing or connecting session is
    /// closable, `Paused` releases without parking (or an ended session parks), a closed output
    /// is released again, or a non-closable tick does not restart the count.
    #[test]
    fn output_close_releases_at_the_limit_only_when_nothing_can_use_the_output() {
        let limit = OUTPUT_IDLE_CLOSE;
        let t0 = Instant::now();
        let just_before = t0 + limit.saturating_sub(Duration::from_millis(1));
        let error = PlaybackState::Error {
            code: ErrorCode::Network,
            message: String::new(),
        };
        // (state, session, the close at the limit with the output open; `None`: not closable)
        let rows = [
            (PlaybackState::Idle, false, Some(Close::Release)),
            (error.clone(), false, Some(Close::Release)),
            (error, true, Some(Close::Release)),
            (PlaybackState::Paused, true, Some(Close::ReleaseAndPark)),
            (PlaybackState::Connecting, true, None),
            (PlaybackState::Buffering, true, None),
            (PlaybackState::Playing, true, None),
            (PlaybackState::Reconnecting { attempt: 1 }, true, None),
        ];
        for (state, has_session, closes) in rows {
            for has_output in [false, true] {
                let row = format!("{state:?} session={has_session} output={has_output}");
                let close = closes.filter(|_| has_output);
                let first = output_close(&state, has_session, has_output, None, t0, limit);
                let start = close.map(|_| t0);
                assert_eq!(first, (Close::Keep, start), "{row}, first tick");
                assert_eq!(
                    output_close(&state, has_session, has_output, start, just_before, limit),
                    (Close::Keep, start),
                    "{row}, just before the limit"
                );
                let at = output_close(&state, has_session, has_output, start, t0 + limit, limit);
                let expected = (close.unwrap_or(Close::Keep), None);
                assert_eq!(at, expected, "{row}, at the limit");
            }
        }
        // A tick that is not closable restarts the count.
        assert_eq!(
            output_close(
                &PlaybackState::Playing,
                true,
                true,
                Some(t0),
                t0 + limit,
                limit
            ),
            (Close::Keep, None)
        );
    }

    /// M5e1 commit 3, the toggle per state (all seven); since merge B (D2) an in-flight state
    /// pauses, as the transport's button does. **Fails if** any state maps to another action: an
    /// in-flight state ignored (the unfixed toggle), `Idle` or `Error` acting with no session, or
    /// `Playing` / `Paused` swapped.
    #[test]
    fn toggle_action_pauses_what_is_under_way_resumes_paused_and_ignores_the_rest() {
        let rows = [
            (PlaybackState::Idle, Toggle::Ignore),
            (PlaybackState::Connecting, Toggle::Pause),
            (PlaybackState::Buffering, Toggle::Pause),
            (PlaybackState::Playing, Toggle::Pause),
            (PlaybackState::Paused, Toggle::Resume),
            (PlaybackState::Reconnecting { attempt: 2 }, Toggle::Pause),
            (
                PlaybackState::Error {
                    code: ErrorCode::Network,
                    message: String::new(),
                },
                Toggle::Ignore,
            ),
        ];
        for (state, expected) in rows {
            assert_eq!(toggle_action(&state), expected, "{state:?}");
        }
    }

    /// No action: what `watch_ticks` returns for a stretch that logs nothing.
    const QUIET: [StallAction; 0] = [];

    /// Drives `watch` through `ticks` ticks of `state` with the ring's `pulled` counter at
    /// `pulled` (standing still), collecting every action that is not `None`.
    fn watch_ticks(
        watch: &mut OutputWatch,
        state: &PlaybackState,
        pulled: u64,
        ticks: u32,
    ) -> Vec<StallAction> {
        (0..ticks)
            .map(|_| watch.tick(state, pulled, OUTPUT_STALL_TICKS))
            .filter(|a| *a != StallAction::None)
            .collect()
    }

    /// F1 instrument 7d, review finding 2026-10-27: a pause longer than the threshold, then
    /// Resume. rodio's `Pausable` does not pull the ring while paused, and the engine ticks right
    /// after the Resume command, before the callback has strided once. **What it pins:** the
    /// stall count runs only over consecutive `Playing` ticks, so the first `Playing` tick after
    /// the pause, with `pulled` not yet moved, writes nothing; a real stall after it still
    /// warns at the threshold. **Fails if** the count carries the paused ticks into `Playing`
    /// (the unfixed code: a false "output may be gone" WARN on every such resume).
    #[test]
    fn output_watch_a_long_pause_then_resume_does_not_warn() {
        let n = OUTPUT_STALL_TICKS;
        let mut w = OutputWatch::new(100);
        assert_eq!(watch_ticks(&mut w, &PlaybackState::Playing, 100, 1), QUIET);
        assert_eq!(
            watch_ticks(&mut w, &PlaybackState::Paused, 100, n * 2),
            QUIET
        );
        assert_eq!(
            watch_ticks(&mut w, &PlaybackState::Playing, 100, n - 1),
            QUIET,
            "warned within n - 1 Playing ticks of a resume"
        );
        assert_eq!(
            watch_ticks(&mut w, &PlaybackState::Playing, 100, 1),
            vec![StallAction::Warn],
            "a real stall after the resume must still warn at n"
        );
    }

    /// F1 instrument 7d: the same edge from `Buffering`, which pauses the player for its dwell
    /// (longer than the threshold after an underrun burst). **What it pins:** `Buffering` ticks
    /// do not count toward the stall, so `Buffering` ≥ threshold then `Playing` writes nothing
    /// on the first `Playing` tick. **Fails if** non-`Playing` ticks feed the count.
    #[test]
    fn output_watch_a_long_buffering_then_playing_does_not_warn() {
        let n = OUTPUT_STALL_TICKS;
        let mut w = OutputWatch::new(7);
        assert_eq!(
            watch_ticks(&mut w, &PlaybackState::Buffering, 7, n * 2),
            QUIET
        );
        assert_eq!(
            watch_ticks(&mut w, &PlaybackState::Playing, 7, n - 1),
            QUIET
        );
    }

    /// F1 instrument 7d: warned, then paused and resumed while the output is still dead (the
    /// device gone, the user tries pause/play). **What it pins:** "output resumed" means
    /// `pulled` advanced, never that a pause cleared the count: no `Resumed` and no second WARN
    /// through the pause and the dead resume; `Resumed` once `pulled` moves. **Fails if** a
    /// non-`Playing` tick zeroes the count while warned (a naive fix for the pause edge: it
    /// logs a false "output resumed" on the first paused tick).
    #[test]
    fn output_watch_warn_pause_resume_still_dead_logs_no_resume() {
        let n = OUTPUT_STALL_TICKS;
        let mut w = OutputWatch::new(0);
        assert_eq!(
            watch_ticks(&mut w, &PlaybackState::Playing, 0, n),
            vec![StallAction::Warn]
        );
        assert_eq!(watch_ticks(&mut w, &PlaybackState::Paused, 0, n * 2), QUIET);
        assert_eq!(
            watch_ticks(&mut w, &PlaybackState::Playing, 0, n * 3),
            QUIET
        );
        assert_eq!(
            watch_ticks(&mut w, &PlaybackState::Playing, 1024, 1),
            vec![StallAction::Resumed]
        );
    }

    /// Baseline inputs: only `capacity` set. Each test overrides the two or three fields it
    /// actually cares about, which is the point of the struct.
    fn ti() -> TickInputs {
        TickInputs {
            capacity: CAP,
            dwell: DWELL_TICKS,
            watchdog_ticks: WD,
            ..Default::default()
        }
    }

    #[test]
    fn no_new_underrun_is_a_no_op() {
        let out = decide_tick(&PlaybackState::Playing, ti());
        assert_eq!(
            out,
            TickOutcome {
                transition: None,
                reset_backoff: false
            }
        );
    }

    #[test]
    fn new_underrun_while_playing_pauses_and_buffers() {
        let out = decide_tick(
            &PlaybackState::Playing,
            TickInputs {
                new_underrun: true,
                fill: 100,
                ..ti()
            },
        );
        assert_eq!(out.transition, Some(Transition::PauseAndBuffer));
    }

    #[test]
    fn new_underrun_while_playing_pauses_even_if_ring_already_refilled() {
        // Replaces the old both_conditions_can_fire_in_the_same_tick, which asserted the
        // opposite. See decide_tick's doc comment for why that behaviour was wrong.
        let out = decide_tick(
            &PlaybackState::Playing,
            TickInputs {
                new_underrun: true,
                fill: CAP,
                ready_ticks: 100,
                ..ti()
            },
        );
        assert_eq!(out.transition, Some(Transition::PauseAndBuffer));
    }

    #[test]
    fn new_underrun_while_buffering_is_not_repeated() {
        let out = decide_tick(
            &PlaybackState::Buffering,
            TickInputs {
                new_underrun: true,
                fill: 100,
                ..ti()
            },
        );
        assert_eq!(out.transition, None);
    }

    #[test]
    fn buffering_refilled_and_dwelled_resumes_playing() {
        let out = decide_tick(
            &PlaybackState::Buffering,
            TickInputs {
                fill: REFILLED,
                ready_ticks: DWELL_TICKS,
                ..ti()
            },
        );
        assert_eq!(out.transition, Some(Transition::ResumePlaying));
    }

    /// F6b (OCR finding 4): a refilled, dwelled ring does not resume to `Playing` while the
    /// session is not attached to the open output; a paused one still settles to `Paused`, and
    /// the watchdog still runs (a session stalled before its attach is failed, unlike one held
    /// by `output_switching`). **Fails if** `unattached` is not read (`ResumePlaying`), or if it
    /// returns before the watchdog (mutation: fold it into the `output_switching` hold: no
    /// `FailSession`).
    #[test]
    fn buffering_refilled_and_dwelled_holds_while_unattached() {
        let refilled = TickInputs {
            fill: REFILLED,
            ready_ticks: DWELL_TICKS,
            unattached: true,
            ..ti()
        };
        assert_eq!(
            decide_tick(&PlaybackState::Buffering, refilled).transition,
            None
        );
        assert_eq!(
            decide_tick(
                &PlaybackState::Buffering,
                TickInputs {
                    user_paused: true,
                    ..refilled
                }
            )
            .transition,
            Some(Transition::ResumePaused)
        );
        assert_eq!(
            decide_tick(
                &PlaybackState::Buffering,
                TickInputs {
                    ticks_since_progress: WD,
                    ..refilled
                }
            )
            .transition,
            Some(Transition::FailSession)
        );
    }

    #[test]
    fn buffering_refilled_but_not_dwelled_enough_stays_buffering() {
        let out = decide_tick(
            &PlaybackState::Buffering,
            TickInputs {
                fill: REFILLED,
                ready_ticks: DWELL_TICKS - 1,
                ..ti()
            },
        );
        assert_eq!(out.transition, None);
    }

    #[test]
    fn buffering_refilled_and_dwelled_but_new_underrun_stays_buffering() {
        let out = decide_tick(
            &PlaybackState::Buffering,
            TickInputs {
                new_underrun: true,
                fill: REFILLED,
                ready_ticks: DWELL_TICKS,
                ..ti()
            },
        );
        assert_eq!(out.transition, None);
    }

    #[test]
    fn buffering_refilled_and_dwelled_resumes_paused_if_user_paused() {
        let out = decide_tick(
            &PlaybackState::Buffering,
            TickInputs {
                fill: REFILLED,
                user_paused: true,
                ready_ticks: DWELL_TICKS,
                ..ti()
            },
        );
        assert_eq!(out.transition, Some(Transition::ResumePaused));
    }

    #[test]
    fn user_paused_while_playing_suppresses_pause_on_new_underrun() {
        let out = decide_tick(
            &PlaybackState::Playing,
            TickInputs {
                new_underrun: true,
                fill: 100,
                user_paused: true,
                ..ti()
            },
        );
        assert_eq!(out.transition, None);
    }

    #[test]
    fn unstable_connection_requires_longer_dwell() {
        let out = decide_tick(
            &PlaybackState::Buffering,
            TickInputs {
                fill: REFILLED,
                ready_ticks: DWELL_TICKS,
                dwell: DWELL_TICKS_UNSTABLE,
                ..ti()
            },
        );
        assert_eq!(out.transition, None);

        let out = decide_tick(
            &PlaybackState::Buffering,
            TickInputs {
                fill: REFILLED,
                ready_ticks: DWELL_TICKS_UNSTABLE,
                dwell: DWELL_TICKS_UNSTABLE,
                ..ti()
            },
        );
        assert_eq!(out.transition, Some(Transition::ResumePlaying));
    }

    #[test]
    fn stability_resets_backoff_regardless_of_transition() {
        let out = decide_tick(
            &PlaybackState::Playing,
            TickInputs {
                stable: true,
                ..ti()
            },
        );
        assert!(out.reset_backoff);
        assert_eq!(out.transition, None);

        let out = decide_tick(
            &PlaybackState::Playing,
            TickInputs {
                new_underrun: true,
                stable: true,
                ..ti()
            },
        );
        assert!(out.reset_backoff);
        assert_eq!(out.transition, Some(Transition::PauseAndBuffer));
    }

    #[test]
    fn select_dwell_at_panic_boundary() {
        assert_eq!(select_dwell(0), DWELL_TICKS);
        assert_eq!(select_dwell(UNDERRUN_PANIC_COUNT - 1), DWELL_TICKS);
        assert_eq!(select_dwell(UNDERRUN_PANIC_COUNT), DWELL_TICKS_UNSTABLE);
        assert_eq!(select_dwell(UNDERRUN_PANIC_COUNT + 1), DWELL_TICKS_UNSTABLE);
    }

    #[test]
    fn latched_dwell_survives_prune_mid_wait() {
        // The measured regression: a wait entered with 3 recent underruns selected 40 ticks,
        // then an underrun aged out of the window mid-wait, recent_underruns fell to 2, and
        // the dwell collapsed to 10 — resuming at ready_ticks 11 instead of 40.
        let mut latched = None;
        assert_eq!(
            dwell_for_tick(&mut latched, true, UNDERRUN_PANIC_COUNT),
            DWELL_TICKS_UNSTABLE
        );
        for _ in 0..50 {
            assert_eq!(
                dwell_for_tick(&mut latched, true, UNDERRUN_PANIC_COUNT - 1),
                DWELL_TICKS_UNSTABLE,
                "a prune mid-wait must not shorten the latched dwell"
            );
        }
    }

    #[test]
    fn latch_clears_on_leaving_buffering() {
        let mut latched = None;
        assert_eq!(
            dwell_for_tick(&mut latched, true, UNDERRUN_PANIC_COUNT),
            DWELL_TICKS_UNSTABLE
        );
        // Resumed: not buffering, so the latch drops.
        dwell_for_tick(&mut latched, false, UNDERRUN_PANIC_COUNT);
        assert_eq!(latched, None);
        // A later, calmer wait gets its own selection rather than inheriting the old one.
        assert_eq!(dwell_for_tick(&mut latched, true, 0), DWELL_TICKS);
    }

    #[test]
    fn no_progress_while_buffering_fails_session_at_threshold() {
        let out = decide_tick(
            &PlaybackState::Buffering,
            TickInputs {
                ticks_since_progress: WD,
                ..ti()
            },
        );
        assert_eq!(out.transition, Some(Transition::FailSession));
    }

    #[test]
    fn no_progress_while_buffering_below_threshold_does_not_fail() {
        let out = decide_tick(
            &PlaybackState::Buffering,
            TickInputs {
                ticks_since_progress: WD - 1,
                ..ti()
            },
        );
        assert_eq!(out.transition, None);
    }

    #[test]
    fn paused_with_full_ring_never_fails_session() {
        // A paused session stops pulling, so the ring fills and the decode thread parks on a
        // full ring: `pushed` stops advancing on a perfectly healthy connection. A pause is
        // unbounded, so this must be an exemption, not a longer threshold.
        let out = decide_tick(
            &PlaybackState::Buffering,
            TickInputs {
                user_paused: true,
                fill: CAP,
                ticks_since_progress: WD * 10,
                ..ti()
            },
        );
        assert_ne!(out.transition, Some(Transition::FailSession));
    }

    // ---- Defect B: the build bound ----

    // Review fixes F1: the rule's truth table, on durations as `Engine::tick` reads them from
    // the decode thread's stamps. Each boundary is a pair of rows; each row names the mutation
    // that fails it.

    const S: fn(u64) -> Duration = Duration::from_secs;
    const MS: fn(u64) -> Duration = Duration::from_millis;

    fn bounds() -> BuildBounds {
        BuildBounds {
            format: S(20),
            starved: S(5),
            no_bytes: S(60),
        }
    }

    /// A build `since_start` in, with its first byte `since_first_byte` ago, the longest gap
    /// and the completed reconnects given.
    fn building(
        since_start: Duration,
        since_first_byte: Option<Duration>,
        longest_gap: Duration,
        reconnects: u64,
    ) -> TickInputs {
        TickInputs {
            build: Some(BuildInputs {
                since_start,
                since_first_byte,
                longest_gap,
                reconnects,
                bounds: bounds(),
            }),
            ..ti()
        }
    }

    fn decide(inputs: TickInputs) -> Option<Transition> {
        decide_tick(&PlaybackState::Connecting, inputs).transition
    }

    /// Before the first byte, only the no-bytes bound: at it → `NoBytes`; 1 ms before → none.
    /// Fails on `>` for `>=`, or on the bound counted from anything but the build's start.
    #[test]
    fn no_bytes_fires_at_its_bound_and_not_before() {
        assert_eq!(
            decide(building(S(60), None, S(0), 0)),
            Some(Transition::FailBuild(BuildCause::NoBytes))
        );
        assert_eq!(
            decide(building(S(60).checked_sub(MS(1)).unwrap(), None, S(0), 0)),
            None
        );
    }

    /// Before the first byte the format bound does not run, however long the build: the
    /// prefetch is not the format's time (finding 2). Fails if the format bound is read from
    /// the build's start.
    #[test]
    fn nothing_but_no_bytes_runs_before_the_first_byte() {
        assert_eq!(decide(building(S(59), None, S(0), 3)), None);
    }

    /// No-bytes is always the network, even with reconnects and no gap. Fails if the cause is
    /// shared with the format arm.
    #[test]
    fn no_bytes_is_never_the_format() {
        assert_eq!(
            decide(building(S(61), None, S(0), 0)),
            Some(Transition::FailBuild(BuildCause::NoBytes))
        );
    }

    /// From the first byte, the format bound: at it with bytes flowing → `Format`; 1 ms
    /// before → none. Fails on `>` for `>=`, or on the bound counted from the build's start
    /// (these rows start 30 s in: that reading fires in the second).
    #[test]
    fn format_fires_at_its_bound_from_the_first_byte_and_not_before() {
        assert_eq!(
            decide(building(S(50), Some(S(20)), MS(200), 0)),
            Some(Transition::FailBuild(BuildCause::Format))
        );
        assert_eq!(
            decide(building(
                S(50),
                Some(S(20).checked_sub(MS(1)).unwrap()),
                MS(200),
                0
            )),
            None
        );
    }

    /// At the format bound, a gap of `starved` → `Starved`; 1 ms below → `Format`. Fails on
    /// `>` for `>=`, or with the gap dropped from the rule.
    #[test]
    fn a_gap_of_starved_is_the_network() {
        assert_eq!(
            decide(building(S(20), Some(S(20)), S(5), 0)),
            Some(Transition::FailBuild(BuildCause::Starved))
        );
        assert_eq!(
            decide(building(
                S(20),
                Some(S(20)),
                S(5).checked_sub(MS(1)).unwrap(),
                0
            )),
            Some(Transition::FailBuild(BuildCause::Format))
        );
    }

    /// A completed internal reconnect is the network with no gap (T-B1c's re-feed). Fails with
    /// the reconnect clause dropped.
    #[test]
    fn a_completed_reconnect_is_the_network() {
        assert_eq!(
            decide(building(S(20), Some(S(20)), S(0), 1)),
            Some(Transition::FailBuild(BuildCause::Starved))
        );
    }

    /// `Engine::tick` hands over the longest gap with the open one included, so a stall that
    /// is still open at the bound and one that resumed just before it read alike: here the
    /// rule sees the longest gap whatever its origin — `BuildClock::inputs` takes the max,
    /// pinned in `build::tests`. Fails with the gap clause dropped from the rule, or if the
    /// rule reads only a gap below `starved`.
    #[test]
    fn a_stall_that_resumed_before_the_bound_is_the_network() {
        assert_eq!(
            decide(building(S(22), Some(S(20)), S(10), 0)),
            Some(Transition::FailBuild(BuildCause::Starved))
        );
    }

    /// A pause during `Connecting` sets `Paused` while the decode thread is still building;
    /// the build is no less stuck. Fails with the arm placed after the `user_paused` arm, which
    /// returns first.
    #[test]
    fn build_bound_fires_while_user_paused() {
        let out = decide_tick(
            &PlaybackState::Paused,
            TickInputs {
                user_paused: true,
                ..building(S(20), Some(S(20)), S(0), 0)
            },
        );
        assert_eq!(
            out.transition,
            Some(Transition::FailBuild(BuildCause::Format))
        );
    }

    /// Only a build is bounded: with `build` `None` the ring's arms decide.
    #[test]
    fn build_bound_does_not_fire_without_a_build() {
        assert_eq!(decide(ti()), None);
    }

    /// The outcome the decode thread names: the format is terminal only before audio, the two
    /// network causes never; the messages carry the bound and the cause. Fails on a terminal
    /// network cause, or the format's message changed (acceptance X1 reads it on the page).
    #[test]
    fn the_bound_outcomes() {
        let build = |gap: Duration, reconnects: u64| BuildInputs {
            since_start: S(25),
            since_first_byte: Some(S(20)),
            longest_gap: gap,
            reconnects,
            bounds: bounds(),
        };
        let (code, message, terminal) = build_bound_cause(
            BuildCause::Format,
            &build(S(0), 0),
            Some("audio/aac"),
            false,
        );
        assert_eq!(
            (code, message.as_str(), terminal),
            (
                ErrorCode::UnsupportedFormat,
                "no decodable audio in the first 20 s of the stream (audio/aac)",
                true
            )
        );
        assert!(!build_bound_cause(BuildCause::Format, &build(S(0), 0), None, true).2);
        let (code, message, terminal) =
            build_bound_cause(BuildCause::Starved, &build(MS(5_400), 3), None, false);
        assert_eq!(
            (code, message.as_str(), terminal),
            (
                ErrorCode::Network,
                "no audio arrived while starting: the connection stalled (5.4 s without data; \
                 re-established 3 times)",
                false
            )
        );
        let (code, message, terminal) =
            build_bound_cause(BuildCause::NoBytes, &build(S(0), 0), None, false);
        assert_eq!(
            (code, message.as_str(), terminal),
            (
                ErrorCode::Network,
                "no audio arrived within 60 s of connecting",
                false
            )
        );
    }

    /// Review 2, finding 4: the bound's message is written from the gap and reconnect count the
    /// engine decided on, not from the clock read again after the cancel, whose open gap has
    /// grown. A clock whose open gap is ≥ 300 ms, a bound decided on 50 ms and 2 reconnects →
    /// the message's inputs carry 50 ms and 2. Fails with `decided_inputs` returning the clock's
    /// own inputs.
    #[test]
    fn the_bound_message_carries_the_decided_figures() {
        let clock = BuildClock::new(BuildBounds::for_prefetch(stream::PREFETCH_FLOOR_BYTES));
        let arrivals = Arc::new(Arrivals::new());
        crate::build::ArrivalWriter::new(arrivals.clone()).arrive(Duration::from_millis(1), 1);
        clock.begin_build(0, arrivals);
        std::thread::sleep(Duration::from_millis(300));
        assert!(clock.inputs(0).longest_gap >= Duration::from_millis(300));
        let bounded = Bounded {
            cause: BuildCause::Starved,
            longest_gap: Duration::from_millis(50),
            reconnects: 2,
        };
        let i = decided_inputs(&clock, &bounded, 0);
        assert_eq!(
            (i.longest_gap, i.reconnects),
            (Duration::from_millis(50), 2)
        );
    }

    #[test]
    fn paused_and_buffering_still_resumes_paused() {
        // The exemption must not cost the paused-and-buffering session its resume path.
        let out = decide_tick(
            &PlaybackState::Buffering,
            TickInputs {
                user_paused: true,
                fill: REFILLED,
                ready_ticks: DWELL_TICKS,
                ticks_since_progress: WD * 10,
                ..ti()
            },
        );
        assert_eq!(out.transition, Some(Transition::ResumePaused));
    }

    #[test]
    fn watchdog_does_not_fire_while_playing() {
        // Only Buffering is watched. Playing with no progress underruns into Buffering first,
        // so watching one state is sufficient.
        let out = decide_tick(
            &PlaybackState::Playing,
            TickInputs {
                ticks_since_progress: WD * 10,
                ..ti()
            },
        );
        assert_eq!(out.transition, None);
    }

    #[test]
    fn progress_resets_the_watchdog() {
        let (mut last, mut ticks) = (0u64, 0u32);
        for _ in 0..5 {
            advance_progress(&mut last, &mut ticks, 1024);
        }
        assert_eq!(
            ticks, 4,
            "first call observes the change, the rest are stalled ticks"
        );
        advance_progress(&mut last, &mut ticks, 2048);
        assert_eq!(ticks, 0, "a push must reset the stall counter");
        advance_progress(&mut last, &mut ticks, 2048);
        assert_eq!(ticks, 1);
    }
}
