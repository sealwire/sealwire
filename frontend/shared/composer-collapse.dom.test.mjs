// In terminal mode the message box gets out of the way, but the buttons row stays,
// because permissions, model and attachments are only reachable from the composer.
import test from "node:test";
import assert from "node:assert/strict";
import { JSDOM } from "jsdom";

const dom = new JSDOM("<!doctype html><html><body></body></html>", { url: "http://localhost/" });
global.window = dom.window;
global.document = dom.window.document;
global.HTMLElement = dom.window.HTMLElement;
global.Node = dom.window.Node;
global.IS_REACT_ACT_ENVIRONMENT = true;

const React = (await import("react")).default;
const { act, useSyncExternalStore } = await import("react");
const { createRoot } = await import("react-dom/client");
const { ComposerCollapseToggle, ConversationComposer } = await import("./composer.js");
const presentation = await import("./session-presentation.js");

const h = React.createElement;

test("terminal mode collapses the composer by default, conversation mode never does", () => {
  const { composerCollapsed, setSessionTerminalMode } = presentation;
  assert.equal(composerCollapsed("a", "local", true), false);
  setSessionTerminalMode("a", true);
  assert.equal(composerCollapsed("a", "local", true), true);
  assert.equal(composerCollapsed("a", "local", false), false, "a touch device keeps the box open");
  setSessionTerminalMode("a", false);
  assert.equal(composerCollapsed("a", "local", true), false);
});

test("the user's choice holds until the session leaves terminal mode", () => {
  const { composerCollapsed, setComposerCollapsed, setSessionTerminalMode } = presentation;
  setSessionTerminalMode("b", true, "remote:r", true);
  setComposerCollapsed("b", false, "remote:r");
  assert.equal(composerCollapsed("b", "remote:r", true), false);
  // The finished first reply re-sets the same mode; that must not undo the choice.
  setSessionTerminalMode("b", true, "remote:r");
  assert.equal(composerCollapsed("b", "remote:r", true), false);
  assert.equal(composerCollapsed("b", "local", true), false, "scopes are separate");
  setSessionTerminalMode("b", false, "remote:r");
  setSessionTerminalMode("b", true, "remote:r");
  assert.equal(composerCollapsed("b", "remote:r", true), true, "re-entering terminal mode starts collapsed");
});

test("the collapse slot exists for the local shell to fill and carries a given toggle", () => {
  const host = document.createElement("form");
  document.body.append(host);
  const root = createRoot(host);
  act(() => root.render(h(ConversationComposer, { collapseSlotId: "composer-collapse-mount" })));
  const slot = host.querySelector("#composer-collapse-mount");
  assert.ok(slot, "the slot is in the buttons row from the start");
  assert.equal(slot.closest(".composer-actions") !== null, true);
  assert.equal(slot.childElementCount, 0);

  act(() => root.render(h(ConversationComposer, {
    collapseToggle: h(ComposerCollapseToggle, { collapsed: true, onChange() {} }),
  })));
  assert.equal(host.querySelector(".composer-collapse-slot .composer-collapse-toggle").getAttribute("aria-expanded"), "false");
  act(() => root.unmount());
  host.remove();
});

test("the toggle flips the store and opening it puts the caret in the box", () => {
  const { composerCollapsed, setComposerCollapsed, setSessionTerminalMode, subscribeSessionPresentation } = presentation;
  setSessionTerminalMode("c", true);
  function Harness() {
    const collapsed = useSyncExternalStore(subscribeSessionPresentation, () => composerCollapsed("c", "local", true));
    return h(ConversationComposer, {
      collapseToggle: h(ComposerCollapseToggle, { collapsed, onChange: (next) => setComposerCollapsed("c", next) }),
      messageId: "box",
    });
  }
  const host = document.createElement("form");
  document.body.append(host);
  const root = createRoot(host);
  act(() => root.render(h(Harness)));
  const toggle = () => host.querySelector(".composer-collapse-toggle");
  assert.equal(toggle().textContent, "Expand message box");

  act(() => toggle().click());
  assert.equal(composerCollapsed("c", "local", true), false);
  assert.equal(document.activeElement?.id, "box");
  assert.equal(toggle().getAttribute("aria-expanded"), "true");
  assert.equal(toggle().textContent, "Collapse message box");

  act(() => toggle().click());
  assert.equal(composerCollapsed("c", "local", true), true);
  act(() => root.unmount());
  host.remove();
});

test("focusing a collapsed box (a prefill, Tab) asks to open it", () => {
  const opened = [];
  const host = document.createElement("form");
  document.body.append(host);
  const root = createRoot(host);
  act(() => root.render(h(ConversationComposer, { messageId: "box", onFocus: () => opened.push(true) })));
  act(() => host.querySelector("#box").focus());
  assert.deepEqual(opened, [true]);
  act(() => root.unmount());
  host.remove();
});
