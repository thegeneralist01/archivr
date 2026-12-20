#!/usr/bin/env node
// Guarded SingleFile runner for crawl captures. It takes the `single-file`
// command line plus `--archivr-allowed-origin` and `--archivr-blocked-file`, and
// replaces SingleFile's Puppeteer back end lifecycle (including its
// `handleJSRedirect` retry, which re-navigates without any guard) with one that:
//   - intercepts every request at the browser target, before it is sent;
//   - lets only the approved origin load in the captured tab's main frame,
//     records the first refused top-level URL and saves nothing;
//   - fails every document request of a tab archivr did not open (popups) and
//     leaves tab disposal to browser context teardown, without aborting the capture;
//   - lets embedded frames and subresources load (the loopback egress proxy,
//     enforced by archivr, decides where they may go);
//   - retries a capture whose document navigated, only in a fresh guarded
//     context and only for the approved origin;
//   - never writes a `chrome-error://` page or a snapshot of another origin.
// The page data itself still comes from the pinned single-file-core engine.
import fs from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const PINNED_VERSION = "1.1.49";
const MAX_ATTEMPTS = 3;
const MAX_REDIRECTS = 10;
const CAPTURE_TIMEOUT_MS = 170_000;
const WAIT_STATES = ["networkidle0", "networkidle2", "load", "domcontentloaded"];

export function sameOrigin(url, origin) {
  try {
    const parsed = new URL(url);
    return (parsed.protocol === "http:" || parsed.protocol === "https:") && parsed.origin === origin;
  } catch {
    return false;
  }
}

function guardArgs(argv) {
  const values = {};
  const forwarded = argv.slice(0, 2);
  for (let i = 2; i < argv.length; i++) {
    const match = argv[i].match(/^--archivr-(allowed-origin|blocked-file)(?:=(.*))?$/s);
    if (!match) {
      forwarded.push(argv[i]);
      continue;
    }
    const value = match[2] ?? argv[++i];
    if (!value) throw new Error(`--archivr-${match[1]} requires a value`);
    values[match[1]] = value;
  }
  if (!values["allowed-origin"] || !values["blocked-file"]) {
    throw new Error("--archivr-allowed-origin and --archivr-blocked-file are required");
  }
  const origin = new URL(values["allowed-origin"]).origin;
  if (!sameOrigin(origin, origin)) throw new Error("--archivr-allowed-origin must be an HTTP(S) origin");
  return { origin, blockedFile: values["blocked-file"], forwarded };
}

function packageRoot() {
  const candidates = [process.env.ARCHIVR_SINGLE_FILE_CLI_DIR];
  try {
    candidates.push(dirname(createRequire(import.meta.url).resolve("single-file-cli/package.json")));
  } catch {}
  candidates.push("/usr/local/lib/node_modules/single-file-cli", "/usr/lib/node_modules/single-file-cli");
  for (const dir of candidates.filter(Boolean)) {
    let metadata;
    try {
      metadata = JSON.parse(fs.readFileSync(join(dir, "package.json"), "utf8"));
    } catch {
      continue;
    }
    if (metadata.name !== "single-file-cli") continue;
    if (metadata.version !== PINNED_VERSION) {
      throw new Error(`guarded capture requires single-file-cli ${PINNED_VERSION}, found ${metadata.version} in ${dir}`);
    }
    return dir;
  }
  throw new Error("cannot locate single-file-cli; set ARCHIVR_SINGLE_FILE_CLI_DIR");
}

function readCookies(path) {
  if (!path) return [];
  const text = fs.readFileSync(path, "utf8");
  try {
    return JSON.parse(text);
  } catch {}
  return text.split(/\r?\n/).flatMap(line => {
    if (!line.trim() || (line.startsWith("#") && !line.startsWith("#HttpOnly_"))) return [];
    const fields = line.replace(/^#HttpOnly_/, "").split("\t");
    return fields.length === 7 ? [{ name: fields[5], value: fields[6], httpOnly: line.startsWith("#HttpOnly_") }] : [];
  });
}

function browserArgs(raw) {
  const args = raw ? JSON.parse(raw) : [];
  if (!Array.isArray(args) || args.some(arg => typeof arg !== "string")) throw new Error("invalid --browser-args");
  const proxies = args.filter(arg => arg.startsWith("--proxy-server="));
  if (proxies.length !== 1 || !/^--proxy-server=http:\/\/127\.0\.0\.1:\d+$/.test(proxies[0])) {
    throw new Error("guarded capture requires exactly one loopback egress proxy");
  }
  for (const arg of args) {
    if (/^--(?:no-proxy-server|proxy-pac-url|proxy-auto-detect|winhttp-proxy-resolver|host-resolver-rules|host-rules|enable-quic|origin-to-force-quic-on|remote-debugging-port|remote-debugging-address)(?:=|$)/.test(arg)
      || (arg.startsWith("--proxy-bypass-list=") && arg !== "--proxy-bypass-list=<-loopback>")) {
      throw new Error(`browser argument ${arg} conflicts with the guarded capture`);
    }
  }
  return [
    ...args,
    "--proxy-bypass-list=<-loopback>",
    "--disable-quic",
    "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
    "--disable-background-networking",
    "--disable-component-update",
    "--disable-domain-reliability",
    "--disable-sync",
    "--no-first-run",
    "--no-default-browser-check",
    "--no-pings",
    "--disable-web-security",
  ];
}

export async function main(argv = process.argv) {
  const { origin, blockedFile, forwarded } = guardArgs(argv);
  fs.rmSync(blockedFile, { force: true });
  process.argv = forwarded; // single-file-cli/args.js parses argv when required.
  const requirePinned = createRequire(join(packageRoot(), "package.json"));
  const api = requirePinned("./single-file-cli-api.js");
  const options = { ...api.DEFAULT_OPTIONS, ...requirePinned("./args.js") };
  if (!options.output) throw new Error("guarded capture requires an output file");
  fs.rmSync(options.output, { force: true });
  if (options.urlsFile || options.crawlLinks || options.browserServer || options.httpProxyServer || options.browserIgnoreInsecureCerts) {
    throw new Error("guarded capture supports one URL in its own browser, behind the egress proxy, with TLS verification");
  }
  let blockedTarget = null;
  const block = url => {
    blockedTarget ??= url;
  };
  if (!sameOrigin(options.url, origin)) {
    fs.writeFileSync(blockedFile, `${options.url}\n`);
    throw new Error(`navigation blocked: ${options.url}`);
  }

  const puppeteer = requirePinned("puppeteer-core");
  const scripts = requirePinned("./back-ends/common/scripts.js");
  options.zipScript = fs.readFileSync(requirePinned.resolve("./lib/single-file-zip.min.js"), "utf8");
  options.retrieveLinks = true;
  const injected = await scripts.get(options);
  // Host-only cookies for the captured page (secure on HTTPS); never widened to
  // sibling subdomains the way the stock CLI's `domain` cookies are.
  const secure = origin.startsWith("https:");
  const cookies = [...(options.browserCookies || []), ...readCookies(options.browserCookiesFile)]
    .filter(cookie => cookie && cookie.name)
    .map(({ name, value, httpOnly }) => ({ name, value: String(value ?? ""), httpOnly: Boolean(httpOnly), secure, url: options.url }));

  const browser = await puppeteer.launch({
    executablePath: options.browserExecutablePath || "chromium",
    headless: "new",
    args: browserArgs(options.browserArgs),
    defaultViewport: null,
    timeout: 30_000,
  });
  const session = await browser.target().createCDPSession();
  const pageTargets = new Set(); // every top-level tab target id
  const ownedPages = new Set(); // tabs archivr opened for this capture
  let redirects = 0;
  let fatal = null;
  let finished = false;
  const fail = error => {
    if (finished) return;
    fatal ??= error;
    browser.close().catch(() => {});
  };
  const timer = setTimeout(() => fail(new Error("guarded capture timed out")), CAPTURE_TIMEOUT_MS);
  const onSignal = () => fail(new Error("guarded capture cancelled"));
  process.once("SIGTERM", onSignal);
  process.once("SIGINT", onSignal);

  const noteTarget = info => {
    if (info.type === "page") pageTargets.add(info.targetId);
  };
  // Do not call Target.closeTarget on popups mid-capture: in headless Chromium
  // closing an opener-linked popup tab while the opener is loading can freeze
  // the opener's renderer. Refusing its document requests stops navigation, and
  // context.close() disposes every popup tab once the capture finishes.
  session.on("Target.targetCreated", ({ targetInfo }) => noteTarget(targetInfo));
  session.on("Target.targetInfoChanged", ({ targetInfo }) => noteTarget(targetInfo));
  session.on("Target.targetDestroyed", ({ targetId }) => pageTargets.delete(targetId));

  // A tab's main frame id is its target id; a target exists before its first
  // navigation request, so a refresh settles any event-order race.
  async function isTopLevel(frameId) {
    if (pageTargets.has(frameId)) return true;
    const { targetInfos } = await session.send("Target.getTargets");
    targetInfos.forEach(noteTarget);
    return pageTargets.has(frameId);
  }

  session.on("Fetch.requestPaused", event => {
    (async () => {
      const url = event.request.url;
      if (event.resourceType === "Document" && event.frameId && (await isTopLevel(event.frameId))) {
        if (!ownedPages.has(event.frameId)) {
          console.error(`info: guarded capture refused popup document ${url}`);
          await session.send("Fetch.failRequest", { requestId: event.requestId, errorReason: "BlockedByClient" });
          return;
        }
        if (!sameOrigin(url, origin) || (event.redirectedRequestId && ++redirects > MAX_REDIRECTS)) {
          block(url);
          await session.send("Fetch.failRequest", { requestId: event.requestId, errorReason: "BlockedByClient" });
          return;
        }
      }
      await session.send("Fetch.continueRequest", { requestId: event.requestId });
    })().catch(error => {
      if (!finished) fail(error);
    });
  });

  let pageData = null;
  try {
    await session.send("Target.setDiscoverTargets", { discover: true });
    await session.send("Browser.setDownloadBehavior", { behavior: "deny" });
    await session.send("Fetch.enable", { patterns: [{ urlPattern: "*", requestStage: "Request" }] });
    let nextUrl = options.url;
    for (let attempt = 1; attempt <= MAX_ATTEMPTS && !blockedTarget && !fatal; attempt++) {
      const context = await browser.createIncognitoBrowserContext();
      try {
        const page = await context.newPage();
        ownedPages.add(page.target()._targetId);
        await page.setViewport({ width: options.browserWidth || 1280, height: options.browserHeight || 720 });
        if (options.browserBypassCSP !== false) await page.setBypassCSP(true);
        if (options.userAgent) await page.setUserAgent(options.userAgent);
        if (options.httpHeaders && Object.keys(options.httpHeaders).length) await page.setExtraHTTPHeaders(options.httpHeaders);
        if (cookies.length) await page.setCookie(...cookies);
        if (options.emulateMediaFeatures?.length) await page.emulateMediaFeatures(options.emulateMediaFeatures);
        await page.evaluateOnNewDocument(injected);
        let wait = Math.max(0, WAIT_STATES.indexOf(options.browserWaitUntil));
        for (;;) {
          try {
            await page.goto(nextUrl, { timeout: options.browserLoadMaxTime || 60_000, waitUntil: WAIT_STATES[wait] });
            break;
          } catch (error) {
            // A load timeout keeps the page, as in the stock back end; anything
            // else (blocked, refused by the proxy, DNS) fails the capture.
            if (blockedTarget || fatal || error.name !== "TimeoutError") throw error;
            if (!options.browserWaitUntilFallback || ++wait >= WAIT_STATES.length) break;
          }
        }
        if (options.browserWaitDelay) await new Promise(resolve => setTimeout(resolve, options.browserWaitDelay));
        if (blockedTarget || fatal) break;
        if (!sameOrigin(page.url(), origin)) throw new Error(`refusing to save ${page.url()}`);
        try {
          pageData = await page.evaluate(async opts => await singlefile.getPageData(opts), options);
        } catch (error) {
          if (!String(error?.message).includes("Execution context was destroyed") || attempt === MAX_ATTEMPTS) throw error;
          // The document navigated mid-snapshot. Retry the page it landed on,
          // in a fresh guarded context, if (and only if) it is still approved.
          // Puppeteer learns the committed URL just after the context dies.
          const before = page.url();
          for (let waited = 0; waited < 5_000 && page.url() === before && !blockedTarget && !fatal; waited += 50) {
            await new Promise(resolve => setTimeout(resolve, 50));
          }
          nextUrl = page.url();
          if (blockedTarget || fatal) break;
          if (!sameOrigin(nextUrl, origin)) throw new Error(`refusing to retry ${nextUrl}`);
          console.error(`info: guarded capture retry ${attempt} at ${nextUrl}`);
          continue;
        }
        if (blockedTarget || fatal) break;
        if (!sameOrigin(page.url(), origin)) throw new Error(`refusing to save ${page.url()}`);
        break;
      } catch (error) {
        if (!blockedTarget && !fatal) throw error;
      } finally {
        await context.close().catch(() => {});
      }
    }
  } finally {
    finished = true;
    clearTimeout(timer);
    process.removeListener("SIGTERM", onSignal);
    process.removeListener("SIGINT", onSignal);
    await browser.close().catch(() => {});
  }
  if (blockedTarget) {
    fs.writeFileSync(blockedFile, `${blockedTarget}\n`);
    throw new Error(`navigation blocked: ${blockedTarget}`);
  }
  if (fatal) throw fatal;
  if (!pageData || typeof pageData.content !== "string" || !pageData.content) {
    throw new Error("SingleFile returned no snapshot");
  }
  fs.mkdirSync(dirname(options.output), { recursive: true });
  fs.writeFileSync(options.output, pageData.content);
}

if (process.argv[1] && fs.realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main().catch(error => {
    console.error(error?.stack || String(error));
    process.exitCode = 1;
  });
}
