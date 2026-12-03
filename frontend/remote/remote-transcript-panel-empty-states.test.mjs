// P1 regression: RemoteTranscriptPanel is deliberately rendered with
// sessionView === null for the no-session and relay-home empty states (see
// react-app.js's RemoteApp, `sessionView = session ? ... : null`). Hoisting
// transcriptOptions construction out of the active-session branch (for
// stableTranscriptOptions, the React memo/identity sub-task) made it read
// `sessionView.canWrite` unconditionally, on every render — including these
// null-sessionView renders — so the empty states crash instead of drawing.
//
// RemoteTranscriptPanel now lives in its own module
// (remote-transcript-panel.js) specifically so it can be imported here
// without pulling in react-app.js's own dependency graph — that graph
// transitively reaches shared/build-badge.js, which reads
// import.meta.env.BASE_URL, a Vite-only global Node's loader never
// populates. JSDOM globals still need installing before the dynamic import
// below: several modules in the panel's dependency closure touch `document`
// at import time.

import test from "node:test";
import assert from "node:assert/strict";
import { JSDOM } from "jsdom";

const dom = new JSDOM("<!doctype html><html><body></body></html>", { url: "http://localhost/" });
global.window = dom.window;
global.document = dom.window.document;
global.HTMLElement = dom.window.HTMLElement;
global.Node = dom.window.Node;
global.CustomEvent = dom.window.CustomEvent;
global.ResizeObserver = class {
  observe() {}
  unobserve() {}
  disconnect() {}
};
global.IntersectionObserver = class {
  observe() {}
  disconnect() {}
};
global.IS_REACT_ACT_ENVIRONMENT = true;

const React = (await import("react")).default;
const { act } = await import("react");
const { createRoot } = await import("react-dom/client");
const { RemoteTranscriptPanel } = await import("./remote-transcript-panel.js");
const { setSessionTerminalMode } = await import("../shared/session-presentation.js");

const h = React.createElement;

function baseProps(overrides = {}) {
  return {
    currentState: {},
    emptyStateModel: { showRelayHome: false, showServerDisconnected: false },
    onApplyFileChange: () => {},
    onForkFromMessage: () => {},
    onSelectRelay: () => {},
    onToggleExpandableBlock: () => {},
    onSubmitDecision: () => {},
    onSubmitAskUserAnswers: () => {},
    onToggleTranscriptItem: () => {},
    onEnsureFileChangeDetail: () => {},
    pendingAskUserQuestions: [],
    session: null,
    sessionView: null,
    transcriptDetailEntries: new Map(),
    askUserDetailErrors: new Map(),
    askUserDetailLoadingRequestIds: new Set(),
    uiState: {
      transcriptExpandedItemIds: new Set(),
      transcriptLoadingItemIds: new Set(),
      askUserSubmittingRequestIds: new Set(),
      askUserErrors: new Map(),
    },
    ...overrides,
  };
}

function mount(props) {
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  let caught = null;
  act(() => {
    try {
      root.render(h(RemoteTranscriptPanel, props));
    } catch (error) {
      caught = error;
    }
  });
  return { caught, host, root };
}

test("the no-session empty state renders with sessionView === null instead of crashing on sessionView.canWrite", () => {
  const { caught, host, root } = mount(
    baseProps({
      emptyStateModel: {
        showRelayHome: false,
        showServerDisconnected: false,
      },
    })
  );

  assert.equal(caught, null, `must not throw: ${caught?.message}`);
  assert.match(host.textContent, /No remote session yet/);
  assert.equal(host.querySelector(".transcript-refresh-notice"), null);

  act(() => root.unmount());
  host.remove();
});

test("the relay-home empty state renders with sessionView === null instead of crashing on sessionView.canWrite", () => {
  const { caught, host, root } = mount(
    baseProps({
      emptyStateModel: {
        showRelayHome: true,
        clientAuth: {},
        relayDirectory: [],
      },
    })
  );

  assert.equal(caught, null, `must not throw: ${caught?.message}`);

  act(() => root.unmount());
  host.remove();
});

test("the server-disconnected empty state renders with sessionView === null instead of crashing on sessionView.canWrite", () => {
  const { caught, host, root } = mount(
    baseProps({
      emptyStateModel: {
        showServerDisconnected: true,
        serverDisconnectedCopy: "The server disconnected.",
      },
    })
  );

  assert.equal(caught, null, `must not throw: ${caught?.message}`);
  assert.match(host.textContent, /The server disconnected\./);

  act(() => root.unmount());
  host.remove();
});

test("an active session still renders the transcript pane (sessionView non-null path unaffected)", () => {
  const { caught, host, root } = mount(
    baseProps({
      session: {
        active_thread_id: "thread-1",
        transcript: [],
        provider: "claude",
      },
      sessionView: {
        approval: null,
        canCompose: true,
        canWrite: true,
      },
    })
  );

  assert.equal(caught, null, `must not throw: ${caught?.message}`);

  act(() => root.unmount());
  host.remove();
});

test("remote transcript file links copy relay paths instead of opening a local editor", async () => {
  const copied = [];
  Object.defineProperty(navigator, "clipboard", {
    configurable: true,
    value: { writeText: async (text) => copied.push(text) },
  });
  const { caught, host, root } = mount(baseProps({
    session: {
      active_thread_id: "thread-1",
      current_cwd: "/relay/repo",
      provider: "claude",
      transcript: [{
        item_id: "file-links",
        kind: "agent_text",
        status: "completed",
        text: "[absolute](/relay/repo/a.js:10) [relative](src/a.js:3)",
      }],
    },
    sessionView: { approval: null, canCompose: true, canWrite: true },
  }));
  try {
    assert.equal(caught, null);
    assert.equal(host.querySelectorAll('a[href^="vscode:"]').length, 0);
    const links = host.querySelectorAll('.markdown-file-link[role="button"]');
    assert.equal(links.length, 2);
    await act(async () => {
      links[0].click();
      links[1].dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    });
    assert.deepEqual(copied, ["/relay/repo/a.js:10", "src/a.js:3"]);
  } finally {
    act(() => root.unmount());
    host.remove();
    delete navigator.clipboard;
  }
});

// Everything the transcript holds is in the terminal too, so nothing is repeated under it.
test("terminal mode shows nothing from the transcript under the terminal", () => {
  setSessionTerminalMode("tui", true, "remote:r1");
  const { caught, host, root } = mount(baseProps({
    currentState: { remoteAuth: { relayId: "r1" } },
    session: {
      active_thread_id: "tui",
      provider: "codex",
      native_terminal_providers: ["codex"],
      transcript: [
        { item_id: "u", kind: "user_text", text: "hello" },
        { item_id: "r", kind: "review_result_line", review: { parent_provider: "codex" }, round: { verdict: "approve" } },
      ],
    },
    sessionView: { approval: null, canCompose: true, canWrite: true },
  }));
  try {
    assert.equal(caught, null);
    assert.doesNotMatch(host.textContent, /The remote session is live|hello|Result sent to/);
    assert.equal(host.querySelector(".session-presentation-cards")?.childElementCount, 0, "nothing to show, so the strip under the terminal takes no room");
  } finally {
    act(() => root.unmount());
    host.remove();
    setSessionTerminalMode("tui", false, "remote:r1");
  }
});
