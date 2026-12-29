// The boundary's surface (M5a part 2, A6): one search. `pnpm test`.
import { describe, expect, it } from "vitest";
import { stations } from "./api";

describe("api.ts", () => {
  // The search within a country and the network search went with their commands; a call left here
  // would reach no command. Fails if either comes back beside `search`.
  it("has one search", () => {
    expect(Object.keys(stations).filter((k) => /search/i.test(k))).toEqual(["search"]);
  });
});
