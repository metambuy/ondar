// The About pane's buttons (0.1.8, part B) — vitest under jsdom. `../api` is mocked whole.
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import About from "./About";

const mock = vi.hoisted(() => ({ licences: vi.fn(() => Promise.resolve()), report: vi.fn(() => Promise.resolve()) }));
vi.mock("../api", () => ({
  app: {
    info: () => Promise.resolve({ name: "Ondar", version: "0.1.8" }),
    openLicences: mock.licences,
    reportProblem: mock.report,
  },
}));

afterEach(cleanup);

// Each button sends its own report, with no argument: what is opened is Rust's to say. Fails if a
// button is missing or wired to the other's command, or if the page passes an address.
it("Licences and Report a problem each send their report, naming nothing", async () => {
  render(<About onBack={() => {}} />);
  await act(async () => {});
  fireEvent.click(screen.getByRole("button", { name: "Licences" }));
  expect(mock.licences.mock.calls).toEqual([[]]);
  expect(mock.report).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Report a problem" }));
  expect(mock.report.mock.calls).toEqual([[]]);
  expect(mock.licences).toHaveBeenCalledTimes(1);
});
