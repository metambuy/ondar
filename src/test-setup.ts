// The DOM the tests run in (vitest, `test.setupFiles` in `vite.config.ts`), stubbed where jsdom
// lays nothing out. jsdom's `clientWidth` and `clientHeight` are 0 by specification, and the
// station list's virtualiser (`@tanstack/react-virtual`, core `observeElementRect` → `getRect`)
// reads exactly those on its scroll element, so without this a list renders no row (the core's
// `calculateRange` yields `null` at a 0-size viewport). The stub is scoped to the list's scroll
// element, `[data-measure="list_viewport"]`: no test and no component path that runs under
// vitest reads either size (grep, M5a commit 3; `measure.ts` reads `clientWidth`, but only in
// the dev harness, which no test loads), and a stub that changes what another test measures would be the
// instrument fault this project keeps meeting. The numbers are the viewport Step 0 measured
// (`reportList`: `block=list_viewport height=196 width=328`, 2026-11-30, the optimised bundle).
// The row pitch token is set on the root as `tokens.css` sets it in the app (the stylesheet is
// not loaded under vitest), so `StationList` reads the same property it reads in the webview.
export const LIST_VIEWPORT_HEIGHT = 196;
export const LIST_VIEWPORT_WIDTH = 328;
export const LIST_ROW_PITCH = 24;

function stubSize(name: "clientHeight" | "clientWidth", value: number): void {
  const inherited = Object.getOwnPropertyDescriptor(Element.prototype, name);
  Object.defineProperty(HTMLElement.prototype, name, {
    configurable: true,
    get(this: HTMLElement) {
      if (this.dataset.measure === "list_viewport") return value;
      return inherited?.get?.call(this) ?? 0;
    },
  });
}

stubSize("clientHeight", LIST_VIEWPORT_HEIGHT);
stubSize("clientWidth", LIST_VIEWPORT_WIDTH);
document.documentElement.style.setProperty("--list-row-pitch", `${LIST_ROW_PITCH}px`);
