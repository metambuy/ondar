// The flag a station carries (M5a part 2): its country's, or the one placeholder for a station with
// no country, whose code is `""` (Rust's, set when the directory lands). Now Playing always shows
// it; a list shows it only where its rows can be of several countries (the search, ★).

/** The glyph for "no country". The value may change; it lives here alone. */
export const NO_COUNTRY_GLYPH = "\u{1F3F4}‍☠️";

/** `FR` → 🇫🇷, its two regional-indicator symbols; `""` → the placeholder; anything else → none. */
export function flag(countryCode: string): string {
  if (countryCode === "") return NO_COUNTRY_GLYPH;
  if (!/^[A-Z]{2}$/.test(countryCode)) return "";
  return String.fromCodePoint(...[...countryCode].map((c) => 0x1f1e6 + c.charCodeAt(0) - 65));
}
