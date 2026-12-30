// The transport row (M3b commit 4; the M1 bench's controls folded in at M2c, the presets
// retired here): play or pause, stop, the volume. Renders state and sends commands; holds no
// logic. Rust is the source of playback state (`playback:state`). The favourite star moved to
// Now Playing (M5a commit 8).
//
// Not carried over from the bench, deliberately: the custom-URL field, the on-page event log
// (Rust's log has every event) and the EQ sliders (the EQ UI, M5d, was dropped 2026-12-13; the
// engine claim is held by `eq::tests` and `eq_headroom_sweep`).
import { useEffect, useState } from "react";
import { audio, onState } from "../api";
import type { PlaybackState, Station } from "../api";
import styles from "./panel.module.css";
import { PLAY_FAILED, TRY_AGAIN, VOLUME_FAILED, worthRetrying } from "./words";

type Props = {
  /** The station playing, as Rust holds it (`Panel`'s `playing`); Play replays it. */
  station: Station | null;
};

export default function Transport({ station }: Props) {
  const [state, setState] = useState<PlaybackState>({ kind: "idle" });
  const [volume, setVolume] = useState(1);
  const [lastError, setLastError] = useState<string | null>(null);

  useEffect(() => {
    const unlisten = onState(setState);
    audio.getPlaybackState().then(setState);
    return () => {
      unlisten.then((un) => un());
    };
  }, []);

  // A command's rejection is argument validation only (`.claude/rules/ipc.md`); playback
  // outcomes arrive as `playback:state` events.
  //
  // `reconnecting` reads as the list's row reads it — audible, Rust's to recover (the backoff,
  // `.claude/rules/audio.md` 4): Pause and Stop offered, no Play. Pause works in every in-flight
  // state (merge B, D2): Rust holds `paused` through the connect, the attach and a reconnect. A Play here would
  // be a new `play` call — a new session, a reset backoff and a second vote on its first
  // `Playing` (`/code-review` finding 3, 2026-09-23; Transport.test.tsx).
  //
  // The refusal is a sentence (0.1.8, part A4); Rust logged its reason.
  const report = (sentence: string) => () => setLastError(sentence);
  const active = state.kind !== "idle" && state.kind !== "error";

  return (
    <section aria-label="Transport" className={styles.section} data-measure="transport_controls">
      {lastError && (
        <p className={`${styles.muted} ${styles.clamp}`} role="alert">
          {lastError}
        </p>
      )}
      <div className={styles.row}>
        {state.kind === "playing" ||
        state.kind === "buffering" ||
        state.kind === "connecting" ||
        state.kind === "reconnecting" ? (
          <button type="button" onClick={() => audio.pause()}>
            Pause
          </button>
        ) : state.kind === "paused" ? (
          <button type="button" onClick={() => audio.resume()}>
            Resume
          </button>
        ) : (
          <button
            type="button"
            disabled={station === null}
            onClick={() => station && audio.play(station).catch(report(PLAY_FAILED))}
          >
            {/* The same button and the same `play`, a new session: the word says what a press does
                after an error, unless the answer could not change (part A1). */}
            {state.kind === "error" && worthRetrying(state) ? TRY_AGAIN : "Play"}
          </button>
        )}
        <button type="button" onClick={() => audio.stop()} disabled={!active}>
          Stop
        </button>
        <label className={`${styles.field} ${styles.grow}`}>
          Volume
          <input
            type="range"
            min={0}
            max={1}
            step={0.01}
            value={volume}
            aria-label="Volume"
            onChange={(e) => {
              const v = Number(e.target.value);
              setVolume(v);
              audio.setVolume(v).catch(report(VOLUME_FAILED));
            }}
          />
        </label>
      </div>
    </section>
  );
}
