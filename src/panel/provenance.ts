// How old a list is, in a listener's words (0.1.8, part A3; until then `cached 3 h ago ·
// refreshing…`, our own vocabulary). Rust says where the rows came from (`source`, `age_secs`,
// `refreshing`); the numbers are Rust's, the words are the only thing here. Shared by the country
// control and the station list.
export function age(secs: number): string {
  if (secs < 120) return `${secs} s ago`;
  if (secs < 7200) return `${Math.round(secs / 60)} min ago`;
  if (secs < 172800) return `${Math.round(secs / 3600)} h ago`;
  return `${Math.round(secs / 86400)} d ago`;
}

/** The words after a list's count, or `""` for one that was fetched just now. `failed`: its last
 * refresh did not land. */
export function freshness(
  l: { source: { kind: string }; age_secs: number; refreshing: boolean },
  failed: boolean,
): string {
  if (l.refreshing) return "updating…";
  if (failed) return `updated ${age(l.age_secs)}, couldn't refresh`;
  return l.source.kind === "fresh" ? "" : `updated ${age(l.age_secs)}`;
}
