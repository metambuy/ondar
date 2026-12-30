// "Try again" under a sentence that says what could not be had (0.1.8, part A2). It reports one
// press and is inactive until the answer is in; it retries nothing by itself.
// `aria-disabled` with the press ignored, not `disabled`: WebKit takes the focus from a button that
// becomes disabled (found with the map's zoom buttons, 0.1.7), and a keyboard user would lose their
// place at every press. If the button goes away while it holds the focus, `onGone` says so, and the
// owner puts the focus somewhere useful. The check is in a layout effect's cleanup, which runs while
// the button is still in the page.
import { useEffect, useLayoutEffect, useRef } from "react";
import styles from "./panel.module.css";
import { TRY_AGAIN } from "./words";

type Props = {
  /** The request is out: a press does nothing. */
  busy: boolean;
  onRetry: () => void;
  /** The button was removed with the focus on it. */
  onGone: () => void;
};

export default function Retry({ busy, onRetry, onGone }: Props) {
  const button = useRef<HTMLButtonElement>(null);
  const gone = useRef(onGone);
  useEffect(() => {
    gone.current = onGone;
  }, [onGone]);
  useLayoutEffect(() => {
    const el = button.current;
    return () => {
      if (el !== null && document.activeElement === el) gone.current();
    };
  }, []);
  return (
    <button
      ref={button}
      type="button"
      className={styles.retry}
      aria-disabled={busy}
      onClick={() => {
        if (!busy) onRetry();
      }}
    >
      {TRY_AGAIN}
    </button>
  );
}
