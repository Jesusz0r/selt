import { afterEach, describe, expect, it, vi } from "vitest";

import { AgentTui } from "../../../agent-core/tui.ts";

afterEach(() => {
  vi.useRealTimers();
});

const SECRET = "sk-secret-key-value-T12";

function makeTui() {
  const submitted: string[] = [];
  const tui = new AgentTui({
    stdout: { write: () => true, columns: 80, rows: 24, isTTY: false },
    stdin: { isTTY: false },
    onSubmit: (line) => submitted.push(line),
    onInterrupt: () => {},
    onExit: () => {},
  });
  return { tui, submitted };
}

describe("TUI secret input (refs #212)", () => {
  it("masks a secret while typing, echoes a placeholder, and skips history recall", () => {
    const { tui, submitted } = makeTui();
    tui.feed("hello\r");
    tui.setRawInput(true, { secret: true });
    tui.feed(SECRET);
    expect(tui.frame()).not.toContain(SECRET);
    expect(tui.frame()).toContain("•".repeat(SECRET.length));
    tui.feed("\r");
    expect(submitted).toEqual(["hello", SECRET]);
    expect(tui.frame()).not.toContain(SECRET);
    expect(tui.frame()).toContain("********");
    tui.setRawInput(false);
    tui.feed("\x1b[A\r");
    expect(submitted.at(-1)).toBe("hello");
    expect(submitted.filter((line) => line === SECRET)).toHaveLength(1);
    expect(tui.frame()).not.toContain(SECRET);
  });

  it("still echoes and recalls non-secret raw input", () => {
    const { tui, submitted } = makeTui();
    tui.setRawInput(true);
    tui.feed("visible-line\r");
    expect(submitted).toEqual(["visible-line"]);
    expect(tui.frame()).toContain("> visible-line");
    tui.setRawInput(false);
    tui.feed("\x1b[A\r");
    expect(submitted.at(-1)).toBe("visible-line");
  });
});

describe("AgentTui repaint on reattach", () => {
  it("re-emits alternate-screen init and full frame on repaint() without dimension changes", () => {
    vi.useFakeTimers();
    const writes: string[] = [];
    const tui = new AgentTui({
      stdout: { write: (chunk) => { writes.push(chunk); return true; }, columns: 80, rows: 24, isTTY: true },
      stdin: { isTTY: true, setRawMode: () => {}, resume: () => {} },
      onSubmit: () => {},
      onInterrupt: () => {},
      onExit: () => {},
    });
    expect(tui.start()).toBe(true);
    expect(writes.length).toBeGreaterThan(0);
    writes.length = 0;

    tui.repaint();
    vi.advanceTimersByTime(32);

    const redrawn = writes.join("");
    expect(redrawn).toContain("\x1b[?1049h\x1b[?25l\x1b[?2004h\x1b[?7l");
    expect(redrawn).toContain("\x1b[2J");
    const plain = redrawn.replace(/\x1b\[[0-9;?]*[A-Za-z]/g, "");
    expect(plain).toContain("▸ selt");
    tui.stop();
  });
});
