// The qrtx page. Its main job is the phone's: scan two codes, connect to both
// devices, introduce them. It can also send or receive itself, either in place
// of the second device or by showing a code of its own.
import init, * as wasm from "./pkg/qrtx_web.js?v=dev";
import { crc32, zip, zipFits } from "./zip.js?v=dev";

// `./build.sh stamp` turns every ?v=dev into a hash of the site, so that files
// of different versions don't get mixed up in caches.
const VERSION = "?v=dev";
const WASM = new URL("./pkg/qrtx_web_bg.wasm?v=dev", import.meta.url);
const { Node, parseTicket, aDials, decodeQr, setLogger, parseRelay } = wasm;

/**
 * The server ignores that version, so a page from the cache can still get newer
 * files than it asked for (iOS likes to keep the page but not the big wasm).
 * Reloads with everything fetched anew, once; returns only if that's no use.
 */
async function refresh(href) {
  try {
    if (sessionStorage.getItem("refreshed") === VERSION) return;
    sessionStorage.setItem("refreshed", VERSION);
    const ours = performance.getEntriesByType("resource").map((e) => e.name).filter((u) => u.startsWith(location.origin));
    const urls = new Set([location.pathname + location.search, import.meta.url, WASM.href, ...ours]);
    await Promise.all([...urls].map(async (u) => (await fetch(u, { cache: "reload" })).arrayBuffer()));
  } catch {
    return; // offline, or nowhere to remember that we tried
  }
  history.replaceState(null, "", href);
  location.reload();
  await new Promise(() => {});
}
// newer than the page we're in
if (new URL(import.meta.url).search !== VERSION) await refresh(location.href);

const $ = (sel) => document.querySelector(sel);
const els = {
  home: $("#home"),
  choices: [...document.querySelectorAll("#landing .choice")],
  tabs: [...document.querySelectorAll("#tabs button")],
  slotList: $("#slots"),
  slots: [...document.querySelectorAll(".slot")],
  message: $("#message"),
  scan: $("#scan"),
  restart: $("#restart"),
  stopScan: $("#stop-scan"),
  viewfinder: $("#viewfinder"),
  video: $("#video"),
  frame: $("#frame"),
  pasteForm: $("#paste-form"),
  paste: $("#paste"),
  pasteBox: $("#paste-box"),
  relayBox: $("#relay-box"),
  relayForm: $("#relay-form"),
  relay: $("#relay"),
  relayNow: $("#relay-now"),
  pairing: $("#pairing"),
  host: $("#host"),
  hostAlt: $("#host-alt"),
  hostQr: $("#host-qr"),
  hostQrtx: $("#host-qrtx"),
  hostCurl: $("#host-curl"),
  hostLink: $("#host-link"),
  directRecv: $("#direct-recv"),
  composer: $("#composer"),
  text: $("#text"),
  picked: $("#picked"),
  addFiles: $("#add-files"),
  composeScan: $("#compose-scan"),
  files: $("#files"),
  composeGo: $("#compose-go"),
  progress: $("#progress"),
  received: $("#received"),
  share: $("#share"),
  zip: $("#zip"),
  diag: $("#diag"),
  diagLog: $("#diag-log"),
  diagCopy: $("#diag-copy"),
};

// ---------- diagnostics ----------
// Shown in the "Diagnostics" panel. Never put the ticket (or the page URL,
// whose fragment holds it) in here: people paste this into public issues.

const t0 = performance.now();
const logLines = [];
let logDrawQueued = false;
function dlog(msg) {
  logLines.push(`${((performance.now() - t0) / 1000).toFixed(2).padStart(7)}  ${msg}`);
  if (logLines.length > 3000) logLines.splice(0, logLines.length - 3000);
  if (!logDrawQueued) {
    logDrawQueued = true;
    setTimeout(() => {
      logDrawQueued = false;
      els.diagLog.textContent = logLines.join("\n");
    }, 100);
  }
}
window.addEventListener("error", (e) => dlog(`page error: ${e.message} (${e.filename}:${e.lineno})`));
window.addEventListener("unhandledrejection", (e) => dlog(`unhandled rejection: ${errText(e.reason)}`));
els.diagCopy.addEventListener("click", () => copyText(logLines.join("\n"), els.diagCopy, els.diagLog));

/** Copy `text`, reporting on the button; where that's not allowed, select `fallback` instead. */
async function copyText(text, button, fallback) {
  const label = button.textContent;
  try {
    await navigator.clipboard.writeText(text);
    button.textContent = "Copied";
  } catch {
    getSelection().selectAllChildren(fallback);
    button.textContent = "Selected; copy it";
  }
  button.disabled = true; // or a second click would take "Copied" for the label
  setTimeout(() => {
    button.textContent = label;
    button.disabled = false;
  }, 1500);
}

// ---------- who we are ----------

const UA = navigator.userAgent;
const isPhone = /iPhone|Android.*Mobile/.test(UA);
/** What we're called on the page… */
const HERE = isPhone ? "this phone" : "this browser";
/** …and what the other side sees. */
const OUR_NAME = (() => {
  const first = (names) => names.find(([, re]) => re.test(UA))?.[0];
  const os = first([
    ["iPhone", /iPhone/], ["iPad", /iPad/], ["Android", /Android/], ["ChromeOS", /CrOS/],
    ["Windows", /Windows/], ["macOS", /Mac OS X/], ["Linux", /Linux/],
  ]);
  const browser = first([["Edge", /Edg/], ["Firefox", /Firefox|FxiOS/], ["Chrome", /Chrome|CriOS/], ["Safari", /Safari/]]) ?? "browser";
  return os ? `${browser} on ${os}` : browser;
})();

const SLOT_HINTS = [
  ["First computer", "scan the QR code <code>qrtx</code> prints"],
  ["Second computer", "scan the other one"],
];

// tab "scan": introduce two devices, or be the second one ourselves.
//   "collect" (scanning/connecting) -> "pairing" (introducing two devices) or "transfer" (with us)
// tabs "send", "recv": show our own code, or scan the other side's and go
// straight there (a phone sending photos to a computer, say).
//   "compose" (send only) -> "hosting" (code shown) or "target" (scanning theirs) -> "transfer"
// All of them end up "done" or "failed".
const FIRST_PHASE = { scan: "collect", send: "compose", recv: "hosting" };
const state = {
  // the three big buttons, in front of the "scan" tab; set before we load when there's no fragment
  landing: document.documentElement.classList.contains("landing"),
  tab: "scan",
  phase: "collect",
  run: 0, // bumped on every start over, so that leftovers of earlier attempts are ignored
  slots: [emptySlot(), emptySlot()],
  hosting: null,
  code: null,
  direct: false, // send/recv tab, with a device we scanned rather than one that scanned us
  picked: [], // [{path, file}]
  received: [], // [{path, file, crc, text?}]
};
const busy = () => state.phase === "pairing" || state.phase === "transfer";

/** The role a device we scan on the send or recv tab must have. */
const WANTED = { send: "recv", recv: "send" };
const OTHER_SIDE = { send: "receiving", recv: "sending" };

function emptySlot() {
  return { ticket: null, info: null, device: null, dev: null, status: "empty", label: "", error: "" };
}

// our iroh endpoint, once the wasm is loaded; things asked for before then wait
let booted = false, bootDone, nodeReady, nodeFailed;
const booting = new Promise((resolve) => (bootDone = resolve));
const nodePromise = new Promise((resolve, reject) => ([nodeReady, nodeFailed] = [resolve, reject]));

// ---------- rendering ----------

function esc(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
}

const ROLE_TEXT = { pipe: "stdin/stdout", "listen-tcp": "listen-tcp", "connect-tcp": "connect-tcp" };

function renderSlot(i) {
  const s = state.slots[i];
  const el = els.slots[i];
  const title = el.querySelector(".title");
  const sub = el.querySelector(".sub");
  const pill = el.querySelector(".pill");
  const stateAttr = { empty: "", busy: "busy", ok: "ok", done: "done", error: "error" }[s.status];
  el.dataset.state = stateAttr;
  pill.textContent = s.label;
  el.querySelector(".num").textContent = s.status === "done" || s.status === "ok" ? "✓" : s.status === "error" ? "!" : String(i + 1);
  if (s.status === "empty") {
    const [t, hint] = slotHint(i);
    title.textContent = t;
    sub.innerHTML = hint;
    return;
  }
  const id = s.dev?.short ?? s.info?.short ?? "";
  title.textContent = s.dev?.name ?? "Computer " + (i + 1);
  const role = s.dev?.detail || ROLE_TEXT[s.info.role] || s.info.role;
  sub.innerHTML = s.status === "error"
    ? `${esc(s.error)}`
    : `${esc(role)} <span class="id">[${esc(id)}]</span>`;
}

function slotHint(i) {
  if (!state.direct) return SLOT_HINTS[i];
  if (i === 1) return [HERE[0].toUpperCase() + HERE.slice(1), state.tab === "send" ? `sends ${esc(whatWeSend())}` : "receives"];
  const role = WANTED[state.tab];
  return [`The ${OTHER_SIDE[state.tab]} side`, `scan the QR code of <code>qrtx ${role}</code>, or of a browser on ${role === "recv" ? "receive" : "send"}`];
}

function whatWeSend() {
  const n = state.picked.length;
  return [els.text.value.trim() && "text", n && `${n} file${n > 1 ? "s" : ""}`].filter(Boolean).join(" and ");
}

function render() {
  const { tab, phase } = state;
  const collect = phase === "collect";
  const target = phase === "target";
  // on the recv tab, scanning the sender is the other way; on a phone, the likelier one
  const scanOther = tab === "recv" && phase === "hosting";
  document.documentElement.classList.toggle("landing", state.landing);
  els.tabs.forEach((el) => {
    el.setAttribute("aria-selected", el.dataset.tab === tab);
    el.disabled = busy() && el.dataset.tab !== tab;
  });
  els.slotList.hidden = tab !== "scan" && !state.direct;
  state.slots.forEach((_, i) => renderSlot(i));
  const rescan = target && (state.slots[0].status === "empty" || state.slots[0].status === "error");
  els.scan.hidden = !!scanner.stream || !((collect && !bothFilled()) || rescan || scanOther);
  [els.scan.className, els.scan.textContent] =
    !scanOther ? ["primary", "Scan QR code"]
    : isPhone ? ["primary", "Scan sender's code"]
    : ["alt", "…or scan the sender's code"];
  els.pasteBox.hidden = !collect && !target;
  els.relayBox.hidden = !(collect && tab === "scan") && !target;
  els.pairing.dataset.tab = tab;
  els.host.hidden = els.hostAlt.hidden = !(phase === "hosting" && state.code);

  els.restart.hidden =
    phase === "compose" || (phase === "hosting" && tab === "recv") || (collect && !state.slots.some((s) => s.status === "error"));
  els.restart.textContent =
    phase === "done" ? { scan: "Connect two more", send: "Send more", recv: "Receive more" }[tab]
    : phase === "hosting" || target ? "Back"
    : busy() ? "Cancel"
    : "Start over";

  // being the second device ourselves: possible once one that sends or receives is verified
  const solo = collect ? soloDevice() : null;
  els.directRecv.hidden = solo?.dev.role !== "send";
  els.directRecv.textContent = `…or receive on ${HERE}`;
  const sendTo = solo?.dev.role === "recv" ? solo.dev.name : null;
  els.composer.hidden = phase !== "compose" && !sendTo;
  const nothing = composed().length === 0;
  // a phone's own code is of little use: only another phone could scan it
  els.composeScan.hidden = tab !== "send";
  [els.composeScan.className, els.composeScan.textContent] = isPhone ? ["primary", "Scan receiver's code"] : ["alt", "…or scan the receiver's code"];
  els.composeScan.disabled = nothing;
  [els.composeGo.className, els.composeGo.textContent] =
    sendTo ? ["ghost", `Send to ${sendTo}`] // scanning the second device stays the main thing
    : isPhone ? ["alt", "…or show a QR code"]
    : ["primary", "Show QR code"];
  els.composeGo.disabled = nothing;
}

/** The verified device when it's the only one scanned so far. */
function soloDevice() {
  const ok = state.slots.filter((s) => s.status === "ok");
  const empty = state.slots.filter((s) => s.status === "empty" || s.status === "error");
  return ok.length === 1 && empty.length === 1 ? ok[0] : null;
}

function say(text, kind = "") {
  els.message.className = kind;
  els.message.innerHTML = text;
}

function bothFilled() {
  return state.slots.every((s) => s.status !== "empty" && s.status !== "error");
}

// ---------- adding codes ----------

/** Returns true if the code was taken. */
function addTicket(text) {
  if (!booted) {
    booting.then(() => addTicket(text)); // it takes the wasm to read one
    return true;
  }
  const target = state.phase === "target";
  if (state.phase !== "collect" && !target) return false;
  state.landing = false;
  let info;
  try {
    info = parseTicket(text);
  } catch {
    flashMessage("That QR code is not from qrtx.", "warn");
    return false;
  }
  if (target) {
    const want = WANTED[state.tab];
    if (info.role !== want) {
      dlog(`target: skipped a ${info.role} code, want ${want}`);
      flashMessage(`That one doesn't ${want === "recv" ? "receive" : "send"}. Scan the ${OTHER_SIDE[state.tab]} side's code.`, "warn");
      return false;
    }
    if (state.slots[0].status !== "empty" && state.slots[0].status !== "error") return false;
    state.slots[0] = { ...emptySlot(), ticket: text, info, status: "busy", label: "connecting" };
    stopScanner();
    say("Connecting…");
    connectSlot(0, text);
    return true;
  }
  const existing = state.slots.findIndex((s) => s.info?.id === info.id);
  if (existing >= 0 && state.slots[existing].status !== "error") {
    if (!bothFilled()) flashMessage("Already scanned that one. Now scan the other computer.", "warn");
    return false;
  }
  let i = existing >= 0 ? existing : state.slots.findIndex((s) => s.status === "empty");
  if (i < 0) i = state.slots.findIndex((s) => s.status === "error");
  if (i < 0) return false;
  state.slots[i] = { ...emptySlot(), ticket: text, info, status: "busy", label: "connecting" };
  render();
  say(bothFilled() ? "Connecting…" : "Connecting. Scan the other computer meanwhile.");
  if (bothFilled()) stopScanner();
  connectSlot(i, text);
  return true;
}

async function connectSlot(i, ticket) {
  const { short, role, relay } = state.slots[i].info;
  const started = performance.now();
  dlog(`slot ${i + 1}: connecting to ${short} (${role}, relay ${relay ?? "none"})`);
  try {
    const node = await nodePromise;
    const device = await node.connect(ticket);
    dlog(`slot ${i + 1}: ${short} ok after ${((performance.now() - started) / 1000).toFixed(1)}s`);
    if (state.slots[i].ticket !== ticket) {
      device.close(); // replaced meanwhile
      return;
    }
    Object.assign(state.slots[i], { device, dev: device.info(), status: "ok", label: "verified" });
  } catch (e) {
    if (state.slots[i].ticket !== ticket) return;
    Object.assign(state.slots[i], { status: "error", label: "failed", error: errText(e) });
    dlog(`slot ${i + 1}: FAILED after ${((performance.now() - started) / 1000).toFixed(1)}s: ${errText(e)}`);
    say("Couldn't connect. Check that qrtx is still running there, then scan again. Details are under Diagnostics.", "err");
    els.diag.open = true;
  }
  render();
  maybePair();
}

function errText(e) {
  return (e && (e.message || e.toString())) || "unknown error";
}

// ---------- pairing ----------

async function maybePair() {
  const [a, b] = state.slots;
  if (state.phase === "target") {
    // the one we scanned on the send or recv tab: straight on to the transfer
    if (a.status === "ok") direct(state.tab, state.tab === "send" ? composed() : undefined);
    return;
  }
  if (state.phase !== "collect") return;
  if (a.status !== "ok" || b.status !== "ok") {
    const one = state.slots.find((s) => s.status === "ok");
    const other = state.slots.find((s) => s.status === "empty");
    if (one && other) {
      const alt = { send: `, or receive on ${HERE}`, recv: `, or send something from ${HERE}` }[one.dev.role] ?? "";
      say(`Connected to <b>${esc(one.dev.name)}</b>. Now scan the other computer${alt}.`);
    }
    return;
  }
  let aDialsB;
  try {
    aDialsB = aDials(a.dev.role, b.dev.role);
  } catch (e) {
    say(`These two can't be paired: ${esc(errText(e))}.`, "err");
    state.phase = "failed";
    render();
    return;
  }
  state.phase = "pairing";
  stopScanner();
  const [dialer, acceptor] = aDialsB ? [a, b] : [b, a];
  try {
    say("Introducing the computers…");
    setSlot(acceptor, "busy", "pairing");
    setSlot(dialer, "busy", "pairing");
    // the acceptor must know who to let in, and where, before the dialer shows up
    await acceptor.device.pair(dialer.device, false, relaySetting());
    setSlot(acceptor, "busy", "waiting");
    await dialer.device.pair(acceptor.device, true);
    setSlot(dialer, "busy", "dialing");
  } catch (e) {
    fail(e);
    return;
  }
  const results = await Promise.allSettled(
    state.slots.map(async (s) => {
      const r = await s.device.waitConnected();
      setSlot(s, "done", r.direct ? "linked · direct" : r.relay ? `linked · ${r.relay}` : "linked");
      dlog(`slot ${state.slots.indexOf(s) + 1}: tunnel ${r.direct ? "direct" : `via ${r.relay ?? "a relay"}`}`);
      return r;
    }),
  );
  const failed = results.find((r) => r.status === "rejected");
  state.slots.forEach((s) => s.device.close());
  if (failed) {
    results.forEach((r, i) => {
      if (r.status === "rejected") setSlot(state.slots[i], "error", "failed", errText(r.reason));
    });
    fail(failed.reason);
    return;
  }
  state.phase = "done";
  say(`Connected <b>${esc(a.dev.name)}</b> ⇄ <b>${esc(b.dev.name)}</b>. You can close this page. Your data doesn't go through it.`, "ok");
  navigator.vibrate?.([40, 60, 40]);
  render();
}

// ---------- what to send ----------

/** What's in the composer, as the wasm side takes it. */
function composed() {
  const text = els.text.value;
  return [...(text.trim() ? [{ text }] : []), ...state.picked];
}

function addFiles(files) {
  state.picked.push(...files);
  showPicked();
}

function showPicked() {
  els.picked.replaceChildren(
    ...state.picked.map((f) => {
      const remove = make("button", { type: "button", textContent: "×", ariaLabel: `Remove ${f.path}` });
      remove.addEventListener("click", () => {
        state.picked = state.picked.filter((x) => x !== f);
        showPicked();
      });
      return make("li", {}, make("span", { className: "path", textContent: f.path }), size(f.file.size), remove);
    }),
  );
  render();
}

function clearComposer() {
  els.text.value = "";
  state.picked = [];
  showPicked();
}

const asPicked = (file) => ({ path: file.name, file });

/** Dropped files, with the contents of dropped folders. */
async function readDrop(data) {
  // these are only there during the event itself, so grab them before waiting for anything
  const entries = [...data.items].map((item) => item.webkitGetAsEntry?.()).filter(Boolean);
  if (!entries.length) return [...data.files].map(asPicked);
  const out = [];
  const walk = async (entry) => {
    if (entry.isFile) {
      const file = await new Promise((resolve, reject) => entry.file(resolve, reject));
      out.push({ path: entry.fullPath.slice(1), file });
      return;
    }
    const reader = entry.createReader();
    for (;;) {
      // comes in batches, ending with an empty one
      const batch = await new Promise((resolve, reject) => reader.readEntries(resolve, reject));
      if (!batch.length) return;
      for (const e of batch) await walk(e);
    }
  };
  for (const e of entries) await walk(e);
  return out;
}

els.text.addEventListener("input", render);
els.text.addEventListener("keydown", (ev) => {
  if (ev.key === "Enter" && (ev.ctrlKey || ev.metaKey)) els.composer.requestSubmit();
});
els.text.addEventListener("paste", (ev) => {
  // e.g. a screenshot
  if (!ev.clipboardData.files.length) return;
  ev.preventDefault();
  addFiles([...ev.clipboardData.files].map(asPicked));
});
els.addFiles.addEventListener("click", () => els.files.click());
els.files.addEventListener("change", () => {
  const files = [...els.files.files].map(asPicked);
  els.files.value = "";
  addFiles(files);
});
const dragsFiles = (ev) => !els.composer.hidden && ev.dataTransfer?.types.includes("Files");
document.addEventListener("dragover", (ev) => {
  if (!dragsFiles(ev)) return;
  ev.preventDefault();
  els.composer.classList.add("drop");
});
document.addEventListener("dragleave", (ev) => {
  if (!ev.relatedTarget) els.composer.classList.remove("drop");
});
document.addEventListener("drop", async (ev) => {
  els.composer.classList.remove("drop");
  if (!dragsFiles(ev)) return;
  ev.preventDefault();
  try {
    addFiles(await readDrop(ev.dataTransfer));
  } catch (e) {
    flashMessage(`Can't read that: ${esc(errText(e))}`, "warn");
  }
});
els.composer.addEventListener("submit", (ev) => {
  ev.preventDefault();
  const items = composed();
  if (!items.length || busy()) return;
  if (state.tab === "send") host(items);
  else direct("send", items);
});

// ---------- transfers ----------

const MIME = {
  jpg: "image/jpeg", jpeg: "image/jpeg", png: "image/png", gif: "image/gif", webp: "image/webp", heic: "image/heic",
  mp4: "video/mp4", mov: "video/quicktime", mp3: "audio/mpeg", m4a: "audio/mp4", pdf: "application/pdf",
  txt: "text/plain", md: "text/markdown", json: "application/json", zip: "application/zip",
};
// anything else stays opaque, in particular nothing received gets to run as a page of ours
const mimeOf = (name) => MIME[name.split(".").pop().toLowerCase()] ?? "application/octet-stream";
const human = (n) => {
  const u = ["B", "KiB", "MiB", "GiB", "TiB"];
  let i = 0;
  for (; n >= 1024 && i < u.length - 1; i++) n /= 1024;
  return i ? `${n.toFixed(1)} ${u[i]}` : `${n} B`;
};

function make(tag, props = {}, ...children) {
  const el = Object.assign(document.createElement(tag), props);
  el.append(...children);
  return el;
}
const size = (n) => make("span", { className: "size", textContent: human(n) });

/** Follows one transfer: shows its progress, collects what arrives. */
class Transfer {
  files = [];
  summary = "";

  constructor(verb) {
    this.verb = verb;
  }

  onEvent(ev) {
    if (ev instanceof Uint8Array) {
      const f = this.files.at(-1);
      f.parts.push(ev);
      f.crc = crc32(ev, f.crc);
    } else if (ev.t === "file") {
      this.files.push({ path: ev.path, text: ev.text, parts: [], crc: 0 });
    } else if (ev.t === "manifest") {
      this.summary = ev.summary;
      this.show(0, ev.total);
    } else if (ev.t === "progress") {
      this.show(ev.bytes, ev.total);
    }
  }

  show(done, total) {
    els.progress.hidden = false;
    els.progress.querySelector("span").style.width = total ? `${(100 * done) / total}%` : "100%";
    els.progress.querySelector(".label").textContent = `${this.verb}  ${human(done)} / ${human(total)}`;
  }

  async received() {
    return Promise.all(
      this.files.map(async ({ path, text, parts, crc }) => {
        const file = new File(parts, path.split("/").pop(), { type: mimeOf(path) });
        return { path, file, crc, ...(text && { text: await file.text() }) };
      }),
    );
  }
}

const saveLink = ({ file }, label) => make("a", { href: URL.createObjectURL(file), download: file.name, textContent: label });

function showReceived() {
  const files = state.received.filter((r) => r.text === undefined);
  els.received.replaceChildren(
    ...state.received.map((r) => {
      if (r.text === undefined) return make("li", {}, saveLink(r, r.path), size(r.file.size));
      const pre = make("pre", { textContent: r.text });
      const copy = make("button", { type: "button", className: "small", textContent: "Copy" });
      copy.addEventListener("click", () => copyText(r.text, copy, pre));
      const tools = make("div", { className: "tools" }, copy);
      if (/^https?:\/\/\S+$/.test(r.text.trim())) {
        tools.append(make("a", { href: r.text.trim(), target: "_blank", rel: "noopener noreferrer", textContent: "open" }));
      }
      tools.append(saveLink(r, "save"), size(r.file.size));
      return make("li", { className: "snippet" }, pre, tools);
    }),
  );
  els.share.hidden = !(files.length && navigator.canShare?.({ files: files.map((r) => r.file) }));
  els.zip.hidden = !(files.length > 1 && zipFits(state.received));
  if (!els.zip.hidden) els.zip.href = URL.createObjectURL(zip(state.received));
}

function clearReceived() {
  [...els.received.querySelectorAll("a[download]"), els.zip].forEach((a) => URL.revokeObjectURL(a.href));
  els.zip.removeAttribute("href");
  state.received = [];
  showReceived();
  els.progress.hidden = true;
}

els.share.addEventListener("click", () => {
  const files = state.received.filter((r) => r.text === undefined).map((r) => r.file);
  navigator.share({ files }).catch((e) => dlog(`share: ${errText(e)}`));
});

/** A transfer we took part in went through. */
async function finish(transfer, role, peerName) {
  state.received = await transfer.received();
  showReceived();
  state.phase = "done";
  const [verb, prep] = role === "send" ? ["Sent", "to"] : ["Received", "from"];
  say(`${verb} ${esc(transfer.summary)} ${prep} <b>${esc(peerName)}</b>.`, "ok");
  navigator.vibrate?.([40, 60, 40]);
  render();
}

// ---------- in place of the second device ----------

/** Send to or receive from the one device that was scanned. */
async function direct(role, items) {
  const s = soloDevice();
  if (!s) return;
  const me = state.slots.find((x) => x !== s);
  state.phase = "transfer";
  stopScanner();
  try {
    const node = await nodePromise;
    Object.assign(me, {
      ...emptySlot(),
      info: { short: node.id(), role },
      dev: { name: HERE, detail: role === "recv" ? "receives" : "sends", short: node.id() },
      status: "busy",
      label: role === "recv" ? "receiving" : "sending",
    });
    setSlot(s, "busy", role === "recv" ? "sending" : "receiving");
    say(role === "recv" ? "Receiving…" : "Sending…");
    dlog(`direct: ${role} with ${s.dev.short}`);
    await s.device.pairWithUs(node, OUR_NAME, role, relaySetting());
    // the device reports when our tunnel shows up; read that in the background
    const connected = s.device.waitConnected().catch((e) => dlog(`direct: ${errText(e)}`));
    const transfer = new Transfer(role === "recv" ? "receiving" : "sending");
    const onEvent = (ev) => transfer.onEvent(ev);
    await (role === "recv" ? s.device.receive(node, onEvent) : s.device.send(node, items, onEvent));
    await connected;
    s.device.close();
    setSlot(s, "done", role === "recv" ? "sent" : "received");
    setSlot(me, "done", role === "recv" ? "received" : "sent");
    await finish(transfer, role, s.dev.name);
  } catch (e) {
    fail(e);
  }
}

els.directRecv.addEventListener("click", () => direct("recv"));

/** On the send or recv tab: scan the other side's code rather than show ours. */
function scanTarget() {
  if (busy() || state.tab === "scan" || (state.tab === "send" && !composed().length)) return;
  state.run++; // a code we were showing is no more
  state.hosting?.cancel();
  state.hosting = state.code = null;
  state.direct = true;
  state.phase = "target";
  say(`Point the camera at the ${OTHER_SIDE[state.tab]} side's QR code.`);
  render();
  startScanner();
}

els.composeScan.addEventListener("click", scanTarget);

// ---------- showing our own code ----------

/** Be a device ourselves: send `items`, or receive if there are none. */
async function host(items) {
  const run = ++state.run;
  const current = () => run === state.run;
  const role = items ? "send" : "recv";
  const waiting = "Scan with your phone, or use one of these on the other machine (click to copy). Keep this page open.";
  const transfer = new Transfer(items ? "sending" : "receiving");
  let peer = "";
  state.phase = "hosting";
  state.code = null;
  say("Connecting to a relay…");
  render();
  try {
    const node = await nodePromise;
    const hosting = await node.host(OUR_NAME, items, (ev) => {
      if (!current()) return;
      if (ev.t === "scanned") {
        say("Scanned. Continue on the device that did.");
      } else if (ev.t === "left") {
        say(waiting);
      } else if (ev.t === "paired") {
        dlog("hosting: paired");
        peer = ev.name;
        state.phase = "transfer";
        say(`Connected to <b>${esc(peer)}</b>…`);
        render();
      } else {
        transfer.onEvent(ev);
      }
    });
    if (!current()) return hosting.cancel();
    state.hosting = hosting;
    showCode(hosting.code(location.origin + location.pathname), role);
    dlog(`hosting: code shown (${role})`);
    say(waiting);
    render();
    await hosting.run();
    if (current()) await finish(transfer, role, peer);
  } catch (e) {
    if (current()) fail(e);
  }
}

function showCode(code, role) {
  state.code = code;
  const quiet = 4, n = code.rows.length + 2 * quiet;
  let modules = "";
  code.rows.forEach((row, y) => {
    for (const { 0: run, index: x } of row.matchAll(/1+/g)) modules += `M${x + quiet} ${y + quiet}h${run.length}v1h-${run.length}z`;
  });
  els.hostQr.innerHTML = `<svg viewBox="0 0 ${n} ${n}" shape-rendering="crispEdges"><path fill="#fff" d="M0 0h${n}v${n}H0z"/><path fill="#000" d="${modules}"/></svg>`;
  // placeholders go last, where they're easy to replace after pasting
  const [script, rest] = role === "send" ? ["recv", ""] : ["send", " FILES"];
  els.hostQrtx.textContent = `qrtx ${script} --connect ${code.ticket}${rest}`;
  els.hostCurl.textContent = `curl -fsSL ${location.origin}/${script} | sh -s -- --connect ${code.ticket}${rest}`;
  els.hostLink.textContent = code.url;
}

function setSlot(s, status, label, error = "") {
  Object.assign(s, { status, label, error });
  render();
}

function fail(e) {
  dlog(`failed: ${errText(e)}`);
  els.diag.open = true;
  state.phase = "failed";
  state.slots.forEach((s) => {
    if (s.status === "busy") setSlot(s, "error", "failed", errText(e));
  });
  const next = state.tab === "scan" ? "Restart qrtx and scan again." : "";
  say(`Failed: ${esc(errText(e))}. ${next}`, "err");
  render();
}

let flashTimer;
function flashMessage(text, kind) {
  const prev = [els.message.innerHTML, els.message.className];
  say(text, kind);
  clearTimeout(flashTimer);
  flashTimer = setTimeout(() => {
    if (els.message.innerHTML === text) say(prev[0], prev[1]);
  }, 2500);
}

// ---------- camera ----------

const scanner = { stream: null, detector: null, timer: 0, lastText: "" };

async function startScanner() {
  if (state.landing && state.tab === "scan") {
    state.landing = false;
    render();
  }
  if (scanner.stream) return;
  if (!navigator.mediaDevices?.getUserMedia) {
    say("This browser can't use the camera here. Paste the link instead.", "warn");
    els.pasteBox.open = true;
    return;
  }
  try {
    scanner.stream = await navigator.mediaDevices.getUserMedia({
      video: { facingMode: { ideal: "environment" }, width: { ideal: 1280 }, height: { ideal: 1280 } },
      audio: false,
    });
  } catch (e) {
    say(`Camera unavailable (${esc(errText(e))}). You can paste the link instead.`, "warn");
    els.pasteBox.open = true;
    return;
  }
  els.video.srcObject = scanner.stream;
  els.viewfinder.hidden = false;
  els.scan.hidden = true;
  try {
    await els.video.play();
  } catch {}
  if (!scanner.detector && "BarcodeDetector" in window) {
    try {
      const formats = await window.BarcodeDetector.getSupportedFormats();
      if (formats.includes("qr_code")) scanner.detector = new window.BarcodeDetector({ formats: ["qr_code"] });
    } catch {}
  }
  scanLoop();
}

function stopScanner() {
  clearTimeout(scanner.timer);
  scanner.stream?.getTracks().forEach((t) => t.stop());
  scanner.stream = null;
  els.video.srcObject = null;
  els.viewfinder.hidden = true;
  render();
}

async function scanLoop() {
  if (!scanner.stream) return;
  let text = null;
  const v = els.video;
  if (v.readyState >= 2 && v.videoWidth && booted) {
    try {
      text = scanner.detector ? await detectNative(v) : detectWasm(v);
    } catch (e) {
      console.warn("qr detect failed", e);
      scanner.detector = null; // fall back to wasm decoding
    }
  }
  if (text && text !== scanner.lastText) {
    scanner.lastText = text;
    if (addTicket(text)) {
      navigator.vibrate?.(50);
      els.viewfinder.classList.add("hit");
      setTimeout(() => els.viewfinder.classList.remove("hit"), 400);
    }
  }
  if (scanner.stream) scanner.timer = setTimeout(scanLoop, scanner.detector ? 100 : 60);
}

async function detectNative(video) {
  const codes = await scanner.detector.detect(video);
  return codes.map((c) => c.rawValue).find((t) => t) ?? null;
}

function detectWasm(video) {
  // decode the centre square, scaled down: fast enough for live video
  const side = Math.min(video.videoWidth, video.videoHeight);
  const size = Math.min(side, 720);
  const canvas = els.frame;
  if (canvas.width !== size) canvas.width = canvas.height = size;
  const ctx = canvas.getContext("2d", { willReadFrequently: true });
  ctx.drawImage(video, (video.videoWidth - side) / 2, (video.videoHeight - side) / 2, side, side, 0, 0, size, size);
  const rgba = ctx.getImageData(0, 0, size, size).data;
  const luma = new Uint8Array(size * size);
  for (let i = 0, j = 0; j < luma.length; i += 4, j++) {
    luma[j] = (rgba[i] * 77 + rgba[i + 1] * 150 + rgba[i + 2] * 29) >> 8;
  }
  return decodeQr(luma, size, size) ?? null;
}

// ---------- wiring ----------

/** Back to the beginning of the current tab. */
function restart() {
  // there's no undoing half an introduction or transfer; this drops all connections
  if (busy()) return location.reload();
  if (state.direct) stopScanner();
  state.direct = false;
  state.run++;
  state.hosting?.cancel();
  state.hosting = state.code = null;
  state.slots.forEach((s) => s.device?.close());
  state.slots = [emptySlot(), emptySlot()];
  scanner.lastText = "";
  clearReceived();
  if (state.phase === "done") clearComposer(); // otherwise keep it for another try
  state.phase = FIRST_PHASE[state.tab];
  say("");
  render();
  if (state.tab === "recv") host();
}

function setTab(tab) {
  if (busy()) return;
  state.landing = false;
  if (tab !== state.tab) {
    stopScanner();
    state.tab = tab;
    history.replaceState(null, "", `${location.pathname}${location.search}#${tab}`);
    restart();
  }
  render();
  if (tab === "send" && matchMedia("(pointer: fine)").matches) els.text.focus();
}

/**
 * Back to the three buttons, unless that would cut off a transfer. Going back
 * in history doesn't drop scanned devices either: that's also what follows
 * a code being scanned into an open page, in some browsers.
 */
function showLanding(dropScanned = false) {
  if (busy() || state.landing) return;
  if (!dropScanned && state.tab === "scan" && state.slots.some((s) => s.status === "busy" || s.status === "ok")) return;
  stopScanner();
  if (state.tab !== "scan" || state.phase !== "collect" || state.slots.some((s) => s.status !== "empty")) {
    state.tab = "scan";
    restart();
  }
  state.landing = true;
  render();
}

els.choices.forEach((el) =>
  el.addEventListener("click", (ev) => {
    ev.preventDefault();
    if (busy()) return;
    const tab = el.dataset.tab;
    history.pushState(null, "", `${location.pathname}${location.search}#${tab}`);
    setTab(tab);
    // on the phone, introducing means scanning right away
    if (tab === "scan" && isPhone) startScanner();
  }),
);
els.home.addEventListener("click", (ev) => {
  ev.preventDefault();
  if (state.landing || busy()) return;
  history.pushState(null, "", location.pathname + location.search);
  showLanding(true);
});

els.tabs.forEach((el) => el.addEventListener("click", () => setTab(el.dataset.tab)));
els.scan.addEventListener("click", () => (state.tab === "recv" && state.phase === "hosting" ? scanTarget() : startScanner()));
els.stopScan.addEventListener("click", stopScanner);
els.restart.addEventListener("click", restart);
// ---------- relay ----------
// The relay for the tunnel, if the user wants a particular one (their own,
// for big transfers). Kept in this browser.

const RELAY_KEY = "qrtx.relay";

function relaySetting() {
  try {
    return localStorage.getItem(RELAY_KEY) || undefined;
  } catch {
    return undefined;
  }
}

function showRelay() {
  const value = relaySetting();
  els.relayNow.className = "";
  if (!value) {
    els.relayNow.textContent = "auto";
    return;
  }
  try {
    const r = parseRelay(value);
    els.relayNow.textContent = r.host + (r.token ? " · token" : "") + (r.tls ? "" : " · plain http, computers only");
  } catch (e) {
    els.relayNow.textContent = `invalid: ${errText(e)}`;
    els.relayNow.className = "err";
  }
}

els.relayForm.addEventListener("submit", (ev) => {
  ev.preventDefault();
  const value = els.relay.value.trim();
  if (value) {
    try {
      parseRelay(value);
    } catch (e) {
      els.relayNow.textContent = `invalid: ${errText(e)}`;
      els.relayNow.className = "err";
      return;
    }
  }
  try {
    if (value) localStorage.setItem(RELAY_KEY, value);
    else localStorage.removeItem(RELAY_KEY);
  } catch {
    // private mode: it won't stick
  }
  dlog(`relay: ${value ? parseRelay(value).host : "auto"}`);
  showRelay();
});

els.pasteForm.addEventListener("submit", (ev) => {
  ev.preventDefault();
  const text = els.paste.value.trim();
  if (text && addTicket(text)) els.paste.value = "";
});

/**
 * The URL's fragment: `send` or `recv` to open that tab, or the whole link if
 * it holds a ticket, from a code scanned with the phone's camera app. Tickets
 * don't stay in the address bar and history.
 */
function takeFragment() {
  const fragment = location.hash.slice(1), href = location.href;
  if (!fragment || fragment in FIRST_PHASE) return fragment;
  history.replaceState(null, "", location.pathname + location.search);
  return href;
}

/** Act on it. Returns whether it was a ticket we took. */
function openFragment(fragment) {
  if (!fragment || busy()) return false;
  if (fragment in FIRST_PHASE) {
    setTab(fragment);
    return false;
  }
  setTab("scan");
  return addTicket(fragment);
}
// The page may already be open when a code is scanned, links to its own tabs,
// and goes back to the landing with the back button. Both events can come for
// one change; acting on it twice is harmless.
function onNavigate() {
  if (!booted) return;
  const fragment = takeFragment();
  if (!fragment) return showLanding();
  openFragment(fragment);
}
window.addEventListener("hashchange", onNavigate);
window.addEventListener("popstate", onNavigate);

// click a command to copy it
document.querySelectorAll(".cmd").forEach((el) =>
  el.addEventListener("click", async () => {
    if (getSelection().toString()) return; // let people select by hand
    try {
      await navigator.clipboard.writeText(el.querySelector("pre").textContent);
      el.classList.add("copied");
      setTimeout(() => el.classList.remove("copied"), 1200);
    } catch {}
  }),
);

async function boot() {
  const href = location.href;
  const fragment = takeFragment();
  state.landing = !fragment;
  render();
  const keepDots = new URLSearchParams(location.search).has("relaydots");
  dlog(`page ${location.origin}${location.pathname}${keepDots ? " (relaydots)" : ""}`);
  dlog(`browser ${UA}`);
  dlog(
    `secure context ${isSecureContext}, WebAssembly ${typeof WebAssembly !== "undefined"}, WebSocket ${typeof WebSocket !== "undefined"}, ` +
      `BarcodeDetector ${"BarcodeDetector" in window}, camera API ${!!navigator.mediaDevices?.getUserMedia}, online ${navigator.onLine}`,
  );
  try {
    await init({ module_or_path: WASM });
  } catch (e) {
    dlog(`wasm init failed: ${errText(e)}`);
    await refresh(href);
    nodeFailed(e);
    state.landing = false;
    render();
    say(`This browser can't run qrtx (${esc(errText(e))}).`, "err");
    els.scan.disabled = true;
    els.tabs.forEach((el) => (el.disabled = true));
    els.diag.open = true;
    return;
  }
  dlog(`wasm ready after ${((performance.now() - t0) / 1000).toFixed(2)}s`);
  els.relay.value = relaySetting() ?? "";
  showRelay();
  try {
    setLogger((line) => dlog(line), "warn,iroh=debug,iroh_relay=debug,qrtx_web=debug");
  } catch (e) {
    dlog(`no rust logs: ${errText(e)}`);
  }
  booted = true;
  bootDone();
  Node.create(keepDots).then(nodeReady, nodeFailed);
  nodePromise.then((node) => dlog(`our endpoint ${node.id()}`));
  nodePromise.catch((e) => {
    dlog(`networking failed to start: ${errText(e)}`);
    state.landing = false;
    render();
    say(`Couldn't start networking: ${esc(errText(e))}`, "err");
    els.diag.open = true;
  });
  if (openFragment(fragment)) startScanner();
}

// handy for debugging and automated tests
window.qrtx = { state, addTicket, restart };

boot();
