// The page's error reports (0.1.7): what is sent, what is left out, and that a report cannot
// cause another. `../api` is mocked; Rust's own cap and cut are tested in `commands/page.rs`.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { reportPageErrors } from "./pageErrors";

const sent: [string, string, number][] = [];
let answer: () => Promise<void>;
vi.mock("./api", () => ({
  page: {
    error: (message: string, source: string, line: number) => {
      sent.push([message, source, line]);
      return answer();
    },
  },
}));

const fail = (message: string) =>
  window.dispatchEvent(new ErrorEvent("error", { message, filename: "http://x/panel.js", lineno: 7 }));
const reject = (reason: unknown) =>
  window.dispatchEvent(Object.assign(new Event("unhandledrejection"), { reason }));

let remove: () => void;
beforeEach(() => {
  sent.length = 0;
  answer = () => Promise.resolve();
  remove = reportPageErrors();
});
afterEach(() => {
  remove();
  document.body.innerHTML = "";
});

describe("reportPageErrors", () => {
  // An error goes with its file and line; a rejected `Error` with its name, message and WebKit's
  // `sourceURL` and `line`; a rejection with nothing in it still goes. Fails if either listener
  // is missing, or if a `null` reason throws.
  it("reports an error and a rejection with their place", () => {
    fail("boom");
    reject(Object.assign(new TypeError("no"), { sourceURL: "a.js", line: 3 }));
    reject(null);
    expect(sent).toEqual([
      ["boom", "http://x/panel.js", 7],
      ["unhandled rejection: TypeError: no", "a.js", 3],
      ["unhandled rejection: rejected with a object", "", 0],
    ]);
  });

  // The search text never leaves the page: taken out of a message that quotes it, and a command's
  // rejection goes by its code alone. Fails if the message is sent as it came.
  it("leaves out what a text field holds and a command's message", () => {
    document.body.innerHTML = `<input type="search" value="fado secreto " />`;
    fail("cannot parse 'fado secreto'");
    reject({ code: "stations", message: "no match for fado secreto" });
    expect(sent.map((s) => s[0])).toEqual([
      "cannot parse '…'",
      "unhandled rejection: rejected with code stations",
    ]);
  });

  // A report that fails, by a rejection or by a throw, reports nothing: no loop. Fails without the
  // `.catch` (vitest fails a run on an unhandled rejection; in the app it would be a new report), or without the `try` (the listener throws).
  it("a failing report causes no other", async () => {
    answer = () => Promise.reject(new Error("ipc gone"));
    fail("one");
    answer = () => {
      throw new Error("no ipc");
    };
    fail("two");
    await new Promise((r) => setTimeout(r, 20));
    expect(sent.map((s) => s[0])).toEqual(["one", "two"]);
  });

  // A page failing in a loop sends 20 reports. Fails if the page leaves the cap to Rust.
  it("stops after 20", () => {
    for (let i = 0; i < 50; i++) fail("again");
    expect(sent.length).toBe(20);
  });
});
