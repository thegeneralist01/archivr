// Runtime tests for the guarded SingleFile runner: real Node, real Chromium,
// the pinned single-file-cli, and isolated loopback servers behind a recording
// test proxy (standing in for archivr's egress proxy, which maps `*.test` names
// to loopback). Run on the production runtime:
//
//   ARCHIVR_TEST_CHROME=/path/to/chromium \
//   ARCHIVR_SINGLE_FILE_CLI_DIR=/path/to/lib/node_modules/single-file-cli \
//   node --test vendor/singlefile-guard/runner.test.mjs
//
// ARCHIVR_TEST_GUARD_RUNNER=/path/to/archivr-singlefile-guard runs the packaged
// wrapper (with its own Node and CLI) instead of this checkout's runner.mjs.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import os from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";

const runner = fileURLToPath(new URL("./runner.mjs", import.meta.url));
const packaged = process.env.ARCHIVR_TEST_GUARD_RUNNER;
const chrome = process.env.ARCHIVR_TEST_CHROME;
if (!chrome || (!packaged && !process.env.ARCHIVR_SINGLE_FILE_CLI_DIR)) {
  throw new Error("set ARCHIVR_TEST_CHROME and ARCHIVR_SINGLE_FILE_CLI_DIR (or ARCHIVR_TEST_GUARD_RUNNER) to run the guarded runner tests");
}

const servers = [];
const sockets = new Set();
let source, destination, embed, proxy;
let state;

function track(server) {
  servers.push(server);
  server.on("connection", socket => {
    sockets.add(socket);
    socket.on("close", () => sockets.delete(socket));
  });
  return server;
}

async function listen(server) {
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  return server.address().port;
}

const page = (body, head = "") =>
  `<!doctype html><html><head><title>fixture</title>${head}</head><body>${body}</body></html>`;

function send(response, status, headers, body = "") {
  response.writeHead(status, { "cache-control": "no-store", ...headers });
  response.end(body);
}

before(async () => {
  destination = track(http.createServer((request, response) => {
    state.destination.push(request.url);
    send(response, 200, { "content-type": "text/html" }, page("<h1>DESTINATION_MUST_NOT_LOAD</h1>"));
  }));
  embed = track(http.createServer((request, response) => {
    state.embed.push({ url: request.url, cookie: request.headers.cookie ?? null });
    send(response, 200, { "content-type": "text/html" }, page("<p>EMBEDDED_FRAME_CONTENT</p>"));
  }));
  const destinationOrigin = `http://destination.test:${await listen(destination)}`;
  const embedOrigin = `http://embed.test:${await listen(embed)}`;
  let sourceOrigin;
  const pendingSignals = new Set();

  source = track(http.createServer((request, response) => {
    const path = new URL(request.url, "http://x").pathname;
    const visits = (state.visits[path] = (state.visits[path] ?? 0) + 1);
    state.sourceCookies.push(request.headers.cookie ?? null);
    const blocked = `${destinationOrigin}/must-not-load?from=${path.slice(1)}`;
    // Only the fixture's navigation pages (not favicon/resource requests).
    if (!["/favicon.ico", "/resource.svg", "/navigation-signal"].includes(path)) state.expectedBlocked = blocked;
    const html = (body, head) => send(response, 200, { "content-type": "text/html" }, page(body, head));
    switch (path) {
      case "/benign":
        return html(`<h1>AUTHORIZED_SNAPSHOT</h1><iframe src="${embedOrigin}/frame"></iframe>`);
      case "/http-cross":
        return send(response, 302, { location: blocked });
      case "/http-same":
        return send(response, 302, { location: `${sourceOrigin}/benign` });
      case "/js-location":
        return html(`<script>location.href=${JSON.stringify(blocked)}</script><p>SOURCE</p>`);
      case "/js-replace":
        return html(`<script>location.replace(${JSON.stringify(blocked)})</script><p>SOURCE</p>`);
      case "/meta-refresh":
        return html("<p>SOURCE</p>", `<meta http-equiv="refresh" content="0;url=${blocked}">`);
      case "/popup":
        return html(`<h1>AUTHORIZED_SNAPSHOT</h1><script>
          window.open(${JSON.stringify(blocked + "&popup=open")});
          const w = window.open("about:blank"); if (w) w.location = ${JSON.stringify(blocked + "&popup=blank")};
        </script>`);
      case "/navigation-signal":
        pendingSignals.add(response);
        response.on("close", () => pendingSignals.delete(response));
        return;
      case "/resource.svg":
        // SingleFile re-fetches this image while serializing; that is when the
        // page navigates, destroying the snapshot's execution context.
        if (visits > 1) {
          state.snapshotFetches++;
          for (const signal of pendingSignals) signal.end(`${sourceOrigin}/${state.retryPath}-landing`);
          pendingSignals.clear();
          setTimeout(() => send(response, 200, { "content-type": "image/svg+xml" }, "<svg xmlns='http://www.w3.org/2000/svg'/>"), 300);
          return;
        }
        return send(response, 200, { "content-type": "image/svg+xml" }, "<svg xmlns='http://www.w3.org/2000/svg'/>");
      case "/retry-same":
      case "/retry-cross":
        state.retryPath = path.slice(1);
        return html(`<h1>IN_FLIGHT</h1><img src="/resource.svg"><script>
          fetch('/navigation-signal').then(r => r.text()).then(u => location.replace(u));
        </script>`);
      case "/retry-same-landing":
        return html("<h1>AUTHORIZED_SNAPSHOT</h1><p>retried</p>");
      case "/retry-cross-landing":
        // The first visit is the in-page navigation; the guarded retry
        // revisits it, and only then does it redirect away.
        return visits > 1 ? send(response, 302, { location: blocked }) : html("<p>LANDING</p>");
      default:
        return send(response, 404, {});
    }
  }));
  sourceOrigin = `http://source.test:${await listen(source)}`;
  state = { sourceOrigin };

  // Plain-HTTP forward proxy (the browser only gets loopback via the proxy).
  proxy = track(http.createServer((request, response) => {
    const url = new URL(request.url);
    state.proxied.push(url.href);
    if (!url.hostname.endsWith(".test")) return send(response, 403, {});
    const upstream = http.request({
      host: "127.0.0.1", port: url.port, path: url.pathname + url.search, method: request.method,
      headers: { ...request.headers, connection: "close" },
    }, reply => {
      response.writeHead(reply.statusCode, reply.headers);
      reply.pipe(response);
    });
    upstream.on("error", () => send(response, 502, {}));
    request.pipe(upstream);
  }));
  proxy.on("connect", (_request, socket) => socket.destroy());
  state.proxyPort = await listen(proxy);
});

after(async () => {
  for (const socket of sockets) socket.destroy();
  await Promise.all(servers.map(server => new Promise(resolve => server.close(resolve))));
});

async function capture(path) {
  const dir = fs.mkdtempSync(join(os.tmpdir(), "archivr-guard-"));
  const output = join(dir, "page.html");
  const blockedFile = join(dir, "blocked.txt");
  const cookies = join(dir, "cookies.json");
  fs.writeFileSync(cookies, JSON.stringify([{ name: "session", value: "seed-secret", domain: "source.test", path: "/" }]));
  Object.assign(state, { destination: [], embed: [], proxied: [], sourceCookies: [], visits: {}, snapshotFetches: 0 });
  const args = [
    `${state.sourceOrigin}${path}`,
    output,
    `--browser-executable-path=${chrome}`,
    "--browser-headless",
    `--browser-args=${JSON.stringify([`--proxy-server=http://127.0.0.1:${state.proxyPort}`, `--user-data-dir=${join(dir, "profile")}`, ...(process.getuid?.() === 0 || process.env.ARCHIVR_TEST_CHROME_NO_SANDBOX === "1" ? ["--no-sandbox"] : [])])}`,
    "--browser-wait-until=load",
    "--browser-wait-delay=1000",
    "--load-deferred-images=false",
    "--block-scripts=false",
    "--dump-content=false",
    `--browser-cookies-file=${cookies}`,
    `--archivr-allowed-origin=${state.sourceOrigin}`,
    `--archivr-blocked-file=${blockedFile}`,
  ];
  const child = packaged
    ? spawn(packaged, args, { stdio: ["ignore", "pipe", "pipe"] })
    : spawn(process.execPath, [runner, ...args], { stdio: ["ignore", "pipe", "pipe"] });
  let stderr = "";
  child.stderr.on("data", chunk => (stderr += chunk));
  child.stdout.resume();
  const code = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      child.kill("SIGKILL");
      reject(new Error(`runner timed out:\n${stderr}`));
    }, 90_000);
    child.on("exit", code => {
      clearTimeout(timer);
      resolve(code);
    });
  });
  const result = {
    code,
    stderr,
    html: fs.existsSync(output) ? fs.readFileSync(output, "utf8") : null,
    blocked: fs.existsSync(blockedFile) ? fs.readFileSync(blockedFile, "utf8").trim() : null,
  };
  fs.rmSync(dir, { recursive: true, force: true });
  return result;
}

function assertSaved(result) {
  assert.equal(result.code, 0, result.stderr);
  assert.equal(result.blocked, null);
  assert.match(result.html, /AUTHORIZED_SNAPSHOT/);
  assert.doesNotMatch(result.html, /chrome-error|DESTINATION_MUST_NOT_LOAD/);
  assert.deepEqual(state.destination, [], "unapproved destination was requested");
}

function assertBlocked(result) {
  assert.notEqual(result.code, 0);
  assert.equal(result.html, null, "a blocked capture must save nothing");
  assert.equal(result.blocked, state.expectedBlocked);
  assert.deepEqual(state.destination, [], "unapproved destination was requested");
  assert.ok(!state.proxied.some(url => url.includes("destination.test")), "destination reached the proxy");
}

test("benign page with an embedded cross-origin frame is saved", async () => {
  const result = await capture("/benign");
  assertSaved(result);
  // Embedded frames are page resources, not navigations: they load (under
  // the egress proxy) and never abort the capture.
  assert.ok(state.embed.length > 0, "embedded frame was refused");
  assert.ok(state.embed.every(request => request.cookie === null), "page cookie reached another host");
  assert.ok(state.sourceCookies.includes("session=seed-secret"), "approved origin did not get its cookie");
});

test("same-origin HTTP redirect is followed", async () => {
  assertSaved(await capture("/http-same"));
});

test("cross-origin HTTP redirect is blocked before the target", async () => {
  assertBlocked(await capture("/http-cross"));
});

test("JS location assignment is blocked", async () => {
  assertBlocked(await capture("/js-location"));
});

test("JS location.replace is blocked", async () => {
  assertBlocked(await capture("/js-replace"));
});

test("meta refresh is blocked", async () => {
  assertBlocked(await capture("/meta-refresh"));
});

test("popups are refused without aborting the capture", async () => {
  const result = await capture("/popup");
  assertSaved(result);
  assert.match(result.stderr, /refused popup document[^\n]*popup=open/, "window.open(url) popup was not intercepted");
  assert.match(result.stderr, /refused popup document[^\n]*popup=blank/, "about:blank popup navigation was not intercepted");
});

test("forced retry captures the same-origin landing page in a fresh guarded context", async () => {
  const result = await capture("/retry-same");
  assert.ok(state.snapshotFetches > 0, "fixture never re-fetched during snapshot");
  assert.match(result.stderr, /guarded capture retry 1/, "retry path was not exercised");
  assertSaved(result);
  assert.match(result.html, /retried/);
});

test("forced retry that redirects cross-origin is blocked", async () => {
  const result = await capture("/retry-cross");
  assert.ok(state.snapshotFetches > 0, "fixture never re-fetched during snapshot");
  assert.match(result.stderr, /guarded capture retry 1/, "retry path was not exercised");
  assertBlocked(result);
});
