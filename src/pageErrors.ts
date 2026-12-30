// Uncaught errors and unhandled rejections, reported to Rust's log (`page_error`, WARN; the cap
// and the cut are its). No text field's content goes with them: a rejection of ours is reported by
// its code alone, and whatever a text field holds is taken out of any other message. The reporter
// must never cause what it reports: it swallows its own failures, and it stops at `MAX_REPORTS`
// so a page failing in a loop does not flood the command either.
import { page } from "./api";

const MAX_REPORTS = 20;

/** The message with every text field's content replaced. A single letter is left: replacing it
 *  would destroy the message, and it says nothing. */
function withoutFields(message: string): string {
  let out = message;
  for (const el of document.querySelectorAll<HTMLInputElement | HTMLTextAreaElement>(
    "input[type=search], input[type=text], input:not([type]), textarea",
  )) {
    for (const held of [el.value, el.value.trim()]) {
      if (held.length > 1) out = out.split(held).join("…");
    }
  }
  return out;
}

function describe(reason: unknown): string {
  if (reason instanceof Error) return `${reason.name}: ${reason.message}`;
  if (typeof reason === "string") return reason;
  // A command's rejection (`OndarError`): the code, never the message, which may quote an argument.
  const code = (reason as { code?: unknown } | null | undefined)?.code;
  return typeof code === "string" ? `rejected with code ${code}` : `rejected with a ${typeof reason}`;
}

/** Installs the two listeners; the answer removes them (the tests). */
export function reportPageErrors(): () => void {
  let left = MAX_REPORTS;
  const send = (what: () => { message: string; source: unknown; line: unknown }) => {
    if (left === 0) return;
    left -= 1;
    try {
      const { message, source, line } = what();
      page
        .error(withoutFields(message), typeof source === "string" ? source : "", Number(line) || 0)
        .catch(() => {});
    } catch {
      // Nothing to tell and no one to tell it to.
    }
  };
  const onError = (e: ErrorEvent) =>
    send(() => ({ message: e.message, source: e.filename, line: e.lineno }));
  const onRejection = (e: PromiseRejectionEvent) =>
    send(() => {
      // WebKit's own fields on an `Error`: where it was made.
      const at = e.reason as { sourceURL?: unknown; line?: unknown } | null | undefined;
      return {
        message: `unhandled rejection: ${describe(e.reason)}`,
        source: at?.sourceURL,
        line: at?.line,
      };
    });
  window.addEventListener("error", onError);
  window.addEventListener("unhandledrejection", onRejection);
  return () => {
    window.removeEventListener("error", onError);
    window.removeEventListener("unhandledrejection", onRejection);
  };
}
