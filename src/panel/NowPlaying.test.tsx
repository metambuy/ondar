// The star in Now Playing (M5a commit 8, Martín 2026-11-27): right of the station's name, an
// outline when the station is not a favourite, filled when it is; it toggles; with nothing playing
// it is disabled. vitest under jsdom, `pnpm test`; `../api` is mocked whole.
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { Station } from "../api";
import { NO_COUNTRY_GLYPH } from "./flag";
import NowPlaying from "./NowPlaying";

const stateListeners: ((s: unknown) => void)[] = [];
vi.mock("../api", () => ({
  audio: { getPlaybackState: () => Promise.resolve({ kind: "playing" }) },
  onState: (cb: (s: unknown) => void) => {
    stateListeners.push(cb);
    return Promise.resolve(() => {});
  },
  onStreamInfo: () => Promise.resolve(() => {}),
  onMetadata: () => Promise.resolve(() => {}),
}));

const fip: Station = {
  uuid: "fip",
  name: "FIP",
  url: "https://example.invalid/fip",
  homepage: "",
  favicon: "",
  country_code: "FR",
  codec: "aac",
  codec_raw: "AAC",
  bitrate_kbps: 192,
  hls: false,
  video: false,
  votes: 1,
  click_count: 0,
  click_trend: 0,
  geo: null,
  state: "",
  last_check_ok: true,
};

afterEach(() => {
  cleanup();
  stateListeners.length = 0;
});

const settle = () => act(async () => {});
const star = () => screen.getByRole("button", { name: /favourites$/ }) as HTMLButtonElement;

describe("the flag in Now Playing", () => {
  // The line under the title opens with the station's flag, the placeholder for one with no country
  // (M5a part 2). Fails if a station with no country shows none.
  it("is the country's, or the placeholder", async () => {
    const meta = () => document.querySelector("[data-measure='now_playing_meta']")!.textContent;
    const view = render(<NowPlaying station={fip} isFavourite={false} onToggleFavourite={() => {}} />);
    await settle();
    expect(meta()).toBe("🇫🇷 · aac · 192 kbps");
    const nowhere = { ...fip, country_code: "" };
    view.rerender(<NowPlaying station={nowhere} isFavourite={false} onToggleFavourite={() => {}} />);
    expect(meta()).toBe(`${NO_COUNTRY_GLYPH} · aac · 192 kbps`);
  });
});

// 0.1.8, part A1: an error is one sentence.
describe("a playback error in Now Playing", () => {
  const meta = () => document.querySelector("[data-measure='now_playing_meta']")!.textContent;
  const say = (s: unknown) => act(async () => stateListeners.forEach((cb) => cb(s)));

  // One sentence per code, alone on the line (no flag, codec or bitrate), as an alert; only
  // `device` shows Rust's message, which is written for the user. Fails if a code's sentence changes,
  // if the message shows for another code (the mutation: `http` passing it through), or if the
  // station's codec stays on the line.
  it.each([
    ["network", "This station isn't answering. It may be off air, or your connection may be down."],
    ["http", "This station isn't available right now."],
    ["decode", "This station's stream is broken right now."],
    ["unsupported_format", "Ondar can't play this station's audio format."],
    ["invalid_url", "This station's address is wrong in the directory."],
    ["device", "SENTINEL"],
  ])("%s", async (code, sentence) => {
    render(<NowPlaying station={fip} isFavourite={false} onToggleFavourite={() => {}} />);
    await settle();
    await say({ kind: "error", code, message: "SENTINEL" });
    expect(meta()).toBe(sentence);
    expect(screen.getByRole("alert").textContent).toBe(sentence);
  });

  // The attempt count is for the log. Fails on `reconnecting (attempt 3)`.
  it("reconnecting shows no count", async () => {
    render(<NowPlaying station={fip} isFavourite={false} onToggleFavourite={() => {}} />);
    await settle();
    await say({ kind: "reconnecting", attempt: 3 });
    expect(meta()).toBe("🇫🇷 · aac · 192 kbps · reconnecting…");
  });
});

describe("the star in Now Playing", () => {
  // Not a favourite: an outline, unpressed, "Add to favourites"; a favourite: filled, pressed,
  // "Remove from favourites". Fails with no star in Now Playing (before the commit), or if the
  // two shapes share a glyph or a pressed state.
  it("shows an outline when not a favourite and a filled star when one", async () => {
    const view = render(<NowPlaying station={fip} isFavourite={false} onToggleFavourite={() => {}} />);
    await settle();
    expect(star().getAttribute("aria-pressed")).toBe("false");
    expect(star().getAttribute("aria-label")).toBe("Add to favourites");
    expect(star().textContent).toBe("☆");
    view.rerender(<NowPlaying station={fip} isFavourite={true} onToggleFavourite={() => {}} />);
    expect(star().getAttribute("aria-pressed")).toBe("true");
    expect(star().getAttribute("aria-label")).toBe("Remove from favourites");
    expect(star().textContent).toBe("★");
    const filled = star().className;
    view.rerender(<NowPlaying station={fip} isFavourite={false} onToggleFavourite={() => {}} />);
    expect(star().className).not.toBe(filled);
  });

  // A press reports the toggle once. Fails if the star is not wired.
  it("reports a press", async () => {
    const toggle = vi.fn();
    render(<NowPlaying station={fip} isFavourite={false} onToggleFavourite={toggle} />);
    await settle();
    fireEvent.click(star());
    expect(toggle).toHaveBeenCalledTimes(1);
  });

  // With no station there is nothing to star: disabled. Fails if it can be pressed.
  it("is disabled with no station", async () => {
    render(<NowPlaying station={null} isFavourite={false} onToggleFavourite={() => {}} />);
    await settle();
    expect(star().disabled).toBe(true);
  });

  // The star sits right of the name, in its row. Fails if it is elsewhere in the block.
  it("sits right after the station's name", async () => {
    render(<NowPlaying station={fip} isFavourite={false} onToggleFavourite={() => {}} />);
    await settle();
    const name = document.querySelector("[data-measure='now_playing_name']")!;
    expect(name.nextElementSibling).toBe(star());
  });
});
