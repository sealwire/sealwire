// The view a person picks for a session is saved on the relay, so every device and every
// reload shows the same one; the page only mirrors it.
import test from "node:test";
import assert from "node:assert/strict";

import {
  chooseSessionTerminalMode,
  sessionTerminalMode,
  syncSessionTerminalModes,
} from "./session-presentation.js";

test("the relay's session list decides each session's view", () => {
  syncSessionTerminalModes([{ id: "a", terminal: true }, { id: "b" }], "local");
  assert.equal(sessionTerminalMode("a"), true);
  assert.equal(sessionTerminalMode("b"), false);
  syncSessionTerminalModes([{ id: "a" }], "local");
  assert.equal(sessionTerminalMode("a"), false, "switched back on another device");
});

test("a pick shows at once and is saved", async () => {
  const saved = [];
  await chooseSessionTerminalMode("c", true, { persist: async (id, terminal) => saved.push([id, terminal]) });
  assert.equal(sessionTerminalMode("c"), true);
  assert.deepEqual(saved, [["c", true]]);
});

test("a list fetched before the save landed cannot flip the pick back", async () => {
  let finish;
  const saving = chooseSessionTerminalMode("d", true, { scope: "remote:r", persist: () => new Promise((resolve) => { finish = resolve; }) });
  syncSessionTerminalModes([{ id: "d" }], "remote:r");
  assert.equal(sessionTerminalMode("d", "remote:r"), true);
  finish();
  await saving;
  syncSessionTerminalModes([{ id: "d" }], "remote:r");
  assert.equal(sessionTerminalMode("d", "remote:r"), true, "still waiting for a list that shows the save");
  syncSessionTerminalModes([{ id: "d", terminal: true }], "remote:r");
  syncSessionTerminalModes([{ id: "d" }], "remote:r");
  assert.equal(sessionTerminalMode("d", "remote:r"), false, "once seen, the list decides again");
});

test("a pick the relay refused is put back", async () => {
  await assert.rejects(
    chooseSessionTerminalMode("e", true, { persist: async () => { throw new Error("outside allowed paths"); } }),
    /outside allowed paths/
  );
  assert.equal(sessionTerminalMode("e"), false);
});
