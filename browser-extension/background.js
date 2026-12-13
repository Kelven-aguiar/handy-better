// Handy Dictation Target: service worker.
//
// Keeps a Native Messaging connection to Handy and answers its requests:
//   capture -> find the focused editable element of the active tab
//   insert  -> insert text into a captured element (any tab, any frame)
//   release -> forget a captured element
// Transcribed text passes through here but is never stored or logged.

const HOST = "com.pais.handy.dictation_target";
const VERSION = chrome.runtime.getManifest().version;

let port = null;
let reconnectTimer = null;

function browserKind() {
  const brands =
    (navigator.userAgentData && navigator.userAgentData.brands) || [];
  const names = brands.map((b) => b.brand);
  if (names.includes("Microsoft Edge")) return "edge";
  if (names.includes("Google Chrome")) return "chrome";
  if (names.includes("Brave")) return "brave";
  if (names.some((n) => n.startsWith("Opera"))) return "opera";
  if (names.includes("Vivaldi")) return "vivaldi";
  return "chromium";
}

function send(msg) {
  if (port) port.postMessage(msg);
}

function connect() {
  if (port) return;
  clearTimeout(reconnectTimer);
  try {
    port = chrome.runtime.connectNative(HOST);
  } catch (_) {
    port = null;
    scheduleReconnect();
    return;
  }
  port.onMessage.addListener(onMessage);
  port.onDisconnect.addListener(() => {
    void chrome.runtime.lastError; // Handy not running, or host not registered.
    port = null;
    scheduleReconnect();
  });
  send({ type: "hello", browser: browserKind(), version: VERSION });
}

function scheduleReconnect() {
  clearTimeout(reconnectTimer);
  reconnectTimer = setTimeout(connect, 5000);
}

async function onMessage(msg) {
  try {
    if (msg.type === "capture") await capture(msg.id);
    else if (msg.type === "insert") await insert(msg.id, msg.target, msg.text);
    else if (msg.type === "release") await release(msg.target);
  } catch (_) {
    if (msg.type === "capture")
      send({ type: "captured", id: msg.id, target: null });
    if (msg.type === "insert")
      send({ type: "insert_result", id: msg.id, outcome: "failed" });
  }
}

async function capture(id) {
  const [tab] = await chrome.tabs.query({
    active: true,
    lastFocusedWindow: true,
  });
  if (!tab || tab.id == null) {
    send({ type: "captured", id, target: null });
    return;
  }
  // Tabs opened before the extension was installed have no content script
  // yet; injecting is a no-op where it already runs.
  await chrome.scripting
    .executeScript({
      target: { tabId: tab.id, allFrames: true },
      files: ["content.js"],
    })
    .catch(() => {});
  const token = `${id}-${crypto.randomUUID()}`;
  const results = await chrome.scripting.executeScript({
    target: { tabId: tab.id, allFrames: true },
    func: (t) =>
      globalThis.__handyDictation
        ? globalThis.__handyDictation.capture(t)
        : null,
    args: [token],
  });
  const candidates = results.filter((r) => r.result);
  // Prefer the frame that has focus right now; otherwise the most recently
  // focused editable.
  candidates.sort((a, b) => {
    if (a.result.hasFocus !== b.result.hasFocus)
      return a.result.hasFocus ? -1 : 1;
    return b.result.focusedAt - a.result.focusedAt;
  });
  const best = candidates[0];
  const others = candidates.slice(1).map((r) => r.frameId);
  if (others.length) {
    chrome.scripting
      .executeScript({
        target: { tabId: tab.id, frameIds: others },
        func: (t) =>
          globalThis.__handyDictation && globalThis.__handyDictation.release(t),
        args: [token],
      })
      .catch(() => {});
  }
  send({
    type: "captured",
    id,
    target: best
      ? {
          tabId: tab.id,
          windowId: tab.windowId,
          frameId: best.frameId,
          token,
          kind: best.result.kind,
        }
      : null,
  });
}

function isGoneError(e) {
  const m = String((e && e.message) || e);
  return /No tab with id|No frame with id|Frame with ID .* was removed|tab was closed/i.test(
    m,
  );
}

async function insert(id, target, text) {
  let outcome;
  try {
    const [res] = await chrome.scripting.executeScript({
      target: { tabId: target.tabId, frameIds: [target.frameId] },
      func: (t, x) =>
        globalThis.__handyDictation
          ? globalThis.__handyDictation.insert(t, x)
          : "gone",
      args: [target.token, text],
    });
    outcome = (res && res.result) || "failed";
  } catch (e) {
    outcome = isGoneError(e) ? "gone" : "failed";
  }
  send({ type: "insert_result", id, outcome });
}

async function release(target) {
  await chrome.scripting
    .executeScript({
      target: { tabId: target.tabId, frameIds: [target.frameId] },
      func: (t) =>
        globalThis.__handyDictation && globalThis.__handyDictation.release(t),
      args: [target.token],
    })
    .catch(() => {});
}

chrome.runtime.onStartup.addListener(connect);
chrome.runtime.onInstalled.addListener(connect);
chrome.alarms.create("handy-keepalive", { periodInMinutes: 1 });
chrome.alarms.onAlarm.addListener(connect);
connect();
