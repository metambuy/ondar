// The one flag (M5a part 2): what each code shows. `pnpm test`.
import { describe, expect, it } from "vitest";
import { NO_COUNTRY_GLYPH, flag } from "./flag";

describe("flag", () => {
  // Two capitals are the country's flag; `""`, Rust's code for a station with no country, is the
  // placeholder (the pirate flag, its four code points); anything else shows nothing. Fails if `""`
  // shows nothing, as it did, or if a malformed code passes for a flag.
  it("is the country's flag, the placeholder for no country, nothing for a malformed code", () => {
    expect(flag("FR")).toBe("🇫🇷");
    expect(flag("")).toBe(NO_COUNTRY_GLYPH);
    expect(NO_COUNTRY_GLYPH).toBe("🏴‍☠️");
    for (const bad of ["fr", "F", "FRA", " "]) expect(flag(bad), bad).toBe("");
  });
});
