// The harness's row guard (`rowToClick`), vitest under jsdom. `./api` is mocked: the guard calls
// nothing, and the module must load without Tauri.
import { afterEach, describe, expect, it, vi } from "vitest";
import { rowToClick } from "./measure";

vi.mock("./api", () => ({ measure: { report: () => Promise.resolve() } }));

/** A list viewport with one row per uuid, as `StationList` renders it (`data-index`, `data-uuid`). */
function viewport(uuids: string[]): HTMLElement {
  const root = document.createElement("div");
  const vp = document.createElement("div");
  vp.dataset.measure = "list_viewport";
  const ul = document.createElement("ul");
  uuids.forEach((u, i) => {
    const li = document.createElement("li");
    li.dataset.index = String(i);
    li.dataset.uuid = u;
    const b = document.createElement("button");
    b.textContent = `Play ${u}`;
    li.append(b);
    ul.append(li);
  });
  vp.append(ul);
  root.append(vp);
  document.body.append(root);
  return root;
}

afterEach(() => {
  document.body.innerHTML = "";
});

describe("rowToClick", () => {
  // G1. The row named by index holding the station named by uuid: its button, the one the B4
  //     driver clicks. Fails if the guard refuses a row that matches.
  it("G1. gives the row's button when the row holds the named station", () => {
    const root = viewport(["a", "b"]);
    expect(rowToClick(root, "1", "b")?.textContent).toBe("Play b");
  });

  // G2. Another station at that index (a key typed into the popover changed the result,
  //     2026-12-18, and the driver played a real broadcaster 20 times): nothing to click. Fails if
  //     the guard compares nothing but the index.
  it("G2. gives nothing when the row holds another station", () => {
    const root = viewport(["a", "b"]);
    expect(rowToClick(root, "0", "b")).toBeNull();
  });

  // G3. No station named, or no row at that index: nothing to click, so a run that names no
  //     station never clicks. Fails if a missing uuid or row falls back to a click.
  it("G3. gives nothing with no station named or no such row", () => {
    const root = viewport(["a"]);
    expect(rowToClick(root, "0", null)).toBeNull();
    expect(rowToClick(root, "5", "a")).toBeNull();
  });
});
