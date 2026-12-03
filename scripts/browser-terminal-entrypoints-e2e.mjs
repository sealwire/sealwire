import assert from "node:assert/strict";
import path from "node:path";
import os from "node:os";
import { launchBrowser } from "./e2e/harness/browser.mjs";
import { getFreePort } from "./e2e/harness/ports.mjs";
import { spawnManagedProcess, stopManagedProcess, waitForHealth } from "./e2e/harness/process.mjs";

const ROOT = process.cwd();
const models = {
  codex: [{ model: "gpt-6-luna", display_name: "GPT-6-Luna", is_default: true }],
  claude_code: [{ model: "haiku", display_name: "Haiku", is_default: true }],
};
const threads = [
  { id: "original", name: "Original", provider: "codex" },
  { id: "other", name: "Other Codex", provider: "codex" },
  { id: "restricted", name: "Restricted Claude", provider: "claude_code" },
  { id: "pi", name: "Pi", provider: "pi" },
].map((thread) => ({ ...thread, cwd: ROOT, source: thread.provider, status: "idle", updated_at: 1 }));
function snapshot(thread = threads[0], settings = {}) {
  return {
    active_thread_id: thread.id, active_turn_id: null, provider: thread.provider,
    native_terminal_providers: ["codex", "claude_code"], current_cwd: ROOT,
    current_status: "idle", approval_policy: "on-request", sandbox: "workspace-write",
    model: models[thread.provider]?.[0]?.model, available_models: models[thread.provider] || [],
    reasoning_effort: "medium", service_ready: true, provider_connected: true,
    provider_status: [{ provider: thread.provider, connected: true, status: "connected" }],
    allowed_roots: [ROOT], device_records: [], paired_devices: [], logs: [],
    pending_approvals: [], pending_ask_user_questions: [], pending_pairing_requests: [],
    transcript: [], transcript_truncated: false, thread_activity: [], ...settings,
  };
}
async function routeApi(page) {
  await page.addInitScript(() => {
    const realFetch = window.fetch;
    window.fetch = (input, init) => {
      if (String(input).includes("/api/session/terminal/stream")) {
        return Promise.resolve(new Response(new ReadableStream({
          start(controller) { init.signal.addEventListener("abort", () => controller.error(new DOMException("Aborted", "AbortError")), { once: true }); },
        }), { headers: { "Content-Type": "application/x-ndjson" } }));
      }
      return realFetch(input, init);
    };
  });
  const starts = [], opens = [], settings = [], views = [];
  let live = snapshot();
  // Each case is a fresh relay: a view saved in one case must not leak into the next.
  const localThreads = threads.map((thread) => ({ ...thread }));
  const respond = (route, data) => route.fulfill({ contentType: "application/json", body: JSON.stringify({ ok: true, data }) });
  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const { pathname } = new URL(request.url());
    if (pathname === "/api/stream") return route.abort();
    if (pathname === "/api/session") return respond(route, live);
    if (pathname === "/api/providers") return respond(route, ["codex", "claude_code", "cursor", "opencode", "pi"]);
    const provider = pathname.match(/^\/api\/providers\/([^/]+)\/models$/)?.[1];
    if (provider) return respond(route, models[provider] || []);
    if (pathname === "/api/threads") return respond(route, { threads: localThreads });
    if (pathname === "/api/session/start") {
      const body = request.postDataJSON();
      starts.push(body);
      live = snapshot({ id: `created-${starts.length}`, provider: body.provider }, { approval_policy: body.approval_policy, sandbox: body.sandbox });
      if (body.provider === "claude_code" && body.initial_prompt) {
        live.active_turn_id = "initial-turn";
        const initial = live;
        setTimeout(() => { initial.active_turn_id = null; }, 1400);
      }
      localThreads.push({ id: live.active_thread_id, provider: body.provider, name: "New terminal", cwd: ROOT, status: "idle", updated_at: 2 });
      return respond(route, live);
    }
    if (pathname === "/api/session/settings") settings.push(request.postDataJSON());
    const viewThreadId = pathname.match(/^\/api\/threads\/([^/]+)\/presentation$/)?.[1];
    if (viewThreadId) {
      const { terminal } = request.postDataJSON();
      views.push([viewThreadId, terminal]);
      const row = localThreads.find((thread) => thread.id === viewThreadId);
      if (row) row.terminal = terminal;
      return respond(route, { thread_id: viewThreadId, terminal });
    }
    const threadId = new URL(request.url()).searchParams.get("thread_id");
    const transcriptThreadId = pathname.match(/^\/api\/threads\/([^/]+)\/transcript$/)?.[1];
    if (transcriptThreadId) {
      const thread = localThreads.find((thread) => thread.id === transcriptThreadId);
      return respond(route, { thread_id: transcriptThreadId, entries: [], prev_cursor: null, thread_state: { ...snapshot(thread), settings_writable: true } });
    }
    if (pathname === "/api/session/view") return respond(route, snapshot(threads.find((thread) => thread.id === threadId)));
    if (pathname === "/api/session/terminal/open") {
      const body = request.postDataJSON();
      assert.equal(live.active_turn_id, null, "wait until the initial SDK turn finishes");
      opens.push(body);
      if (body.thread_id === "restricted") return route.fulfill({ status: 400, contentType: "application/json", body: JSON.stringify({ ok: false, error: { message: "Claude terminal requires Full access (YOLO)" } }) });
      return respond(route, { thread_id: body.thread_id, terminal_id: "pty", offset: 1, data: Buffer.from("Sealwire native TUI\r\n").toString("base64"), cols: 80, rows: 20, reset: true, exited: false });
    }
    if (pathname === "/api/session/terminal/read") return respond(route, { thread_id: threadId, terminal_id: "pty", offset: 1, cols: 80, rows: 20, data: "", reset: false, exited: false });
    return respond(route, []);
  });
  return { starts, opens, settings, views };
}
async function choose(page, provider, presentation, model) {
  await page.locator("#launch-start-session-dialog-model").click();
  const back = page.locator(".model-picker-back");
  if (await back.isVisible()) await back.click();
  const row = page.locator(`[data-provider-row="${provider}${presentation === "terminal" ? ":terminal" : ""}"]`);
  await row.click();
  await page.locator(`.model-picker-layer [data-provider="${provider}"][data-value="${model}"]`).click();
}
async function showSidebar(page) {
  if (!await page.locator("#open-start-session-dialog").isVisible()) {
    if (await page.locator("#go-console-home").isVisible()) await page.locator("#go-console-home").click();
    else await page.locator("#toggle-left-panel").click();
    await page.locator("#open-start-session-dialog").waitFor({ state: "visible" });
  }
}
// What is actually on screen, not the DOM: a collapsed box is clipped, not removed.
async function composerState(page) {
  return page.evaluate(() => {
    const box = document.querySelector("#message-input").getBoundingClientRect();
    const toggle = document.querySelector("#composer-collapse-mount .composer-collapse-toggle");
    const send = document.querySelector("#send-button").getBoundingClientRect();
    return {
      boxVisible: box.width > 40 && box.height > 10,
      sendVisible: send.width > 0,
      toggle: toggle ? { expanded: toggle.getAttribute("aria-expanded"), text: toggle.textContent, visible: toggle.getBoundingClientRect().width > 0 } : null,
      switchOnPage: document.querySelectorAll(".session-presentation [aria-pressed]").length,
      formHeight: Math.round(document.querySelector("#message-form .composer-inner").getBoundingClientRect().height),
      caretInBox: document.activeElement?.id === "message-input",
    };
  });
}
async function runCase(browser, origin, mobile, locale) {
  const context = await browser.newContext({ locale, serviceWorkers: "block", viewport: mobile ? { width: 390, height: 844 } : { width: 1280, height: 900 }, isMobile: mobile, hasTouch: mobile });
  const page = await context.newPage();
  const errors = [];
  page.on("pageerror", (error) => errors.push(error.message));
  page.setDefaultTimeout(10000);
  const calls = await routeApi(page);
  try {
    await page.goto(origin);
    console.log("loaded", mobile, locale);
    await page.locator("#open-start-session-dialog").click();
    await page.locator("#launch-start-session-dialog-model").click();
    // A phone initially shows models in place of providers; use its Back row.
    const back = page.locator(".model-picker-back");
    if (await back.isVisible()) await back.click();
    for (const provider of ["codex", "claude_code"]) {
      const row = page.locator(`[data-provider-row="${provider}:terminal"]`);
      await row.scrollIntoViewIfNeeded();
      const visible = await row.locator(".context-menu-label").evaluate((node) => ({ width: node.clientWidth, scroll: node.scrollWidth, text: node.textContent }));
      assert.ok(visible.width > 0 && visible.scroll <= visible.width + 1, JSON.stringify(visible));
      assert.match(visible.text, /terminal|终端/i);
      await row.locator(".provider-terminal-badge").waitFor({ state: "visible" });
      assert.equal(await page.locator(`[data-provider-row="${provider}"] .provider-terminal-badge`).count(), 0);
    }
    const shot = path.join(os.tmpdir(), `sealwire-terminal-launch-${mobile ? "phone" : "desktop"}-${locale}.png`);
    await page.screenshot({ path: shot });
    await page.keyboard.press("Escape");
    console.log("menu verified", shot);
    await choose(page, "claude_code", "terminal", "haiku");
    const dialog = page.locator("#launch-start-session-dialog");
    assert.match(await dialog.textContent(), /YOLO/);
    assert.match(await dialog.locator("#launch-start-session-dialog-approval").textContent(), /Full access|完全访问/);
    if (mobile) await dialog.locator("#launch-start-session-dialog-start-prompt").fill("Initial prompt exactly once");
    await dialog.locator('#launch-start-session-dialog-start').click();
    await page.locator('.session-presentation[data-session-mode="terminal"] .xterm').waitFor();
    await page.waitForFunction(() => document.querySelector(".native-terminal-status")?.textContent?.match(/Live terminal|终端已连接/));
    assert.equal(calls.starts.length, 1);
    assert.equal(calls.starts[0].provider, "claude_code");
    assert.equal(calls.starts[0].approval_policy, "bypass");
    assert.equal(calls.starts[0].sandbox, "danger-full-access");
    assert.equal(calls.starts[0].initial_prompt, mobile ? "Initial prompt exactly once" : null);
    assert.equal(calls.opens[0].thread_id, "created-1");
    assert.deepEqual(calls.views, [["created-1", true]], "a terminal launch saves its view on the relay");
    const expandLabel = locale.startsWith("zh") ? "展开输入框" : "Expand message box";
    const collapseLabel = locale.startsWith("zh") ? "收起输入框" : "Collapse message box";
    const inTerminal = await composerState(page);
    assert.equal(inTerminal.switchOnPage, 0, "switching view lives in the menus, not on the page");
    // A phone keeps the box open: typing into the terminal there is the harder way in.
    assert.equal(inTerminal.boxVisible, mobile, JSON.stringify(inTerminal));
    // Keys typed now must not land in a box nobody can see.
    if (!inTerminal.boxVisible) assert.equal(inTerminal.caretInBox, false, "a collapsed box must not keep the caret");
    assert.equal(inTerminal.sendVisible, mobile, JSON.stringify(inTerminal));
    assert.deepEqual(inTerminal.toggle, { expanded: String(mobile), text: mobile ? collapseLabel : expandLabel, visible: true });
    await page.screenshot({ path: path.join(os.tmpdir(), `sealwire-terminal-composer-${mobile ? "phone" : "desktop"}-${locale}.png`) });
    await page.locator("#composer-collapse-mount .composer-collapse-toggle").click();
    const toggled = await composerState(page);
    assert.equal(toggled.boxVisible, !mobile, JSON.stringify(toggled));
    assert.equal(toggled.toggle.expanded, String(!mobile));
    if (!mobile) {
      assert.equal(await page.evaluate(() => document.activeElement?.id), "message-input", "opening the box puts the caret in it");
      await page.screenshot({ path: path.join(os.tmpdir(), `sealwire-terminal-composer-expanded-${locale}.png`) });
      await page.locator("#composer-collapse-mount .composer-collapse-toggle").click();
      assert.equal((await composerState(page)).boxVisible, false);
      // Focus reaching the hidden box (a prefill, Tab) opens it again.
      await page.locator("#message-input").focus();
      await page.waitForFunction(() => document.querySelector("#message-input").getBoundingClientRect().height > 10);
      await page.locator("#composer-collapse-mount .composer-collapse-toggle").click();
      assert.ok(inTerminal.formHeight < toggled.formHeight, `${inTerminal.formHeight} < ${toggled.formHeight}`);
    } else {
      await page.locator("#composer-collapse-mount .composer-collapse-toggle").click();
    }
    const conversationLabel = locale.startsWith("zh") ? "在对话中打开" : "Open in conversation";
    await page.locator('.session-tab[data-thread-id="created-1"] .provider-terminal-badge').waitFor();
    await page.locator('.session-tab[data-thread-id="created-1"]').click({ button: "right" });
    const menuLabels = await page.getByRole("menuitem").allTextContents();
    assert.match(menuLabels[0], /Rename|重命名/);
    assert.equal(menuLabels[1], conversationLabel);
    await page.screenshot({ path: path.join(os.tmpdir(), `sealwire-terminal-tab-menu-${locale}.png`) });
    await page.getByRole("menuitem", { name: conversationLabel, exact: true }).click();
    await page.locator('.session-presentation[data-session-mode="conversation"]').waitFor();
    const inConversation = await composerState(page);
    assert.equal(inConversation.boxVisible, true, JSON.stringify(inConversation));
    assert.equal(inConversation.toggle, null, "only terminal mode collapses the box");
    assert.equal(await page.locator('.session-tab[data-thread-id="created-1"] .provider-terminal-badge').count(), 0);
    await page.locator('.session-tab[data-thread-id="created-1"]').click({ button: "right" });
    const terminalLabel = locale.startsWith("zh") ? "在终端中打开" : "Open in terminal";
    await page.getByRole("menuitem", { name: terminalLabel, exact: true }).click();
    await page.locator('.session-presentation[data-session-mode="terminal"]').waitFor();
    assert.deepEqual(calls.views.slice(1, 3), [["created-1", false], ["created-1", true]], "each menu switch is saved");
    // A reload keeps the saved view: the page reads it back off the session list.
    await page.reload();
    await page.locator('.session-presentation[data-session-mode="terminal"]').waitFor();
    await page.waitForFunction(() => document.querySelector("#composer-collapse-mount .composer-collapse-toggle"));
    assert.equal((await composerState(page)).boxVisible, mobile, "re-entering terminal mode starts collapsed again");
    await showSidebar(page);
    await page.locator("#open-start-session-dialog").click();
    await choose(page, "codex", "terminal", "gpt-6-luna");
    await page.locator("#launch-start-session-dialog-start-prompt").fill("Codex first prompt once");
    await page.locator("#launch-start-session-dialog-start").click();
    await page.waitForFunction(() => location.search.includes("created-2"));
    await page.waitForFunction(() => document.querySelector(".native-terminal-status")?.textContent?.match(/Live terminal|终端已连接/));
    assert.equal(calls.starts.length, 2);
    assert.equal(calls.starts[1].provider, "codex");
    assert.equal(calls.starts[1].initial_prompt, "Codex first prompt once");
    assert.equal(calls.opens.at(-1).thread_id, "created-2");
    await showSidebar(page);
    if (!mobile) {
      const createdRow = page.locator('#threads-list [data-thread-id="created-2"]');
      await createdRow.locator(".provider-terminal-badge").waitFor();
      await createdRow.click({ button: "right" });
      assert.equal(await page.locator("#terminal-thread-button .context-menu-label").textContent(), conversationLabel);
      const rowOrder = await page.locator("#thread-context-menu-items > button").evaluateAll((nodes) => nodes.map((node) => node.id));
      assert.equal(rowOrder.indexOf("terminal-thread-button"), rowOrder.indexOf("rename-thread-button") + 1);
      await page.screenshot({ path: path.join(os.tmpdir(), `sealwire-terminal-sidebar-menu-${locale}.png`) });
      const badge = await createdRow.locator(".provider-terminal-badge").evaluate((node) => {
        const bounds = node.getBoundingClientRect();
        const mark = node.parentElement.getBoundingClientRect();
        const style = getComputedStyle(node);
        return { width: bounds.width, height: bounds.height, right: bounds.right - mark.right, bottom: bounds.bottom - mark.bottom, color: style.color, background: style.backgroundColor };
      });
      assert.ok(badge.width >= 10 && badge.height >= 8 && badge.right > 0 && badge.bottom > 0, JSON.stringify(badge));
      assert.equal(badge.color, "rgb(105, 237, 159)");
      await page.locator("#terminal-thread-button").click();
      await page.locator('.session-presentation[data-session-mode="conversation"]').waitFor();
      await showSidebar(page);
      assert.equal(await createdRow.locator(".provider-terminal-badge").count(), 0);
    }
    await page.locator('#threads-list [data-thread-id="restricted"]').click({ button: "right" });
    await page.locator("#terminal-thread-button").click();
    await page.locator(".native-terminal-error").waitFor();
    assert.equal(calls.opens.at(-1).thread_id, "restricted");
    assert.match(await page.locator(".native-terminal-error").textContent(), /YOLO/);
    if (!mobile) {
      await showSidebar(page);
      await page.locator('#threads-list [data-thread-id="pi"]').click({ button: "right" });
      assert.equal(await page.locator("#terminal-thread-button").isVisible(), false);
      await page.keyboard.press("Escape");
    }
    assert.equal(calls.settings.length, 0);
    assert.deepEqual(errors, []);
    console.log(JSON.stringify({ pass: true, mobile, locale, shot, starts: calls.starts.length, opens: calls.opens.map((input) => input.thread_id) }));
  } catch (error) {
    await page.screenshot({ path: path.join(os.tmpdir(), "sealwire-terminal-entrypoints-failed.png") });
    console.error({ errors, starts: calls.starts, opens: calls.opens });
    throw error;
  } finally { await context.close(); }
}
const port = await getFreePort(), relayPort = await getFreePort();
const origin = `http://127.0.0.1:${port}`;
const vite = spawnManagedProcess("vite", process.execPath, [path.join(ROOT, "node_modules/vite/bin/vite.js"), "--host", "127.0.0.1", "--port", String(port), "--strictPort"], { RELAY_DEV_RELOAD: "0", RELAY_DEV_SERVER_PORT: String(relayPort) });
let browser;
try {
  await waitForHealth(origin, 30000);
  ({ browser } = await launchBrowser());
  await runCase(browser, origin, false, "zh-CN");
  await runCase(browser, origin, true, "en-US");
} finally { await browser?.close(); await stopManagedProcess(vite); }
