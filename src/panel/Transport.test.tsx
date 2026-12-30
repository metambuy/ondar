// The transport row's reading of playback state, and of a refused command — vitest under jsdom,
// `pnpm test`. `../api` is mocked whole: nothing reaches Tauri; the state arrives through
// `onState` as the `playback:state` event would. Each test's comment states what it pins and
// what it would have to see to fail.
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { PlaybackState, Station } from "../api";
import Transport from "./Transport";

const mock = vi.hoisted(() => {
  const stateListeners: ((s: PlaybackState) => void)[] = [];
  let playRejection: unknown = null;
  let plays = 0;
  return {
    stateListeners,
    /** The next `play` calls reject with `e` (`null`: they resolve). */
    rejectPlay: (e: unknown) => {
      playRejection = e;
    },
    pause: vi.fn(() => Promise.resolve()),
    plays: () => plays,
    setVolume: vi.fn(() => Promise.resolve()),
    play: () => {
      plays += 1;
      return playRejection === null ? Promise.resolve() : Promise.reject(playRejection);
    },
    onState: (cb: (s: PlaybackState) => void) => {
      stateListeners.push(cb);
      return Promise.resolve(() => {});
    },
  };
});

vi.mock("../api", () => ({
  audio: {
    play: mock.play,
    pause: mock.pause,
    resume: () => Promise.resolve(),
    stop: () => Promise.resolve(),
    setVolume: mock.setVolume,
    getPlaybackState: () => Promise.resolve({ kind: "idle" }),
  },
  onState: mock.onState,
}));

const fip: Station = {
  uuid: "FR-FIP",
  name: "FIP",
  url: "https://example.invalid/FIP",
  homepage: "",
  favicon: "",
  country_code: "FR",
  codec: "mp3",
  codec_raw: "MP3",
  bitrate_kbps: 128,
  hls: false,
  video: false,
  votes: 1,
  click_count: 0,
  click_trend: 0,
  geo: null,
  state: "",
  last_check_ok: true,
};

const button = (name: string) => screen.getByRole("button", { name }) as HTMLButtonElement;
const emitState = (s: PlaybackState) => act(async () => mock.stateListeners.forEach((cb) => cb(s)));

afterEach(() => {
  cleanup();
  mock.stateListeners.length = 0;
  mock.rejectPlay(null);
  mock.pause.mockClear();
});

describe("Transport", () => {
  // `/code-review` finding 3. While a session is `reconnecting` Rust owns the recovery — the
  // backoff, `.claude/rules/audio.md` 4 — and a Play here would be a new `play` call: a new session,
  // a reset backoff, and a second vote on that session's first `Playing`. The list's row already
  // treats `reconnecting` as audible (StationList.test.tsx, test 10); this pins the transport
  // to the same reading, one test per surface, so the two cannot drift apart again. Since merge
  // B (D2) Pause works there too: Rust pauses in every state with a session. Fails if an
  // in-flight state falls through to the Play branch, if its Pause is disabled or sends no pause
  // (the code before this test), or if Stop is not offered.
  it.each<PlaybackState>([
    { kind: "connecting" },
    { kind: "buffering" },
    { kind: "reconnecting", attempt: 1 },
  ])("offers a Pause that works and no Play while $kind", async (state) => {
    render(<Transport station={fip} />);
    await act(async () => {});
    expect(button("Play").disabled).toBe(false);
    await emitState(state);
    expect(screen.queryByRole("button", { name: "Play" })).toBeNull();
    expect(button("Stop").disabled).toBe(false);
    expect(mock.pause).not.toHaveBeenCalled();
    fireEvent.click(button("Pause"));
    expect(mock.pause).toHaveBeenCalledTimes(1);
  });

  // 0.1.8, part A4: a refused command is a sentence; what was refused is in Rust's log. Fails if the
  // code or the message is shown, or if the volume's refusal reads as the play's.
  it("a refused play or volume is one sentence", async () => {
    const refusal = { code: "invalid_argument", message: "SENTINEL" };
    mock.rejectPlay(refusal);
    mock.setVolume.mockRejectedValueOnce(refusal);
    render(<Transport station={fip} />);
    await act(async () => {});
    fireEvent.click(button("Play"));
    await act(async () => {});
    expect(screen.getByRole("alert").textContent).toBe("Couldn't play this station.");
    fireEvent.change(screen.getByRole("slider"), { target: { value: "0.5" } });
    await act(async () => {});
    expect(screen.getByRole("alert").textContent).toBe("Couldn't change the volume.");
  });

  // 0.1.8, part A1: after an error the button says "Try again" and is the same `play`; where the
  // answer could not change it stays "Play". Fails if a code is on the wrong side, or if the button
  // does not play.
  it.each([
    ["network", "Try again"],
    ["http", "Try again"],
    ["decode", "Try again"],
    ["device", "Try again"],
    ["unsupported_format", "Play"],
    ["invalid_url", "Play"],
  ] as const)("after %s the button reads %s", async (code, name) => {
    render(<Transport station={fip} />);
    await act(async () => {});
    await emitState({ kind: "error", code, message: "x" });
    const before = mock.plays();
    fireEvent.click(button(name));
    expect(mock.plays()).toBe(before + 1);
    expect(screen.queryByRole("button", { name: name === "Play" ? "Try again" : "Play" })).toBeNull();
  });
});
