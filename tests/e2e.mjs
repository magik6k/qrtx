#!/usr/bin/env node
// End-to-end test: two real qrtx devices, the static site, and headless
// Chromium playing the phone. The browser's camera is a fake video made from
// the QR codes the devices print to their terminals, so this exercises the
// whole path: terminal QR -> camera scan -> wasm iroh pairing -> tunnel.
//
// usage: node tests/e2e.mjs <path/to/qrtx> [site-dir]
// needs: chromium (or $CHROME), network access to relay.qrtx.lol and the n0 relays
import { spawn, execFileSync } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { mkdtempSync, mkdirSync, readFileSync, writeFileSync, existsSync, rmSync, statSync, readdirSync, chmodSync } from "node:fs";
import http from "node:http";
import net from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";

// argv only applies when run directly; importers get the defaults (or env)
const argv = import.meta.main ? process.argv : [];
const QRTX = path.resolve(process.env.QRTX_BIN ?? argv[2] ?? "target/release/qrtx");
const SITE = path.resolve(argv[3] ?? new URL("../site", import.meta.url).pathname);
const CHROME = process.env.CHROME ?? "chromium";
const TIMEOUT = 120_000;

const tmp = mkdtempSync(path.join(tmpdir(), "qrtx-e2e-"));
const cleanups = [];
const log = (...a) => console.log("[e2e]", ...a);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export async function withTimeout(p, ms, what) {
  let t;
  const timeout = new Promise((_, rej) => (t = setTimeout(() => rej(new Error(`timeout: ${what}`)), ms)));
  try {
    return await Promise.race([p, timeout]);
  } finally {
    clearTimeout(t);
  }
}

// ---------- static site ----------

const MIME = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".wasm": "application/wasm" };

export function serveSite() {
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, "http://x");
    let file = path.join(SITE, decodeURIComponent(url.pathname));
    if (!file.startsWith(SITE)) return res.writeHead(403).end();
    if (url.pathname.endsWith("/")) file = path.join(file, "index.html");
    if (!existsSync(file)) return res.writeHead(404).end();
    res.writeHead(200, { "content-type": MIME[path.extname(file)] ?? "application/octet-stream" });
    res.end(readFileSync(file));
  });
  return new Promise((resolve) => server.listen(0, "127.0.0.1", () => {
    cleanups.push(() => server.close());
    resolve(`http://127.0.0.1:${server.address().port}/`);
  }));
}

// ---------- devices ----------

/** Starts qrtx; resolves once it printed its QR code. */
export function startDevice(name, args, site, { stdin = "ignore", bin = QRTX, env = {} } = {}) {
  const proc = spawn(bin, args, {
    env: { ...process.env, QRTX_SITE: site, QRTX_NAME: name, RUST_LOG: process.env.RUST_LOG ?? "warn", ...env },
    stdio: [stdin === "ignore" ? "ignore" : "pipe", "pipe", "pipe"],
  });
  cleanups.push(() => proc.kill("SIGKILL"));
  const dev = { name, proc, stderr: "", stdout: [], exited: null };
  proc.stdout.on("data", (d) => dev.stdout.push(d));
  dev.exited = new Promise((resolve) => proc.on("exit", (code) => resolve(code)));
  return new Promise((resolve, reject) => {
    proc.stderr.on("data", (d) => {
      dev.stderr += d;
      if (process.env.VERBOSE) process.stderr.write(`[${name}] ${d}`);
      // up to the blank line that ends it, so that the --connect hints are there too
      const m = dev.stderr.match(/(https?:\/\/\S+#Q1\S+)\n(?:.+\n)*\n/);
      if (m && !dev.url) {
        dev.url = m[1];
        dev.qr = parseTerminalQr(dev.stderr);
        resolve(dev);
      }
    });
    proc.on("exit", (code) => reject(new Error(`${name} exited (${code}) before showing a code:\n${dev.stderr}`)));
  });
}

/** Turns the half-block QR the CLI drew back into a module grid. */
function parseTerminalQr(text) {
  const rows = [];
  for (const raw of text.split("\n")) {
    if (!raw.includes("\x1b[38;5;16;48;5;231m")) continue;
    const line = raw.replace(/\x1b\[[0-9;]*m/g, "").replace(/^ {2}/, "");
    const top = [], bottom = [];
    for (const ch of line) {
      top.push(ch === "█" || ch === "▀");
      bottom.push(ch === "█" || ch === "▄");
    }
    rows.push(top, bottom);
  }
  if (!rows.length) throw new Error("no QR code found in output");
  return rows;
}

// ---------- fake camera ----------

/** Writes a y4m video that alternates between the given QR grids. */
function writeY4m(file, grids, { w = 640, h = 480, fps = 10, secondsEach = 2 } = {}) {
  const ySize = w * h, cSize = (w / 2) * (h / 2);
  const frames = grids.map((grid) => {
    const y = Buffer.alloc(ySize, 235);
    const n = grid.length;
    const scale = Math.floor((Math.min(w, h) * 0.8) / n);
    const ox = Math.floor((w - n * scale) / 2), oy = Math.floor((h - n * scale) / 2);
    for (let r = 0; r < n; r++)
      for (let c = 0; c < grid[r].length; c++)
        if (grid[r][c])
          for (let dy = 0; dy < scale; dy++) y.fill(20, (oy + r * scale + dy) * w + ox + c * scale, (oy + r * scale + dy) * w + ox + (c + 1) * scale);
    return Buffer.concat([Buffer.from("FRAME\n"), y, Buffer.alloc(cSize * 2, 128)]);
  });
  const parts = [Buffer.from(`YUV4MPEG2 W${w} H${h} F${fps}:1 Ip A1:1 C420jpeg\n`)];
  for (const f of frames) for (let i = 0; i < fps * secondsEach; i++) parts.push(f);
  writeFileSync(file, Buffer.concat(parts));
}

// ---------- chromium over CDP ----------

export async function startChrome(video) {
  const profile = path.join(tmp, `chrome-${Date.now()}`);
  const args = [
    "--headless=new", "--no-first-run", "--no-default-browser-check", "--disable-gpu",
    `--user-data-dir=${profile}`, "--remote-debugging-port=0",
    "--use-fake-ui-for-media-stream", "--use-fake-device-for-media-stream",
    // proxy auto-detection can hold up the first request for half a minute
    "--no-proxy-server",
    ...(video ? [`--use-file-for-fake-video-capture=${video}`] : []),
    // more flags: space-separated, or a JSON array
    ...(process.env.CHROME_ARGS?.startsWith("[") ? JSON.parse(process.env.CHROME_ARGS)
      : (process.env.CHROME_ARGS ?? "").split(" ").filter(Boolean)),
    "about:blank",
  ];
  const proc = spawn(CHROME, args, { stdio: ["ignore", "ignore", "pipe"] });
  cleanups.push(() => proc.kill("SIGKILL"));
  // a cold start on CI runners can take a while; keep chrome's own words for the error
  let chromeErr = "";
  const wsUrl = await withTimeout(new Promise((resolve, reject) => {
    proc.stderr.on("data", (d) => {
      chromeErr += d;
      const m = chromeErr.match(/DevTools listening on (ws:\/\/\S+)/);
      if (m) resolve(m[1]);
    });
    proc.on("exit", (code) => reject(new Error(`chromium exited (${code}):\n${chromeErr.slice(-2000)}`)));
  }), 60_000, "chromium start").catch((e) => {
    throw new Error(`${e.message}\n--- chromium stderr ---\n${chromeErr.slice(-2000)}`);
  });
  const port = new URL(wsUrl).port;
  const targets = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
  const page = targets.find((t) => t.type === "page");
  const ws = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((r, j) => { ws.onopen = r; ws.onerror = j; });
  let id = 0;
  const pending = new Map();
  ws.onmessage = (ev) => {
    const msg = JSON.parse(ev.data);
    if (msg.id && pending.has(msg.id)) {
      const { resolve, reject } = pending.get(msg.id);
      pending.delete(msg.id);
      msg.error ? reject(new Error(msg.error.message)) : resolve(msg.result);
    } else if (msg.method === "Runtime.consoleAPICalled" && process.env.VERBOSE) {
      console.log("[page]", msg.params.args.map((a) => a.value ?? a.description).join(" "));
    } else if (msg.method === "Runtime.exceptionThrown") {
      console.log("[page exception]", msg.params.exceptionDetails.exception?.description ?? msg.params.exceptionDetails.text);
    }
  };
  const send = (method, params = {}) => new Promise((resolve, reject) => {
    pending.set(++id, { resolve, reject });
    ws.send(JSON.stringify({ id, method, params }));
  });
  const evaluate = async (expression) => {
    const r = await send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
    if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? r.exceptionDetails.text);
    return r.result.value;
  };
  await send("Runtime.enable");
  await send("Page.enable");
  const close = () => { ws.close(); proc.kill("SIGKILL"); };
  // iroh gives its relay probes 3s; some networks take longer to set up the
  // first connection to a host (and an aborted probe starts over next time),
  // or fail the first few quickly
  await evaluate(`Promise.all(${JSON.stringify(RELAY_PINGS)}.map(async (u) => {
    const until = Date.now() + 20000;
    while (Date.now() < until - 1000) {
      // no CORS on /ping: an opaque answer is an answer
      const signal = AbortSignal.timeout(until - Date.now());
      if (await fetch(u, { mode: "no-cors", signal }).then(() => true, () => false)) return;
      await new Promise((r) => setTimeout(r, 1000));
    }
  }))`).catch(() => {});
  return { send, evaluate, close };
}

const RELAY_PINGS = ["aps1-1", "euc1-1", "use1-1", "usw1-1"]
  .map((r) => `https://${r}.relay.n0.iroh.link/ping`)
  .concat("https://relay.qrtx.lol/ping");

export async function waitForPairing(chrome) {
  const start = Date.now();
  let last = "";
  while (Date.now() - start < TIMEOUT) {
    const s = await chrome.evaluate(`(() => {
      const q = window.qrtx;
      if (!q) return null;
      return { phase: q.state.phase, slots: q.state.slots.map(s => [s.status, s.label, s.error]),
               msg: document.querySelector('#message').textContent };
    })()`).catch(() => null);
    if (s) {
      const line = JSON.stringify(s);
      if (line !== last) log("page:", line);
      last = line;
      if (s.phase === "done") return s;
      if (s.phase === "failed") throw new Error(`pairing failed: ${s.msg}`);
    }
    await sleep(250);
  }
  throw new Error("pairing timed out");
}

// ---------- scenarios ----------

async function tcpScenario(site) {
  log("== tcp: listen-tcp <-> connect-tcp, paired through the fake camera");
  const echo = net.createServer((s) => s.pipe(s));
  await new Promise((r) => echo.listen(0, "127.0.0.1", r));
  cleanups.push(() => echo.close());
  const localPort = 20000 + Math.floor(Math.random() * 20000);
  const server = await startDevice("e2e-server", ["listen-tcp", "--host", `127.0.0.1:${echo.address().port}`], site);
  const laptop = await startDevice("e2e-laptop", ["connect-tcp", "--addr", `127.0.0.1:${localPort}`], site);
  log("server code:", server.url);
  log("laptop code:", laptop.url);

  const video = path.join(tmp, "tcp.y4m");
  writeY4m(video, [server.qr, laptop.qr]);
  const chrome = await startChrome(video);
  await chrome.send("Page.navigate", { url: site });
  await withTimeout((async () => { while (!(await chrome.evaluate("!!window.qrtx").catch(() => false))) await sleep(100); })(), 20_000, "page load");
  await chrome.evaluate("document.querySelector('#scan').click()");
  await waitForPairing(chrome);
  chrome.close();

  // two connections through the tunnel, both echoed by the server side
  for (const n of [1, 2]) {
    const payload = randomBytes(256 * 1024);
    const got = await withTimeout(new Promise((resolve, reject) => {
      const chunks = [];
      const sock = net.connect(localPort, "127.0.0.1", () => sock.end(payload));
      sock.on("data", (d) => chunks.push(d));
      sock.on("end", () => resolve(Buffer.concat(chunks)));
      sock.on("error", reject);
    }), 30_000, `tcp echo #${n}`);
    if (!got.equals(payload)) throw new Error(`echo #${n} mismatch: sent ${payload.length}, got ${got.length}`);
    log(`tcp echo #${n} ok (${payload.length} bytes)`);
  }
  server.proc.kill("SIGINT");
  laptop.proc.kill("SIGINT");
}

async function pipeScenario(site) {
  log("== pipe: stdin -> stdout, first code via URL fragment, second pasted");
  const payload = randomBytes(8 * 1024 * 1024);
  const sender = await startDevice("e2e-sender", [], site, { stdin: "pipe" });
  const receiver = await startDevice("e2e-receiver", ["pipe"], site, { stdin: "pipe" });
  receiver.proc.stdin.end(); // nothing to send back
  sender.proc.stdin.on("error", () => {});
  sender.proc.stdin.end(payload);

  const chrome = await startChrome(null);
  // like opening the first code with the phone's camera app
  await chrome.send("Page.navigate", { url: sender.url });
  await withTimeout((async () => { while (!(await chrome.evaluate("!!window.qrtx").catch(() => false))) await sleep(100); })(), 20_000, "page load");
  const hash = await chrome.evaluate("location.hash");
  if (hash) throw new Error("ticket was left in the URL fragment");
  await chrome.evaluate(`document.querySelector('#paste-box').open = true;
    document.querySelector('#paste').value = ${JSON.stringify(receiver.url)};
    document.querySelector('#paste-form').requestSubmit();`);
  await waitForPairing(chrome);
  chrome.close();

  const [codeS, codeR] = await withTimeout(Promise.all([sender.exited, receiver.exited]), 60_000, "pipe processes to exit");
  const got = Buffer.concat(receiver.stdout);
  const sha = (b) => createHash("sha256").update(b).digest("hex").slice(0, 16);
  if (codeS !== 0 || codeR !== 0) throw new Error(`exit codes sender=${codeS} receiver=${codeR}\n${sender.stderr}\n${receiver.stderr}`);
  if (!got.equals(payload)) throw new Error(`payload mismatch: sent ${payload.length} (${sha(payload)}), got ${got.length} (${sha(got)})`);
  log(`pipe ok: ${got.length} bytes, sha256 ${sha(got)}…, both sides exited 0`);
}

async function wrongRolesScenario(site) {
  log("== incompatible roles are refused before anything is set up");
  const a = await startDevice("e2e-a", ["listen-tcp", "--host", "127.0.0.1:1"], site);
  const b = await startDevice("e2e-b", ["listen-tcp", "--host", "127.0.0.1:2"], site);
  const chrome = await startChrome(null);
  await chrome.send("Page.navigate", { url: site });
  await withTimeout((async () => { while (!(await chrome.evaluate("!!window.qrtx").catch(() => false))) await sleep(100); })(), 20_000, "page load");
  await chrome.evaluate(`window.qrtx.addTicket(${JSON.stringify(a.url)}); window.qrtx.addTicket(${JSON.stringify(b.url)});`);
  try {
    await waitForPairing(chrome);
    throw new Error("expected pairing to fail");
  } catch (e) {
    if (!/can't be paired/.test(e.message)) throw e;
    log("refused as expected:", e.message);
  }
  chrome.close();
  a.proc.kill("SIGINT");
  b.proc.kill("SIGINT");
}

async function sshScenario(site) {
  log("== ssh: `qrtx ssh` <-> `qrtx sshd` against a real unprivileged sshd, one session only");
  let sshdBin;
  try {
    sshdBin = execFileSync("sh", ["-c", "command -v sshd"]).toString().trim();
  } catch {
    log("sshd not found, skipping");
    return;
  }
  const dir = path.join(tmp, "ssh");
  mkdirSync(dir);
  for (const k of ["host_key", "client_key"]) execFileSync("ssh-keygen", ["-q", "-t", "ed25519", "-N", "", "-f", path.join(dir, k)]);
  writeFileSync(path.join(dir, "authorized_keys"), readFileSync(path.join(dir, "client_key.pub")));
  const port = 20000 + Math.floor(Math.random() * 20000);
  writeFileSync(path.join(dir, "sshd_config"), [
    `Port ${port}`, "ListenAddress 127.0.0.1", `HostKey ${dir}/host_key`, `PidFile ${dir}/sshd.pid`,
    `AuthorizedKeysFile ${dir}/authorized_keys`, "StrictModes no", "UsePAM no",
    "PasswordAuthentication no", "KbdInteractiveAuthentication no", "",
  ].join("\n"));
  const sshd = spawn(sshdBin, ["-D", "-e", "-f", path.join(dir, "sshd_config")], { stdio: ["ignore", "ignore", "pipe"] });
  let sshdLog = "";
  sshd.stderr.on("data", (d) => (sshdLog += d));
  cleanups.push(() => sshd.kill("SIGKILL"));
  await withTimeout((async () => {
    for (;;) {
      const ok = await new Promise((r) => net.connect(port, "127.0.0.1").on("connect", function () { this.destroy(); r(true); }).on("error", () => r(false)));
      if (ok) return;
      await sleep(100);
    }
  })(), 10_000, `sshd to listen\n${sshdLog}`);

  const server = await startDevice("e2e-sshd", ["sshd", "--host", `127.0.0.1:${port}`], site);
  const client = await startDevice("e2e-ssh", [
    "ssh", "-F", "/dev/null", "-i", path.join(dir, "client_key"), "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes",
    "-o", `UserKnownHostsFile=${dir}/known_hosts`, "-o", "StrictHostKeyChecking=accept-new",
    "e2e-host", "echo hello-from-sshd; uname -s",
  ], site);
  const chrome = await startChrome(null);
  await chrome.send("Page.navigate", { url: site });
  await withTimeout((async () => { while (!(await chrome.evaluate("!!window.qrtx").catch(() => false))) await sleep(100); })(), 20_000, "page load");
  await chrome.evaluate(`window.qrtx.addTicket(${JSON.stringify(server.url)}); window.qrtx.addTicket(${JSON.stringify(client.url)});`);
  await waitForPairing(chrome);
  chrome.close();

  const code = await withTimeout(client.exited, 30_000, "ssh to finish");
  const out = Buffer.concat(client.stdout).toString();
  if (code !== 0 || !out.includes("hello-from-sshd")) throw new Error(`ssh failed (exit ${code}): ${out}\n${client.stderr}\n${sshdLog}`);
  log(`ssh ok: ${JSON.stringify(out.trim())}`);
  const serverCode = await withTimeout(server.exited, 15_000, "qrtx sshd to exit after one session");
  if (serverCode !== 0) throw new Error(`qrtx sshd exited ${serverCode}\n${server.stderr}`);
  if (!existsSync(path.join(dir, "known_hosts")) || !readFileSync(path.join(dir, "known_hosts"), "utf8").startsWith("e2e-host ")) {
    throw new Error("host key was not recorded under the destination name");
  }
  log("qrtx sshd exited by itself after the session; host key recorded as e2e-host");
}

/** Opens the page and adds both codes as if they had been scanned. */
export async function pairViaPage(site, ...urls) {
  const chrome = await startChrome(null);
  await chrome.send("Page.navigate", { url: site });
  await withTimeout((async () => { while (!(await chrome.evaluate("!!window.qrtx").catch(() => false))) await sleep(100); })(), 20_000, "page load");
  await chrome.evaluate(urls.map((u) => `window.qrtx.addTicket(${JSON.stringify(u)});`).join(""));
  try {
    return await waitForPairing(chrome);
  } finally {
    chrome.close();
  }
}

export { cleanups, log, sleep };

async function hangupScenario(site) {
  log("== hangup: SIGHUP to a pipe client (what ssh does to its ProxyCommand) ends a --once server promptly");
  const echo = net.createServer((s) => s.pipe(s));
  await new Promise((r) => echo.listen(0, "127.0.0.1", r));
  cleanups.push(() => echo.close());
  const server = await startDevice("e2e-once", ["listen-tcp", "--once", "--host", `127.0.0.1:${echo.address().port}`], site);
  const client = await startDevice("e2e-client", ["pipe"], site, { stdin: "pipe" });
  await pairViaPage(site, server.url, client.url);
  client.proc.stdin.write("ping\n"); // stdin stays open, like ssh's pipe to its proxy
  await withTimeout((async () => { while (!Buffer.concat(client.stdout).toString().includes("ping")) await sleep(50); })(), 15_000, "echo through the tunnel");
  client.proc.kill("SIGHUP");
  const [s, c] = await withTimeout(Promise.all([server.exited, client.exited]), 5_000, "both sides to exit after SIGHUP");
  if (s !== 0) throw new Error(`--once server exited ${s}\n${server.stderr}`);
  log(`server exited ${s}, client exited ${c}`);
}

async function scriptsScenario(site) {
  log("== send/recv without installing: curl …/send | sh  and  curl …/recv | sh");
  if (!existsSync(path.join(SITE, "send")) || !existsSync(path.join(SITE, "dl", "SHA256SUMS"))) {
    log("site has no generated scripts or binaries (./build.sh scripts bin), skipping");
    return;
  }
  const dir = path.join(tmp, "scripts");
  mkdirSync(dir);
  const input = path.join(dir, "in.bin"), output = path.join(dir, "out.bin");
  const payload = randomBytes(3 * 1024 * 1024);
  writeFileSync(input, payload);
  const env = { XDG_CACHE_HOME: path.join(dir, "cache") };
  const sender = await startDevice("e2e-send", ["-c", `curl -fsSL ${site}send | sh -s -- '${input}'`], site, { bin: "sh", env });
  const receiver = await startDevice("e2e-recv", ["-c", `curl -fsSL ${site}recv | sh -s -- '${output}'`], site, { bin: "sh", env });
  await pairViaPage(site, sender.url, receiver.url);
  const codes = await withTimeout(Promise.all([sender.exited, receiver.exited]), 60_000, "send/recv to exit");
  if (codes.some((c) => c !== 0)) throw new Error(`exit codes ${codes}\n${sender.stderr}\n${receiver.stderr}`);
  if (!readFileSync(output).equals(payload)) throw new Error("received file differs");
  if (existsSync(output + ".part")) throw new Error(".part file left behind");
  if (!/sent in\.bin \(3\.0 MiB/.test(sender.stderr) || !/received out\.bin \(3\.0 MiB/.test(receiver.stderr)) {
    throw new Error(`missing summary lines\n${sender.stderr}\n${receiver.stderr}`);
  }
  log("send/recv ok: 3 MiB, identical, summaries printed");
}

/** `curl https://qrtx.lol` prints usage thanks to control characters in index.html; keep them intact. */
async function curlScenario() {
  log("== index.html keeps its terminal control characters");
  const html = readFileSync(path.join(SITE, "index.html"), "latin1");
  if (!html.startsWith("<!--\r\x1b[2K\x1b[8m")) throw new Error("index.html no longer starts with <!--\\r ESC[2K ESC[8m");
  if (!html.endsWith("<div hidden>\r\x1b[2K\x1b[1A\x1b[2K\x1b[0m")) throw new Error("index.html no longer ends with the erase+reset sequence");
  if (!html.includes("\x1b[H\x1b[2J")) throw new Error("index.html lost the screen clear before the usage text");
  log("ok");
}

const sha = (buf) => createHash("sha256").update(buf).digest("hex");

/** Every file under `dir` as {relative path: sha256}, plus directories as "dir". */
function tree(dir, base = dir, out = {}) {
  for (const name of readdirSync(dir).sort()) {
    const p = path.join(dir, name), rel = path.relative(base, p);
    if (statSync(p).isDirectory()) {
      out[rel + "/"] = "dir";
      tree(p, base, out);
    } else out[rel] = sha(readFileSync(p));
  }
  return out;
}

async function filesScenario(site) {
  log("== send several files and a directory to `qrtx recv DIR/`, then refuse a conflicting second run");
  const dir = path.join(tmp, "files"), src = path.join(dir, "src");
  mkdirSync(path.join(src, "photos", "sub", "empty"), { recursive: true });
  writeFileSync(path.join(src, "a.txt"), randomBytes(100_000));
  writeFileSync(path.join(src, "run.sh"), "#!/bin/sh\necho hi\n");
  chmodSync(path.join(src, "run.sh"), 0o755);
  writeFileSync(path.join(src, "photos", "1.jpg"), randomBytes(2_000_000));
  writeFileSync(path.join(src, "photos", "sub", "2.jpg"), randomBytes(300_000));
  const out = path.join(dir, "out");
  const run = async () => {
    const sender = await startDevice("e2e-sender", ["send", "-y", path.join(src, "a.txt"), path.join(src, "run.sh"), path.join(src, "photos")], site);
    const receiver = await startDevice("e2e-receiver", ["recv", out + "/"], site);
    await pairViaPage(site, sender.url, receiver.url);
    const codes = await withTimeout(Promise.all([sender.exited, receiver.exited]), 60_000, "send/recv to exit");
    return { codes, sender, receiver };
  };
  const first = await run();
  if (first.codes.some((c) => c !== 0)) throw new Error(`exit codes ${first.codes}\n${first.sender.stderr}\n${first.receiver.stderr}`);
  const want = tree(src), got = tree(out);
  if (JSON.stringify(want) !== JSON.stringify(got)) throw new Error(`trees differ:\n${JSON.stringify(want)}\n${JSON.stringify(got)}`);
  if (!(statSync(path.join(out, "run.sh")).mode & 0o100)) throw new Error("exec bit lost");
  log(`ok: ${Object.keys(got).length} entries identical (incl. empty dir, exec bit)`);
  const second = await run();
  if (second.codes[0] === 0 || !/refused: .*already exists/.test(second.sender.stderr)) {
    throw new Error(`second run should be refused: ${second.codes}\n${second.sender.stderr}`);
  }
  log("ok: conflicting second transfer refused before sending");
}

/** Start the page, add one code, wait until the slot is verified. */
async function pageWithDevice(site, url) {
  const chrome = await startChrome(null);
  await chrome.send("Page.navigate", { url: site });
  await withTimeout((async () => { while (!(await chrome.evaluate("!!window.qrtx").catch(() => false))) await sleep(100); })(), 20_000, "page load");
  await chrome.evaluate(`window.qrtx.addTicket(${JSON.stringify(url)})`);
  await withTimeout((async () => {
    while ((await chrome.evaluate("window.qrtx.state.slots[0].status")) !== "ok") await sleep(150);
  })(), 30_000, "device verified");
  return chrome;
}

async function waitPhase(chrome, phase) {
  await withTimeout((async () => {
    for (;;) {
      const s = await chrome.evaluate("JSON.stringify({p: window.qrtx.state.phase, m: document.querySelector('#message').textContent})");
      const { p, m } = JSON.parse(s);
      if (p === phase) return;
      if (p === "failed") throw new Error(`failed: ${m}`);
      await sleep(200);
    }
  })(), 60_000, `phase ${phase}`);
}

async function clickWhenReady(chrome, selector) {
  const sel = JSON.stringify(selector);
  await withTimeout((async () => {
    while (!(await chrome.evaluate(`(() => { const b = document.querySelector(${sel}); return b.checkVisibility() && !b.disabled; })()`))) await sleep(50);
  })(), 10_000, `${selector} to be clickable`);
  await chrome.evaluate(`document.querySelector(${sel}).click()`);
}

async function phoneRecvScenario(site) {
  log("== the phone receives two files from `qrtx send`");
  const dir = path.join(tmp, "phone-recv");
  mkdirSync(dir);
  const files = { "a.bin": randomBytes(1_500_000), "notes.txt": Buffer.from("hello from qrtx\n") };
  for (const [n, b] of Object.entries(files)) writeFileSync(path.join(dir, n), b);
  const sender = await startDevice("e2e-sender", ["send", ...Object.keys(files).map((n) => path.join(dir, n))], site);
  const chrome = await pageWithDevice(site, sender.url);
  await chrome.evaluate("document.querySelector('#direct-recv').click()");
  await waitPhase(chrome, "done");
  const got = JSON.parse(await chrome.evaluate(`(async () => JSON.stringify(Object.fromEntries(await Promise.all(
    window.qrtx.state.received.map(async (r) => [r.path, [...new Uint8Array(await crypto.subtle.digest("SHA-256", await r.file.arrayBuffer()))].map((b) => b.toString(16).padStart(2, "0")).join("")])))))()`));
  const links = await chrome.evaluate("document.querySelectorAll('#received a[download]').length");
  chrome.close();
  for (const [n, b] of Object.entries(files)) if (got[n] !== sha(b)) throw new Error(`${n} differs in the browser`);
  const code = await withTimeout(sender.exited, 15_000, "sender exit");
  if (code !== 0) throw new Error(`sender exited ${code}\n${sender.stderr}`);
  log(`ok: ${Object.keys(got).length} files identical in the browser, ${links} save links, sender exited 0`);
}

async function phoneSendScenario(site) {
  log("== the phone sends two files to `qrtx recv DIR/` through the file picker");
  const dir = path.join(tmp, "phone-send"), out = path.join(dir, "out");
  mkdirSync(dir);
  const files = { "photo.jpg": randomBytes(2_500_000), "doc.pdf": randomBytes(10_000) };
  for (const [n, b] of Object.entries(files)) writeFileSync(path.join(dir, n), b);
  const receiver = await startDevice("e2e-receiver", ["recv", out + "/"], site);
  const chrome = await pageWithDevice(site, receiver.url);
  const { root } = await chrome.send("DOM.getDocument");
  const { nodeId } = await chrome.send("DOM.querySelector", { nodeId: root.nodeId, selector: "#files" });
  await chrome.send("DOM.setFileInputFiles", { nodeId, files: Object.keys(files).map((n) => path.join(dir, n)) });
  await clickWhenReady(chrome, "#compose-go");
  await waitPhase(chrome, "done");
  chrome.close();
  const code = await withTimeout(receiver.exited, 15_000, "receiver exit");
  if (code !== 0) throw new Error(`receiver exited ${code}\n${receiver.stderr}`);
  for (const [n, b] of Object.entries(files)) if (!readFileSync(path.join(out, n)).equals(b)) throw new Error(`${n} differs on disk`);
  log("ok: both files on disk and identical, receiver exited 0");
}

async function sendScanScenario(site) {
  log("== send tab: pick photos, scan the code of `qrtx recv` (a sender's first: turned down), sent straight there");
  const dir = path.join(tmp, "send-scan"), out = path.join(dir, "out");
  mkdirSync(dir);
  const files = { "IMG_0001.jpg": randomBytes(2_000_000), "IMG_0002.heic": randomBytes(300_000) };
  for (const [n, b] of Object.entries(files)) writeFileSync(path.join(dir, n), b);
  const wrong = await startDevice("e2e-sender", ["send", path.join(dir, "IMG_0002.heic")], site);
  const pc = await startDevice("e2e-pc", ["recv", out + "/"], site);
  const video = path.join(tmp, "send-scan.y4m");
  writeY4m(video, [wrong.qr, pc.qr]);
  const chrome = await openTab(site, "send", video);
  const { root } = await chrome.send("DOM.getDocument");
  const { nodeId } = await chrome.send("DOM.querySelector", { nodeId: root.nodeId, selector: "#files" });
  await chrome.send("DOM.setFileInputFiles", { nodeId, files: Object.keys(files).map((n) => path.join(dir, n)) });
  await clickWhenReady(chrome, "#compose-scan");
  await waitPhase(chrome, "done");
  const skipped = await chrome.evaluate("document.querySelector('#diag-log').textContent.includes('skipped a send code')");
  chrome.close();
  wrong.proc.kill("SIGINT");
  const code = await withTimeout(pc.exited, 15_000, "receiver exit");
  if (code !== 0) throw new Error(`receiver exited ${code}\n${pc.stderr}`);
  for (const [n, b] of Object.entries(files)) if (!readFileSync(path.join(out, n)).equals(b)) throw new Error(`${n} differs on disk`);
  if (!skipped) throw new Error("the sender's code wasn't turned down");
  log("ok: the sender's code turned down, both files on disk and identical, receiver exited 0");
}

async function recvScanScenario(site) {
  log("== recv tab: scan the code of `qrtx send` instead of showing ours");
  const dir = path.join(tmp, "recv-scan");
  mkdirSync(dir);
  const payload = randomBytes(1_200_000);
  writeFileSync(path.join(dir, "clip.mp4"), payload);
  const pc = await startDevice("e2e-pc", ["send", path.join(dir, "clip.mp4")], site);
  const video = path.join(tmp, "recv-scan.y4m");
  writeY4m(video, [pc.qr]);
  const chrome = await openTab(site, "recv", video);
  // showing our own code first, like a person arriving there would see
  await withTimeout((async () => { while (!(await chrome.evaluate("!!window.qrtx.state.code"))) await sleep(150); })(), 30_000, "our code");
  await clickWhenReady(chrome, "#scan");
  await waitPhase(chrome, "done");
  const got = JSON.parse(await chrome.evaluate(`(async () => JSON.stringify(await Promise.all(window.qrtx.state.received.map(async (r) =>
    [r.path, [...new Uint8Array(await crypto.subtle.digest("SHA-256", await r.file.arrayBuffer()))].map((b) => b.toString(16).padStart(2, "0")).join("")]))))()`));
  chrome.close();
  if (got.length !== 1 || got[0][0] !== "clip.mp4" || got[0][1] !== sha(payload)) throw new Error(`received ${JSON.stringify(got)}`);
  const code = await withTimeout(pc.exited, 15_000, "sender exit");
  if (code !== 0) throw new Error(`sender exited ${code}\n${pc.stderr}`);
  log("ok: the file arrived identical in the browser, sender exited 0");
}

async function pipeCompatScenario(site) {
  log("== send/recv with a plain pipe on the other side (single file), and a refused multi-file send");
  const dir = path.join(tmp, "compat");
  mkdirSync(dir);
  const payload = randomBytes(700_000);
  writeFileSync(path.join(dir, "one.bin"), payload);
  writeFileSync(path.join(dir, "two.bin"), payload);
  // send -> plain pipe stdout
  let a = await startDevice("e2e-send", ["send", path.join(dir, "one.bin")], site);
  let b = await startDevice("e2e-pipe", ["pipe"], site, { stdin: "pipe" });
  b.proc.stdin.end();
  await pairViaPage(site, a.url, b.url);
  let codes = await withTimeout(Promise.all([a.exited, b.exited]), 60_000, "send -> pipe");
  if (codes.some((c) => c !== 0) || !Buffer.concat(b.stdout).equals(payload)) throw new Error(`send -> pipe failed ${codes}\n${a.stderr}\n${b.stderr}`);
  // plain pipe stdin -> recv FILE
  const out = path.join(dir, "got.bin");
  a = await startDevice("e2e-pipe", ["pipe"], site, { stdin: "pipe" });
  a.proc.stdin.end(payload);
  b = await startDevice("e2e-recv", ["recv", out], site);
  await pairViaPage(site, a.url, b.url);
  codes = await withTimeout(Promise.all([a.exited, b.exited]), 60_000, "pipe -> recv");
  if (codes.some((c) => c !== 0) || !readFileSync(out).equals(payload)) throw new Error(`pipe -> recv failed ${codes}\n${a.stderr}\n${b.stderr}`);
  // two files can't go to a plain pipe: refused while pairing
  a = await startDevice("e2e-send2", ["send", path.join(dir, "one.bin"), path.join(dir, "two.bin")], site);
  b = await startDevice("e2e-pipe", ["pipe"], site, { stdin: "pipe" });
  try {
    await pairViaPage(site, a.url, b.url);
    throw new Error("multi-file send to a pipe should be refused");
  } catch (e) {
    if (!/qrtx recv/.test(e.message)) throw e;
  }
  a.proc.kill("SIGINT");
  b.proc.kill("SIGINT");
  log("ok: send -> pipe, pipe -> recv FILE, and multi-file -> pipe refused with a hint");
}

/** Run qrtx without waiting for a QR code (e.g. with --connect). */
function runDevice(name, args, site, { stdin = "ignore", cwd, env = {} } = {}) {
  const proc = spawn(QRTX, args, {
    cwd,
    env: { ...process.env, QRTX_SITE: site, QRTX_NAME: name, RUST_LOG: process.env.RUST_LOG ?? "warn", ...env },
    stdio: [stdin === "ignore" ? "ignore" : "pipe", "pipe", "pipe"],
  });
  cleanups.push(() => proc.kill("SIGKILL"));
  const dev = { name, proc, stderr: "", stdout: [] };
  proc.stdout.on("data", (d) => dev.stdout.push(d));
  proc.stderr.on("data", (d) => (dev.stderr += d));
  dev.exited = new Promise((resolve) => proc.on("exit", resolve));
  return dev;
}

// ---------- our own relay ----------

const RELAY_BIN = path.resolve(process.env.QRTX_RELAY_BIN ?? path.join(path.dirname(QRTX), "qrtx-relay"));

/** qrtx-relay on localhost, plain HTTP. */
async function startRelay(args) {
  const port = 20000 + Math.floor(Math.random() * 20000);
  const proc = spawn(RELAY_BIN, ["--tls", "none", "--http", `127.0.0.1:${port}`, "--quic", "off",
    "--state-dir", path.join(tmp, `relay-${port}`), ...args], { stdio: ["ignore", "ignore", "pipe"] });
  cleanups.push(() => proc.kill("SIGKILL"));
  const relay = { addr: `127.0.0.1:${port}`, proc, log: "" };
  proc.stderr.on("data", (d) => (relay.log += d));
  await withTimeout((async () => {
    while (!relay.log.includes("relay on")) {
      if (proc.exitCode !== null) throw new Error(`qrtx-relay exited:\n${relay.log}`);
      await sleep(100);
    }
  })(), 10_000, "qrtx-relay to start");
  return relay;
}

async function relayScenario(site) {
  log("== our own relay: tunnels go through it with its token, within its limits");
  const relay = await startRelay(["--token", "e2e-token", "--session-limit", "2MiB", "--daily-limit", "100MiB"]);
  const dir = path.join(tmp, "relay");
  mkdirSync(dir);
  // no direct paths: everything has to go through a relay
  const env = { QRTX_RELAY_ONLY: "1" };
  const devices = async (label, size, relayArg, pair) => {
    const payload = randomBytes(size);
    const file = path.join(dir, `${label}.bin`);
    writeFileSync(file, payload);
    const out = path.join(dir, `${label}.got`);
    const with_ = { env: { ...env, ...(relayArg ? { QRTX_RELAY: relayArg } : {}) } };
    const receiver = await startDevice(`e2e-${label}-recv`, ["recv", out], site, with_);
    const sender = await pair(receiver, file, with_);
    const codes = await withTimeout(Promise.all([sender.exited, receiver.exited]), 90_000, `${label} transfer`);
    const ok = codes.every((c) => c === 0) && existsSync(out) && readFileSync(out).equals(payload);
    return { ok, codes, out: `${receiver.stderr}\n${sender.stderr}`, receiver, sender };
  };
  const viaConnect = (receiver, file, opts) => {
    const ticket = receiver.stderr.match(/qrtx send FILES\.\.\. --connect (\S+)/)?.[1];
    if (!ticket) throw new Error(`no --connect hint printed:\n${receiver.stderr}`);
    return runDevice(`${receiver.name}-sender`, ["send", file, "--connect", ticket], site, opts);
  };
  const via = `via relay ${relay.addr}`;
  const token = `${relay.addr}?token=e2e-token`;

  let r = await devices("relay-small", 1_000_000, token, viaConnect);
  if (!r.ok || !r.receiver.stderr.includes(via) || !r.sender.stderr.includes(via)) {
    throw new Error(`expected a transfer ${via}: exit codes ${r.codes}\n${r.out}\n--- relay ---\n${relay.log}`);
  }
  log("ok: --relay carried a relay-only transfer");

  r = await devices("relay-big", 5_000_000, token, viaConnect);
  if (r.ok || !relay.log.includes("cut a connection: this session used up its 2 MiB")
    || !/refused us: this session used up its 2 MiB|which may have cut it off/.test(r.out)) {
    throw new Error(`expected the relay to cut off 5 MB at 2 MiB: exit codes ${r.codes}\n${r.out}\n--- relay ---\n${relay.log}`);
  }
  log("ok: a transfer over the session limit was cut off, and the devices said why");

  r = await devices("relay-token", 200_000, `${relay.addr}?token=nope`, viaConnect);
  if (!r.ok || !/can't use relay [^:]+:\d+: refused: this relay only serves qrtx/.test(r.out) || r.out.includes(via)) {
    throw new Error(`expected a wrong token to be refused, and the usual relays used: exit codes ${r.codes}\n${r.out}`);
  }
  log("ok: a wrong token is refused, the tunnel goes through the usual relays instead");

  // the page pairs them, with the relay set on the page (the devices don't know it)
  r = await devices("relay-page", 1_000_000, null, async (receiver, file, opts) => {
    const sender = await startDevice(`${receiver.name}-sender`, ["send", file], site, opts);
    const chrome = await startChrome(null);
    try {
      await chrome.send("Page.navigate", { url: site });
      await withTimeout((async () => { while (!(await chrome.evaluate("!!window.qrtx").catch(() => false))) await sleep(100); })(), 20_000, "page load");
      await chrome.evaluate(`(() => {
        document.querySelector("#relay").value = ${JSON.stringify(token)};
        document.querySelector("#relay-form").requestSubmit();
      })()`);
      const shown = await chrome.evaluate(`document.querySelector("#relay-now").textContent`);
      if (shown !== `${relay.addr} · token · plain http, computers only`) throw new Error(`relay setting shows ${JSON.stringify(shown)}`);
      await chrome.evaluate(`window.qrtx.addTicket(${JSON.stringify(receiver.url)}); window.qrtx.addTicket(${JSON.stringify(sender.url)});`);
      const s = await waitForPairing(chrome);
      if (!s.slots.every(([, label]) => label === `linked · ${relay.addr}`)) throw new Error(`slots say ${JSON.stringify(s.slots)}`);
    } finally {
      chrome.close();
    }
    return sender;
  });
  if (!r.ok || !r.receiver.stderr.includes(via) || !r.sender.stderr.includes(via)) {
    throw new Error(`expected the page's relay to carry the tunnel: exit codes ${r.codes}\n${r.out}`);
  }
  log("ok: the relay set on the page carried the tunnel");
}

async function connectScenario(site) {
  log("== no phone: paste the printed --connect command on the other machine");
  const dir = path.join(tmp, "connect");
  mkdirSync(dir);
  const payload = randomBytes(1_200_000);
  writeFileSync(path.join(dir, "data.bin"), payload);
  const sender = await startDevice("e2e-sender", ["send", path.join(dir, "data.bin")], site);
  const hint = sender.stderr.match(/qrtx recv --connect (\S+)/)?.[1];
  if (!hint) throw new Error(`no --connect hint printed:\n${sender.stderr}`);
  const out = path.join(dir, "got.bin");
  const receiver = runDevice("e2e-receiver", ["recv", out, "--connect", hint], site);
  const codes = await withTimeout(Promise.all([sender.exited, receiver.exited]), 60_000, "connect send/recv");
  if (codes.some((c) => c !== 0) || !readFileSync(out).equals(payload)) {
    throw new Error(`exit codes ${codes}\n${sender.stderr}\n${receiver.stderr}`);
  }
  log("ok: recv --connect got the file, both exited 0");

  // the side running --connect is the one that has to accept here (listen-tcp never dials)
  const echo = net.createServer((s) => s.pipe(s));
  await new Promise((r) => echo.listen(0, "127.0.0.1", r));
  cleanups.push(() => echo.close());
  const localPort = 20000 + Math.floor(Math.random() * 20000);
  const laptop = await startDevice("e2e-laptop", ["connect-tcp", "--addr", `127.0.0.1:${localPort}`], site);
  const t = laptop.stderr.match(/qrtx --connect (\S+) listen-tcp/)?.[1];
  if (!t) throw new Error(`no listen-tcp hint printed:\n${laptop.stderr}`);
  const server = runDevice("e2e-server", ["--connect", t, "listen-tcp", "--host", `127.0.0.1:${echo.address().port}`], site);
  const bytes = randomBytes(100_000);
  const got = await withTimeout((async () => {
    for (;;) {
      try {
        return await new Promise((resolve, reject) => {
          const chunks = [];
          const sock = net.connect(localPort, "127.0.0.1", () => sock.end(bytes));
          sock.on("data", (d) => chunks.push(d));
          sock.on("end", () => resolve(Buffer.concat(chunks)));
          sock.on("error", reject);
        });
      } catch {
        await sleep(300); // the tunnel may still be coming up
      }
    }
  })(), 40_000, "echo through --connect tunnel");
  if (!got.equals(bytes)) throw new Error(`echo mismatch\n${laptop.stderr}\n${server.stderr}`);
  laptop.proc.kill("SIGINT");
  server.proc.kill("SIGINT");
  log("ok: listen-tcp --connect accepted the tunnel, echo went through");
}

// ---------- the page as a sender/receiver with its own code ----------

/** Opens the page on its send or receive tab. */
async function openTab(site, tab, video = null) {
  const chrome = await startChrome(video);
  await chrome.send("Page.navigate", { url: `${site}#${tab}` });
  await withTimeout((async () => {
    while ((await chrome.evaluate("window.qrtx?.state.tab").catch(() => null)) !== tab) await sleep(100);
  })(), 20_000, "page load");
  return chrome;
}

const typeText = (chrome, text) => chrome.evaluate(`(() => {
  const t = document.querySelector("#text");
  t.value = ${JSON.stringify(text)};
  t.dispatchEvent(new Event("input"));
})()`);

/** The code the page shows, checking that what's drawn really is that code. */
async function shownCode(chrome) {
  await withTimeout((async () => { while (!(await chrome.evaluate("!!window.qrtx.state.code && !document.querySelector('#host').hidden"))) await sleep(100); })(), 30_000, "the page to show a code");
  const { url, ticket, decoded } = JSON.parse(await chrome.evaluate(`(async () => {
    const svg = document.querySelector("#host-qr svg").cloneNode(true);
    svg.setAttribute("xmlns", "http://www.w3.org/2000/svg");
    svg.setAttribute("width", 400);
    svg.setAttribute("height", 400);
    const img = new Image();
    img.src = "data:image/svg+xml," + encodeURIComponent(svg.outerHTML);
    await img.decode();
    const ctx = Object.assign(document.createElement("canvas"), { width: 400, height: 400 }).getContext("2d");
    ctx.drawImage(img, 0, 0);
    const rgba = ctx.getImageData(0, 0, 400, 400).data;
    const { decodeQr } = await import(document.querySelector("link[rel=modulepreload]").href);
    const decoded = decodeQr(Uint8Array.from({ length: 160000 }, (_, i) => rgba[4 * i]), 400, 400);
    const { url, ticket } = window.qrtx.state.code;
    return JSON.stringify({ url, ticket, decoded });
  })()`));
  if (decoded !== url) throw new Error(`the QR code reads ${decoded}, not ${url}`);
  return { url, ticket };
}

/** What the page received: snippets as {text}, files as {sha}. */
const receivedBy = async (chrome) => JSON.parse(await chrome.evaluate(`(async () => {
  const hex = async (f) => [...new Uint8Array(await crypto.subtle.digest("SHA-256", await f.arrayBuffer()))].map((b) => b.toString(16).padStart(2, "0")).join("");
  const out = {};
  for (const r of window.qrtx.state.received) out[r.path] = r.text === undefined ? { sha: await hex(r.file) } : { text: r.text };
  return JSON.stringify(out);
})()`));

async function webSendScenario(site) {
  log("== the page sends text and a file, showing its own code; `qrtx recv --connect` takes them");
  const dir = path.join(tmp, "web-send"), out = path.join(dir, "out");
  mkdirSync(out, { recursive: true });
  const data = randomBytes(1_800_000), text = 'fn main() {\n\tprintln!("żółć 🦀");\n}\n';
  writeFileSync(path.join(dir, "data.bin"), data);
  const chrome = await openTab(site, "send");
  await typeText(chrome, text);
  const { root } = await chrome.send("DOM.getDocument");
  const { nodeId } = await chrome.send("DOM.querySelector", { nodeId: root.nodeId, selector: "#files" });
  await chrome.send("DOM.setFileInputFiles", { nodeId, files: [path.join(dir, "data.bin")] });
  await clickWhenReady(chrome, "#compose-go");
  const { ticket } = await shownCode(chrome);
  const recv = runDevice("e2e-recv", ["recv", "--connect", ticket], site, { cwd: out });
  const code = await withTimeout(recv.exited, 60_000, "recv to exit");
  await waitPhase(chrome, "done");
  if (code !== 0) throw new Error(`recv exited ${code}\n${recv.stderr}`);
  if (Buffer.concat(recv.stdout).toString() !== text) throw new Error(`text on stdout differs: ${Buffer.concat(recv.stdout)}`);
  if (JSON.stringify(tree(out)) !== JSON.stringify({ "data.bin": sha(data) })) throw new Error(`files differ: ${JSON.stringify(tree(out))}`);
  log("ok: the drawn QR decodes; text arrived on stdout, the file on disk, nothing else");

  // a code is good for one pairing
  const again = runDevice("e2e-again", ["recv", "--connect", ticket], site, { cwd: out });
  if ((await withTimeout(again.exited, 60_000, "second recv to exit")) === 0) throw new Error("a used code was accepted again");
  chrome.close();
  log("ok: the same code is refused afterwards");
}

async function webRecvScenario(site) {
  log("== the page receives text, files and a directory, with hostile names and contents");
  const dir = path.join(tmp, "web-recv");
  mkdirSync(path.join(dir, "photos", "sub"), { recursive: true });
  const evil = `<img src=x onerror="window.pwned=1"><script>window.pwned=1</script>`, evilName = "<b onclick=x>.html";
  const files = { [evilName]: Buffer.from(evil), "photos/1.jpg": randomBytes(900_000), "photos/sub/empty": Buffer.alloc(0), "photos/sub/ż.jpg": randomBytes(50_000) };
  for (const [n, b] of Object.entries(files)) writeFileSync(path.join(dir, n), b);
  const chrome = await openTab(site, "recv");
  const { ticket } = await shownCode(chrome);
  const send = runDevice("<i id=evil>name</i>", ["send", "-y", "--connect", ticket, "-t", evil, evilName, "photos"], site, { cwd: dir });
  const code = await withTimeout(send.exited, 60_000, "send to exit");
  if (code !== 0) throw new Error(`send exited ${code}\n${send.stderr}`);
  await waitPhase(chrome, "done");
  const got = await receivedBy(chrome);
  const want = { "snippet.txt": { text: evil }, ...Object.fromEntries(Object.entries(files).map(([n, b]) => [n, { sha: sha(b) }])) };
  if (JSON.stringify(got) !== JSON.stringify(want)) throw new Error(`received ${JSON.stringify(got)}\nwanted ${JSON.stringify(want)}`);
  const page = JSON.parse(await chrome.evaluate(`JSON.stringify({
    shown: document.querySelector("#received .snippet pre").textContent,
    injected: document.querySelectorAll("#received img, #received script, #received b, #evil").length,
    pwned: window.pwned ?? null,
    types: window.qrtx.state.received.map((r) => r.file.type),
  })`));
  if (page.shown !== evil || page.injected || page.pwned) throw new Error(`markup from the sender came alive: ${JSON.stringify(page)}`);
  if (page.types.some((t) => /html|svg|xml/.test(t))) throw new Error(`active content type on a same-origin blob: ${page.types}`);
  log("ok: everything identical, text shown verbatim, no markup interpreted");

  const zip = path.join(dir, "all.zip");
  writeFileSync(zip, Buffer.from(await chrome.evaluate(`(async () => {
    const bytes = new Uint8Array(await (await fetch(document.querySelector("#zip").href)).arrayBuffer());
    let s = "";
    for (let i = 0; i < bytes.length; i += 32768) s += String.fromCharCode(...bytes.subarray(i, i + 32768));
    return btoa(s);
  })()`), "base64"));
  chrome.close();
  const listed = JSON.parse(execFileSync("python3", ["-I", "-c", `
import hashlib, json, sys, zipfile
z = zipfile.ZipFile(sys.argv[1])
assert z.testzip() is None
print(json.dumps({n: hashlib.sha256(z.read(n)).hexdigest() for n in z.namelist()}))`, zip]).toString());
  const inZip = { "snippet.txt": sha(evil), ...Object.fromEntries(Object.entries(files).map(([n, b]) => [n, sha(b)])) };
  if (JSON.stringify(listed) !== JSON.stringify(inZip)) throw new Error(`zip differs: ${JSON.stringify(listed)}`);
  log("ok: save-all zip is valid and complete");
}

async function webWebScenario(site) {
  log("== two browsers showing codes, introduced by a third (the phone)");
  const text = "https://example.com/some/link";
  const a = await openTab(site, "send"), b = await openTab(site, "recv");
  await typeText(a, text);
  await clickWhenReady(a, "#compose-go");
  const codes = [await shownCode(a), await shownCode(b)];
  await pairViaPage(site, codes[0].url, codes[1].url);
  await Promise.all([waitPhase(a, "done"), waitPhase(b, "done")]);
  let got = await receivedBy(b);
  if (got["snippet.txt"]?.text !== text) throw new Error(`got ${JSON.stringify(got)}`);
  if ((await b.evaluate("document.querySelector('#received a[target]')?.href")) !== text) throw new Error("no link to open a received URL");
  a.close();
  log("ok: text went from browser to browser");

  // "Receive more" gives a fresh code; this time whoever scans it sends directly
  await clickWhenReady(b, "#restart");
  await withTimeout((async () => { while ((await b.evaluate("window.qrtx.state.phase")) !== "hosting") await sleep(50); })(), 5_000, "hosting again");
  const next = await shownCode(b);
  if (next.ticket === codes[1].ticket) throw new Error("the code was reused");
  const phone = await pageWithDevice(site, next.url);
  await typeText(phone, "from the phone");
  await clickWhenReady(phone, "#compose-go");
  await Promise.all([waitPhase(phone, "done"), waitPhase(b, "done")]);
  got = await receivedBy(b);
  phone.close();
  b.close();
  if (JSON.stringify(got) !== JSON.stringify({ "snippet.txt": { text: "from the phone" } })) throw new Error(`got ${JSON.stringify(got)}`);
  log("ok: scanned one browser, typed text, sent it there");
}

async function updateScenario() {
  log("== a page cached before a deploy, with one of its files fetched after it");
  const read = (f) => readFileSync(path.join(SITE, f));
  const names = ["index.html", "app.js", "style.css", "zip.js", "pkg/qrtx_web.js", "pkg/qrtx_web_bg.wasm"];
  // two releases whose wasm and js only work with their own counterpart
  const release = (v, importPrefix) => Object.fromEntries(names.map((f) => [f, Buffer.from(
    read(f).toString("latin1").replaceAll(/\?v=\w+/g, `?v=${v}`).replaceAll("__wbg_", importPrefix), "latin1")]));
  const before = release("before", "__wbx_"), after = release("after", "__wbg_");
  for (const evicted of ["pkg/qrtx_web_bg.wasm", "pkg/qrtx_web.js", "app.js"]) {
    let current = before, requests = [];
    const server = http.createServer((req, res) => {
      const f = new URL(req.url, "http://x").pathname.slice(1) || "index.html";
      requests.push(f);
      if (!current[f]) return res.writeHead(404).end();
      const cache = current === before && f === evicted ? "no-store" : "max-age=600";
      res.writeHead(200, { "content-type": MIME[path.extname(f)], "cache-control": cache }).end(current[f]);
    });
    await new Promise((r) => server.listen(0, "127.0.0.1", r));
    cleanups.push(() => server.close());
    const site = `http://127.0.0.1:${server.address().port}/`;
    const chrome = await startChrome(null);
    const ready = (v) => withTimeout((async () => {
      const js = `document.querySelector("script[src]")?.src.endsWith("?v=${v}") && document.querySelector("#diag-log").textContent.includes("our endpoint")`;
      while (!(await chrome.evaluate(js).catch(() => false))) await sleep(100);
    })(), 20_000, `release "${v}" to run (${evicted} evicted)`);
    await chrome.send("Page.navigate", { url: site });
    await ready("before");
    current = after;
    requests = [];
    await chrome.send("Page.navigate", { url: "about:blank" });
    // as if a code was scanned: the ticket has to survive
    const device = await startDevice("e2e-update", ["recv"], site);
    await chrome.send("Page.navigate", { url: device.url });
    await ready("after");
    if (requests[0] !== evicted) throw new Error(`expected the cached page to ask for ${evicted} only, got ${requests}`);
    await withTimeout((async () => { while ((await chrome.evaluate("window.qrtx.state.slots[0].status")) !== "ok") await sleep(100); })(), 30_000, "the scanned device to be verified");
    if ((await chrome.evaluate("location.hash")) !== "") throw new Error("the ticket stayed in the address bar");
    chrome.close();
    device.proc.kill("SIGINT");
    log(`ok: new ${evicted} in an old page: refreshed itself, ticket kept`);
  }
}

const scenarios = {
  update: updateScenario,
  "web-send": webSendScenario, "web-recv": webRecvScenario, "web-web": webWebScenario,
  connect: connectScenario,
  relay: relayScenario,
  compat: pipeCompatScenario,
  files: filesScenario, "phone-recv": phoneRecvScenario, "phone-send": phoneSendScenario,
  "send-scan": sendScanScenario, "recv-scan": recvScanScenario,
  curl: curlScenario, tcp: tcpScenario, pipe: pipeScenario, roles: wrongRolesScenario,
  ssh: sshScenario, hup: hangupScenario, scripts: scriptsScenario,
};
const only = process.env.SCENARIOS?.split(",") ?? Object.keys(scenarios);

if (import.meta.main) {
let failed = false;
try {
  const site = await serveSite();
  log("site at", site, "binary", QRTX);
  for (const name of only) {
    await scenarios[name](site);
  }
  log("all good");
} catch (e) {
  failed = true;
  console.error("[e2e] FAILED:", e.message);
} finally {
  for (const c of cleanups.reverse()) try { c(); } catch {}
  // chromium may still be writing to its profile while it dies
  try { rmSync(tmp, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }); } catch {}
  process.exit(failed ? 1 : 0);
}
}
