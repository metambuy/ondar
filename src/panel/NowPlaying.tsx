// Now Playing (M3b 1c, the product shape): the station's name, the live ICY title, and one line
// of `flag · codec · bitrate` with the playback state where it is not simply "playing". An error
// has the line to itself: one sentence (`words.ts`), clamped to three lines, never a code or a
// Rust error string (0.1.8, part A1; those are in Rust's log).
// Mirrors Rust's `playback:*` events; the station is the one Rust holds as playing
// (`playback:station`, mirrored by `Panel`, M5e1), never a parallel model of what is audible:
// Rust says whether anything is playing, this only names it.
//
// The favourite star (M5a commit 8, Martín 2026-11-27): right of the name, an outline when the
// station is not a favourite, filled amber when it is; whether it is one is `Panel`'s (it asks
// Rust), and a press is reported to `Panel`. Disabled with no station. It left the transport row.
//
// The title line is reserved at body height while no title has arrived (decision 5, F4): a
// title arriving mid-stream must not move the blocks below it, at the cost of 16 pt of the list
// band. ` ` keeps the line a line.
import { useEffect, useState } from "react";
import { audio, onMetadata, onState, onStreamInfo } from "../api";
import type { PlaybackState, Station, StreamInfo } from "../api";
import { flag } from "./flag";
import styles from "./panel.module.css";
import { playbackError } from "./words";

function stateText(s: Exclude<PlaybackState, { kind: "error" }>): string | null {
  switch (s.kind) {
    case "idle":
      return "nothing playing";
    case "connecting":
      return "connecting…";
    case "buffering":
      return "buffering…";
    case "paused":
      return "paused";
    case "reconnecting":
      return "reconnecting…";
    case "playing":
      return null;
  }
}

function metaText(station: Station | null, info: StreamInfo | null, state: PlaybackState): string {
  if (state.kind === "error") return playbackError(state);
  const parts: string[] = [];
  if (station) {
    const f = flag(station.country_code);
    if (f) parts.push(f);
    parts.push(station.codec);
    const bitrate = info?.bitrate_kbps ?? station.bitrate_kbps;
    if (bitrate !== null) parts.push(`${bitrate} kbps`);
  } else if (info) {
    parts.push(info.content_type ?? "unknown codec");
    if (info.bitrate_kbps !== null) parts.push(`${info.bitrate_kbps} kbps`);
  }
  const s = stateText(state);
  if (s !== null) parts.push(s);
  return parts.join(" · ");
}

type Props = {
  /** The station playing, as Rust holds it (`Panel`'s `playing`). */
  station: Station | null;
  /** Whether the playing station is a favourite (`Panel` asks Rust). */
  isFavourite: boolean;
  /** The star was pressed. */
  onToggleFavourite: () => void;
};

export default function NowPlaying({ station, isFavourite, onToggleFavourite }: Props) {
  const [state, setState] = useState<PlaybackState>({ kind: "idle" });
  const [info, setInfo] = useState<StreamInfo | null>(null);
  const [title, setTitle] = useState<string | null>(null);

  useEffect(() => {
    const unlisteners = [
      onState((s) => {
        setState(s);
        if (s.kind === "connecting") {
          setInfo(null);
          setTitle(null);
        }
      }),
      onStreamInfo(setInfo),
      onMetadata((m) => setTitle(m.title)),
    ];
    audio.getPlaybackState().then(setState);
    return () => {
      unlisteners.forEach((p) => p.then((un) => un()));
    };
  }, []);

  // The directory's name for a station the list played; the server's `icy-name` for anything
  // else (a preset), whose absence is normal; nothing while idle.
  const name = state.kind === "idle" ? "—" : (station?.name ?? info?.station_name ?? "—");

  return (
    <section aria-label="Now Playing" className={styles.stack} data-measure="now_playing">
      <div className={styles.nameRow}>
        <p className={`${styles.heading} ${styles.nowrapClamp} ${styles.grow}`} data-measure="now_playing_name">
          {name}
        </p>
        <button
          type="button"
          className={isFavourite ? `${styles.star} ${styles.starFilled}` : styles.star}
          aria-pressed={isFavourite}
          aria-label={isFavourite ? "Remove from favourites" : "Add to favourites"}
          title={isFavourite ? "Remove from favourites" : "Add to favourites"}
          disabled={station === null}
          onClick={onToggleFavourite}
        >
          {isFavourite ? "★" : "☆"}
        </button>
      </div>
      <p className={`${styles.line} ${styles.nowrapClamp}`} data-measure="now_playing_title">
        {title ?? " "}
      </p>
      <p
        className={`${styles.muted} ${styles.clamp}`}
        role={state.kind === "error" ? "alert" : undefined}
        data-measure="now_playing_meta"
      >
        {metaText(station, info, state)}
      </p>
    </section>
  );
}
