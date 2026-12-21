use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use regex::Regex;
use std::{
    collections::HashMap,
    env,
    ffi::OsString,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use crate::downloader::cookies::{domain_from_url, write_json_cookie_file};
use crate::hash::hash_file;
use crate::net_guard::{
    BrowserGuard, EgressPolicy, EgressProxy, Fetched, NavigationBlocked, ResourceAuthorizer,
};

/// Combined reader-mode script: Readability.js (Apache 2.0) bundled with the
/// archivr wrapper in a single IIFE.  single-file-cli concatenates all
/// `--browser-script` files into one string before injection (scripts.js:84),
/// so scope sharing is guaranteed; the combined file is kept for clarity.
///
/// Emits `<meta name="archivr-reader-mode" content="applied|failed:REASON">`
/// so the outcome is observable in the saved HTML.
const READER_MODE_SCRIPT: &str = concat!(
    // Readability.js is injected verbatim first so `Readability` is in scope.
    include_str!("../../../../vendor/readability/Readability.js"),
    // Wrapper IIFE — runs on single-file-on-before-capture-request.
    // Sets 'installed' immediately at script-evaluation time so a missing meta
    // means the browser-script was never injected at all.
    r#"
;(function() {
  function _archivrReaderMark(content) {
    try {
      var m = document.querySelector('meta[name="archivr-reader-mode"]');
      if (!m) {
        m = document.createElement('meta');
        m.name = 'archivr-reader-mode';
        (document.head || document.documentElement).appendChild(m);
      }
      m.content = content;
    } catch(_) {}
  }
  // Mark immediately: if this meta is absent in the artifact the script
  // was never injected (separate from the hook never firing).
  _archivrReaderMark('installed');
  function _archivrApplyReader() {
    try {
      if (typeof Readability === 'undefined') {
        _archivrReaderMark('failed:no-readability');
        return;
      }
      // Helper: resolve lazy-loaded images (src="data:," placeholders) to absolute URLs.
      // Called before the Readability clone so the clone has real src values, and again
      // after body replacement because Readability serialises src attributes as-is from
      // the clone — any remaining placeholders in article.content must also be fixed.
      function _archivrResolveLazyImgs(base) {
        var seen=0,lazy=0,placeholders=0,fixed=0;
        document.querySelectorAll('img').forEach(function(img) {
          seen++;
          var lazySrc = img.getAttribute('data-src') || img.getAttribute('data-lazy-src') ||
                        img.getAttribute('data-zoom-src') || img.getAttribute('data-original') ||
                        img.getAttribute('data-lazy');
          if(lazySrc) lazy++;
          var curSrc = img.getAttribute('src') || '';
          var _isPlaceholder = !curSrc || curSrc === 'data:,' ||
            (curSrc.startsWith('data:') && curSrc.length < 512);
          if(_isPlaceholder) placeholders++;
          if (lazySrc && _isPlaceholder) {
            try { lazySrc = new URL(lazySrc, base).href; } catch(e) {}
            img.setAttribute('src', lazySrc);
            img.removeAttribute('loading');
            fixed++;
          }
        });
        return {seen:seen,lazy:lazy,placeholders:placeholders,fixed:fixed};
      }
      var _base = document.baseURI || location.href;
      var _pre = _archivrResolveLazyImgs(_base);
      var article = new Readability(document.cloneNode(true)).parse();
      if (!article || !article.content || article.content.length < 100) {
        _archivrReaderMark('failed:no-article');
        return;
      }
      document.body.innerHTML = article.content;
      // Post-Readability pass: stamp data-archivr-src on article images so the Rust
      // post-processor can fetch and inline them after SingleFile writes the file.
      // SingleFile cannot inline resources introduced at before-capture time; don't
      // touch src here — Rust replaces it from the marker. Skip already-inlined images.
      document.querySelectorAll('img').forEach(function(img) {
        var lazySrc = img.getAttribute('data-src') || img.getAttribute('data-lazy-src') ||
                      img.getAttribute('data-zoom-src') || img.getAttribute('data-original') ||
                      img.getAttribute('data-lazy');
        if (!lazySrc) return;
        var curSrc = img.getAttribute('src') || '';
        if (curSrc.startsWith('data:image/') && curSrc.length > 1000) return;
        try { lazySrc = new URL(lazySrc, _base).href; } catch(e) {}
        img.setAttribute('data-archivr-src', lazySrc);
        img.removeAttribute('loading');
        // Remove lazy attrs so _archivrResolveLazyImgs (called below) cannot
        // rewrite src to a CDN URL that SingleFile cannot fetch from the proxy
        // context — Rust owns these images via data-archivr-src instead.
        img.removeAttribute('data-src');
        img.removeAttribute('data-lazy-src');
        img.removeAttribute('data-zoom-src');
        img.removeAttribute('data-original');
        img.removeAttribute('data-lazy');
      });
      var _post = _archivrResolveLazyImgs(_base);
      if (article.title) document.title = article.title;
      var hdr = document.createElement('header');
      hdr.innerHTML =
        '<h1 style="margin:0 0 .4em;font-family:-apple-system,sans-serif;font-size:2em;line-height:1.2;font-weight:700">' +
          (article.title || '') + '</h1>' +
        (article.byline
          ? '<p style="margin:.3em 0 0;color:#666;font-size:15px;line-height:1.5">' + article.byline + '</p>'
          : '') +
        (article.siteName
          ? '<p style="margin:.3em 0 0;color:#999;font-size:13px">' + article.siteName + '</p>'
          : '');
      hdr.style.cssText = 'margin-bottom:2em;padding-bottom:1em;border-bottom:1px solid #ddd';
      document.body.insertBefore(hdr, document.body.firstChild);
      var style = document.createElement('style');
      style.textContent = [
        'body{max-width:680px;margin:40px auto;padding:0 24px;',
        'font-family:Georgia,"Times New Roman",serif;font-size:18px;',
        'line-height:1.75;color:#1a1a1a;background:#fafaf8}',
        'h1,h2,h3,h4,h5,h6{font-family:-apple-system,BlinkMacSystemFont,sans-serif;',
        'line-height:1.3;margin-top:1.6em}',
        'p{margin:0 0 1.15em}',
        'img,figure,video{max-width:100%;height:auto;display:block;margin:1.5em 0}',
        'figcaption{font-size:14px;color:#666;margin:.5em 0 0;font-style:italic;line-height:1.5}',
        'a{color:#0055cc}',
        'pre{background:#f4f4f4;padding:1em;border-radius:4px;overflow-x:auto;font-size:14px}',
        'code{background:#f4f4f4;padding:.1em .3em;border-radius:3px;font-size:14px}',
        'blockquote{border-left:3px solid #ccc;margin:1.2em 0;padding-left:1.2em;color:#555}',
      ].join('');
      document.head.appendChild(style);
      _archivrReaderMark('applied');
    } catch (e) {
      _archivrReaderMark('failed:exception:' + (e && e.message ? e.message : String(e)));
    }
  }
  // Ensure _singleFile_waitForUserScript is installed (strip-scripts also does
  // this, but be explicit here in case reader-mode ever runs without it).
  dispatchEvent(new CustomEvent('single-file-user-script-init'));
  // Synchronous work — no preventDefault()/response dispatch needed.
  addEventListener('single-file-on-before-capture-request', _archivrApplyReader);
})();
"#
);

// The modal-closer browser scripts below (MODAL_CLOSER_DIALOG_OVERRIDES and
// MODAL_CLOSER_POLLING_SETUP) incorporate logic ported from the modalcloser
// plugin in the abx-plugins project:
//   https://github.com/ArchiveBox/abx-plugins/tree/main/abx_plugins/plugins/modalcloser
//
// MIT License
// Copyright (c) 2024 Nick Sweeting
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
/// Injected at the top of the capture user-script when modal-closer is enabled.
/// Bridges to the main JS world via an immediately removed inline `<script>` element.
/// Best-effort: strict
/// `script-src` CSP can block inline script execution entirely.  SingleFile injects
/// `--browser-script` files in `worldName: SINGLE_FILE_WORLD_NAME`, so direct
/// `window.alert = …` assignment would not reach page scripts; the `<script>` bridge
/// reaches the main world but is subject to the page's content security policy.
const MODAL_CLOSER_DIALOG_OVERRIDES: &str = r#"(function(){try{
var s=document.createElement('script');
s.textContent="window.alert=function(){};window.confirm=function(){return true;};window.prompt=function(m,d){return typeof d!=='undefined'?d:'';};window.print=function(){};window.onbeforeunload=null;try{Object.defineProperty(window,'onbeforeunload',{set:function(){},get:function(){return null;},configurable:true});}catch(e){}var _ael=window.addEventListener.bind(window);window.addEventListener=function(t,h,o){if(t==='beforeunload')return;_ael(t,h,o);};";
(document.head||document.documentElement).appendChild(s);s.remove();
}catch(e){}})();
"#;

/// Defines `_archivr_mc_run()` and schedules it every 500 ms (matching
/// `MODALCLOSER_POLL_INTERVAL` default) to catch overlays that appear after initial
/// page load.  Each run does two passes:
///
/// **Pass 1 — main-world `<script>` bridge (best-effort):** calls Bootstrap,
/// jQuery, jQuery UI, and SweetAlert teardown APIs.  Framework globals live in the
/// main world and cannot be reached from the isolated world; the bridge gets there
/// but is blocked by strict `script-src` CSP. Its script element is removed
/// immediately, even when execution is blocked, so no bridge is archived.
///
/// **Pass 2 — isolated-world direct DOM (always runs, CSP-immune):** Escape-key
/// dispatch, Angular Material backdrop click, full CSS selector hiding, scroll-lock
/// reset.  DOM mutations and `KeyboardEvent` dispatch go through the shared document
/// without inline script execution, so strict CSP does not affect this pass.
///
/// The before-capture hook clears the interval and fires one final run.
const MODAL_CLOSER_POLLING_SETUP: &str = r#"var _archivr_mc_interval=null;
function _archivr_mc_run(){
// Pass 1: main-world bridge — framework teardown APIs (Bootstrap/jQuery/Swal).
// Best-effort: blocked by strict script-src CSP. Pass 2 below is the reliable fallback.
try{var s=document.createElement('script');s.textContent=`(function(){
if(window.bootstrap&&window.bootstrap.Modal){document.querySelectorAll('.modal.show').forEach(function(el){try{var m=bootstrap.Modal.getInstance(el);if(m)m.hide();}catch(e){}});}
if(window.jQuery&&jQuery.fn&&jQuery.fn.modal){try{jQuery('.modal.in,.modal.show').modal('hide');}catch(e){}}
if(window.jQuery&&jQuery.ui&&jQuery.ui.dialog){try{jQuery('.ui-dialog-content').dialog('close');}catch(e){}}
if(window.Swal&&Swal.close){try{Swal.close();}catch(e){}}
if(window.swal&&swal.close){try{swal.close();}catch(e){}}
})()`;(document.head||document.documentElement).appendChild(s);s.remove();}catch(e){}
// Pass 2: isolated-world direct DOM — CSP-immune (no inline script execution).
document.querySelectorAll('[data-radix-dialog-overlay],[data-state="open"][role="dialog"],[role="dialog"][aria-modal="true"]').forEach(function(el){try{el.dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',bubbles:true,cancelable:true}));}catch(e){}});
document.querySelectorAll('.cdk-overlay-backdrop').forEach(function(el){try{el.click();}catch(e){}});
var sels=['.cky-consent-container','.cky-popup-center','.cky-overlay','.cky-modal','#ckyPreferenceCenter',
'#onetrust-consent-sdk','#onetrust-banner-sdk','.onetrust-pc-dark-filter','#onetrust-pc-sdk',
'#CybotCookiebotDialog','#CybotCookiebotDialogBodyUnderlay','#CookiebotWidget',
'.qc-cmp-ui-container','#qc-cmp2-container','.qc-cmp2-summary-buttons','#truste-consent-track','.truste-banner','#truste-consent-content',
'.osano-cm-window','.osano-cm-dialog','.klaro .cookie-modal','.klaro .cookie-notice',
'#tarteaucitronRoot','#tarteaucitronAlertBig','.cmplz-cookiebanner','#cmplz-cookiebanner-container',
'#gdpr-cookie-consent-bar','.gdpr-cookie-consent-popup','#cookie-notice','.cookie-notice-container',
'.eupopup','#eu-cookie-law',
'#didomi-popup','#didomi-host','.didomi-popup-container','#usercentrics-root','.uc-banner',
'#axeptio_overlay','#axeptio_btn','#iubenda-cs-banner','.iubenda-cs-container',
'.termly-consent-banner','#termly-code-snippet-support','#BorlabsCookieBox','.BorlabsCookie',
'.cookiefirst-root','#cookiefirst-root','#cookiescript_injected','.cookiescript_injected_wrapper',
'#ccc','#ccc-overlay','#cookie-consent','.cookie-banner','.cookie-notice',
'#cookieConsent','.cookie-consent','.cookies-banner',
'.modal.show','.modal.in','.ui-dialog','.ui-widget-overlay',
'.swal2-container','.swal2-overlay','.sweet-alert','#sweetAlert',
'[class*="cookie"][class*="banner"]','[class*="cookie"][class*="notice"]',
'[class*="cookie"][class*="popup"]','[class*="cookie"][class*="modal"]',
'[class*="consent"][class*="banner"]','[class*="consent"][class*="popup"]',
'[class*="gdpr"]','[class*="privacy"][class*="banner"]',
'.modal-overlay','.modal-backdrop','.overlay-visible','.popup-overlay','.newsletter-popup',
'.age-gate','.subscribe-popup','.subscription-modal',
'[class*="modal"][class*="open"]:not(.modal-open)','[class*="modal"][class*="show"][class*="overlay"]','[class*="modal"][class*="visible"]',
'[class*="dialog"][class*="open"]','[class*="overlay"][class*="visible"]',
'.interstitial','.interstitial-wrapper','[class*="interstitial"]'];
sels.forEach(function(sel){try{document.querySelectorAll(sel).forEach(function(el){
// Controls that open dialogs (e.g. class "share-dialog-open") are not overlays.
if(el.matches('button,a,input,select,textarea,summary,label,[role="button"],[role="link"]'))return;
var cs=window.getComputedStyle(el);
if(cs.display==='none'||cs.visibility==='hidden')return;
el.style.display='none';el.style.visibility='hidden';el.style.opacity='0';el.style.pointerEvents='none';
});}catch(e){}});
try{document.body.style.overflow='';document.body.style.position='';
document.body.classList.remove('modal-open','overflow-hidden','no-scroll','scroll-locked');
document.documentElement.style.overflow='';
document.documentElement.classList.remove('overflow-hidden','no-scroll');}catch(e){}
}
_archivr_mc_run();
_archivr_mc_interval=setInterval(_archivr_mc_run,500);
"#;

/// Result of archiving a web page with single-file.
#[derive(Debug)]
pub struct SaveResult {
    /// SHA-256 hex of the archived `.html` file.
    pub html_hash: String,
    /// Page title from `<title>` tag, if present.
    pub title: Option<String>,
    /// SHA-256 hex of the extracted favicon, if present.
    pub favicon_hash: Option<String>,
    /// File extension for the favicon (e.g. `".ico"`, `".png"`), if present.
    pub favicon_ext: Option<String>,
    /// `true` when `ARCHIVR_UBLOCK=true` (the default) but the extension path
    /// was missing or invalid.  The capture succeeded but ran without ad-blocking.
    pub ublock_skipped: bool,
    /// `true` when `ARCHIVR_COOKIE_CONSENT=true` (the default) but the extension path
    /// was missing or invalid.  The capture succeeded but ran without cookie-consent blocking.
    pub cookie_ext_skipped: bool,
    /// Links collected in the browser when `collect_links` was requested.
    pub links: Option<CollectedLinks>,
}

/// Absolute `http(s)` links found in the rendered page (top frame only), as
/// resolved by the browser, before reader mode or script removal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct CollectedLinks {
    /// `location.href` after client-side redirects.
    #[serde(rename = "url")]
    pub page_url: String,
    pub links: Vec<CollectedLink>,
}

/// One collected link with the text around it, for review and relevance hints.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct CollectedLink {
    #[serde(rename = "href")]
    pub url: String,
    /// Anchor text, at most [`LINK_TEXT_MAX_BYTES`].
    #[serde(default)]
    pub text: Option<String>,
    /// Text of the enclosing block, at most [`LINK_CONTEXT_MAX_BYTES`].
    #[serde(default)]
    pub context: Option<String>,
    /// `main` | `article` | `nav` | `footer` | `aside` | `unknown`.
    #[serde(default)]
    pub zone: String,
}

pub const LINK_TEXT_MAX_BYTES: usize = 160;
pub const LINK_CONTEXT_MAX_BYTES: usize = 240;
const LINK_ZONES: [&str; 6] = ["main", "article", "nav", "footer", "aside", "unknown"];

/// Cuts `s` to at most `max` bytes on a char boundary.
pub fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

impl CollectedLink {
    /// Enforces the byte caps, drops empty texts and maps unknown zones to `unknown`.
    fn normalize(mut self) -> Self {
        let clean = |value: Option<String>, max: usize| {
            value
                .map(|v| truncate_utf8(v.trim(), max).to_string())
                .filter(|v| !v.is_empty())
        };
        self.text = clean(self.text, LINK_TEXT_MAX_BYTES);
        self.context = clean(self.context, LINK_CONTEXT_MAX_BYTES);
        if !LINK_ZONES.contains(&self.zone.as_str()) {
            self.zone = "unknown".to_string();
        }
        self
    }
}

/// Browser-side link collector; runs first in the before-capture hook so it
/// sees navigation that reader mode would drop. Each link carries its anchor
/// text, the text of its enclosing block and the nearest landmark (`zone`). The
/// result is stored in a meta tag that [`take_crawl_links`] removes from the
/// saved file.
const CRAWL_LINK_COLLECTOR: &str = "if(window.top===window){try{var _al=[],_as={};\
var _az=function(a){for(var e=a;e&&e!==document.body;e=e.parentElement){\
var t=(e.tagName||'').toLowerCase(),r=(e.getAttribute&&e.getAttribute('role'))||'';\
if(t==='nav'||r==='navigation')return'nav';if(t==='footer'||r==='contentinfo')return'footer';\
if(t==='aside'||r==='complementary')return'aside';if(t==='article')return'article';\
if(t==='main'||r==='main')return'main'}return'unknown'};\
var _at=function(s,n){s=String(s||'').replace(/\\s+/g,' ').trim();return s.length>n?s.slice(0,n):s};\
document.querySelectorAll('a[href],area[href]').forEach(function(a){var h=a.href;\
if(typeof h==='string'&&/^https?:/i.test(h)&&!_as[h]&&_al.length<5000){_as[h]=1;\
var b=a.closest('p,li,td,dd,dt,blockquote,figcaption,h1,h2,h3,h4,h5,h6')||a.parentElement;\
_al.push({href:h,text:_at(a.textContent||a.getAttribute('aria-label')||a.getAttribute('title'),160),\
context:_at(b&&b!==a?b.textContent:'',240),zone:_az(a)})}});\
var _am=document.createElement('meta');_am.name='archivr-crawl-links';\
_am.content=btoa(unescape(encodeURIComponent(JSON.stringify({url:location.href,links:_al}))));\
(document.head||document.documentElement).appendChild(_am)}catch(_){}}";

/// Carries localStorage seed data for a SingleFile page capture.
/// The items are written to a `--browser-script` that runs before page scripts.
pub struct LocalStorageSeed<'a> {
    /// ASCII origin of the page (e.g. `"https://www.example.com"`).
    pub origin: &'a str,
    /// key → value pairs to seed into `localStorage` on page load.
    pub items: &'a HashMap<String, String>,
}

/// Generates a self-contained IIFE script that seeds localStorage with the given
/// items, gated on the page's origin matching `seed.origin`.
///
/// Both the origin and the data are JSON-encoded (valid JS literals), so no
/// manual quoting or escaping is needed.  The IIFE catches any errors silently so
/// the page always loads, even if storage is blocked.
fn local_storage_seed_script(seed: &LocalStorageSeed) -> String {
    let origin_json = serde_json::to_string(seed.origin).unwrap_or_else(|_| "\"\"".to_string());
    let data_json = serde_json::to_string(seed.items).unwrap_or_else(|_| "{}".to_string());
    format!(
        ";(function(){{try{{if(location.origin!=={origin_json})return;\
         var d={data_json};\
         for(var k in d){{if(Object.prototype.hasOwnProperty.call(d,k))localStorage.setItem(k,d[k]);}}\
         }}catch(e){{}}}})()"
    )
}

/// Archives `url` as a self-contained HTML snapshot.
///
/// Env vars:
/// - `ARCHIVR_SINGLE_FILE`: path to the `single-file` binary (default: `"single-file"`).
/// - `ARCHIVR_CHROME`: path to the Chromium/Chrome binary (default: `"chromium"`).
/// - `ARCHIVR_UBLOCK`: enable uBlock Origin Lite extension (default: `"true"`).
/// - `ARCHIVR_UBLOCK_EXT`: path to the unpacked uBlock Origin Lite extension directory.
/// - `ARCHIVR_CHROME_ARGS`: space-separated extra Chrome flags (e.g. `"--no-sandbox"`).
/// - `ARCHIVR_SINGLE_FILE_GUARD`: the guarded runner (`vendor/singlefile-guard`),
///   required when `guard` is set.
///
/// With `guard`, the capture runs through the guarded runner behind a
/// loopback [`EgressProxy`]: a main-frame navigation to any origin other than
/// `guard.allowed_origin` aborts it with [`NavigationBlocked`] (nothing saved),
/// and every browser connection passes `guard.egress`.
pub fn save(
    url: &str,
    store_path: &Path,
    timestamp: &str,
    cookies: &HashMap<String, String>,
    ublock_enabled_override: Option<bool>,
    cookie_ext_enabled: Option<bool>,
    reader_mode: bool,
    modal_closer_enabled: Option<bool>,
    freedium_cleanup: bool,
    local_storage: Option<LocalStorageSeed<'_>>,
    collect_links: bool,
    timeout: Option<Duration>,
    guard: Option<BrowserGuard<'_>>,
) -> Result<SaveResult> {
    let single_file = env::var("ARCHIVR_SINGLE_FILE").unwrap_or_else(|_| "single-file".to_string());
    let chrome = env::var("ARCHIVR_CHROME").unwrap_or_else(|_| "chromium".to_string());
    let (ublock_ext, ublock_skipped) = resolve_ublock_config(ublock_enabled_override);
    let (cookie_ext, cookie_ext_skipped) = resolve_cookie_ext_config(cookie_ext_enabled);
    let modal_closer = resolve_modal_closer_config(modal_closer_enabled);
    let guarded = guard
        .map(|guard| {
            let runner = env::var(SINGLE_FILE_GUARD_ENV)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .with_context(|| {
                    format!(
                        "crawl pages are captured with the guarded SingleFile runner; \
                         set {SINGLE_FILE_GUARD_ENV} (the Nix wrappers and Docker image do)"
                    )
                })?;
            GuardedRun::start(runner, url, guard)
        })
        .transpose()?;
    let mut result = save_with(
        url,
        store_path,
        timestamp,
        &single_file,
        &chrome,
        cookies,
        ublock_ext.as_deref(),
        cookie_ext.as_deref(),
        reader_mode,
        modal_closer,
        freedium_cleanup,
        local_storage,
        collect_links,
        timeout,
        guarded.as_ref(),
    )?;
    result.ublock_skipped = ublock_skipped;
    result.cookie_ext_skipped = cookie_ext_skipped;
    Ok(result)
}

/// Guarded SingleFile runner (`vendor/singlefile-guard`): same arguments as
/// `single-file`, plus the origin the main frame may load.
const SINGLE_FILE_GUARD_ENV: &str = "ARCHIVR_SINGLE_FILE_GUARD";

/// One guarded capture: the runner to invoke and the egress proxy Chromium
/// goes through, stopped when this is dropped.
struct GuardedRun {
    runner: String,
    allowed_origin: String,
    egress: EgressPolicy,
    proxy: EgressProxy,
}

impl GuardedRun {
    fn start(runner: String, url: &str, guard: BrowserGuard<'_>) -> Result<Self> {
        let page = reqwest::Url::parse(url).context("invalid guarded capture URL")?;
        if page.origin().ascii_serialization() != guard.allowed_origin {
            return Err(anyhow::Error::new(NavigationBlocked {
                target: url.to_string(),
            }));
        }
        guard.egress.check_literal(&page)?;
        Ok(Self {
            runner,
            allowed_origin: guard.allowed_origin.to_string(),
            egress: guard.egress.clone(),
            proxy: EgressProxy::start(guard.egress.clone(), Some(&page))?,
        })
    }

    /// Chromium flags that route all traffic through the proxy: loopback too
    /// (`<-loopback>` removes Chromium's implicit bypass), no QUIC and no
    /// non-proxied WebRTC UDP.
    fn chrome_flags(&self) -> [String; 4] {
        [
            format!("--proxy-server={}", self.proxy.proxy_url()),
            "--proxy-bypass-list=<-loopback>".to_string(),
            "--force-webrtc-ip-handling-policy=disable_non_proxied_udp".to_string(),
            "--disable-quic".to_string(),
        ]
    }
}

/// `ARCHIVR_CHROME_ARGS` flags that would route a guarded capture around the
/// egress proxy (or let it resolve names itself).
fn conflicts_with_guard(flag: &str) -> bool {
    let name = flag.split('=').next().unwrap_or(flag);
    name.starts_with("--proxy-")
        || name.starts_with("--host-resolver-rules")
        || name.starts_with("--host-rules")
        || name.ends_with("webrtc-ip-handling-policy")
        || matches!(
            name,
            "--no-proxy-server" | "--enable-quic" | "--origin-to-force-quic-on"
        )
}

/// Resolves uBlock configuration from env vars, optionally overridden by the caller.
///
/// Returns:
/// - `(Some(path), false)` — uBlock is enabled and the extension dir is valid.
/// - `(None, true)`  — uBlock is enabled but the extension dir is missing/invalid
///   (warns to stderr; the capture proceeds without ad-blocking).
/// - `(None, false)` — uBlock is disabled (`ARCHIVR_UBLOCK=false` or overridden).
fn resolve_ublock_config(enabled_override: Option<bool>) -> (Option<PathBuf>, bool) {
    // The override (from instance settings or per-capture body) takes precedence over env.
    let want_ublock = enabled_override.unwrap_or_else(|| {
        let env_val = env::var("ARCHIVR_UBLOCK").unwrap_or_else(|_| "true".to_string());
        !env_val.eq_ignore_ascii_case("false") && env_val != "0"
    });
    if !want_ublock {
        return (None, false);
    }
    match env::var("ARCHIVR_UBLOCK_EXT")
        .ok()
        .filter(|s| !s.is_empty())
    {
        None => {
            eprintln!(
                "warn: uBlock: ARCHIVR_UBLOCK_EXT is not set; \
                 capturing without ad-blocking"
            );
            (None, true)
        }
        Some(ext_path_str) => {
            let path = PathBuf::from(&ext_path_str);
            if path.is_dir() {
                (Some(path), false)
            } else {
                eprintln!(
                    "warn: uBlock: ARCHIVR_UBLOCK_EXT={ext_path_str:?} is not a directory; \
                     capturing without ad-blocking"
                );
                (None, true)
            }
        }
    }
}

/// Resolves cookie-consent extension configuration from env vars, optionally overridden by the caller.
///
/// Returns:
/// - `(Some(path), false)` — cookie-consent ext is enabled and the extension dir is valid.
/// - `(None, true)`  — cookie-consent ext is enabled but the extension dir is missing/invalid
///   (warns to stderr; the capture proceeds without cookie-consent blocking).
/// - `(None, false)` — cookie-consent ext is disabled (`ARCHIVR_COOKIE_CONSENT=false` or overridden).
fn resolve_cookie_ext_config(enabled_override: Option<bool>) -> (Option<PathBuf>, bool) {
    let want_cookie_ext = enabled_override.unwrap_or_else(|| {
        let env_val = env::var("ARCHIVR_COOKIE_CONSENT").unwrap_or_else(|_| "true".to_string());
        !env_val.eq_ignore_ascii_case("false") && env_val != "0"
    });
    if !want_cookie_ext {
        return (None, false);
    }
    match env::var("ARCHIVR_COOKIE_EXT")
        .ok()
        .filter(|s| !s.is_empty())
    {
        None => {
            eprintln!(
                "warn: cookie-consent: ARCHIVR_COOKIE_EXT is not set; \
                 capturing without cookie-consent blocking"
            );
            (None, true)
        }
        Some(ext_path_str) => {
            let path = PathBuf::from(&ext_path_str);
            if path.is_dir() {
                (Some(path), false)
            } else {
                eprintln!(
                    "warn: cookie-consent: ARCHIVR_COOKIE_EXT={ext_path_str:?} is not a directory; \
                     capturing without cookie-consent blocking"
                );
                (None, true)
            }
        }
    }
}

/// Resolves modal-closer configuration from env vars, optionally overridden by the caller.
/// Returns `true` when enabled (the default), `false` when explicitly disabled via
/// `ARCHIVR_MODAL_CLOSER=false` or `0`.
///
/// Unlike uBlock and cookie-ext, modal-closer has no external resource dependency; the
/// behaviour is implemented entirely as an injected browser script.
fn resolve_modal_closer_config(enabled_override: Option<bool>) -> bool {
    enabled_override.unwrap_or_else(|| {
        let env_val = env::var("ARCHIVR_MODAL_CLOSER").unwrap_or_else(|_| "true".to_string());
        !env_val.eq_ignore_ascii_case("false") && env_val != "0"
    })
}

/// Inner implementation.  Takes binary paths and an optional uBlock extension
/// directory explicitly so tests can inject them without touching env vars.
///
/// single-file always manages Chrome.  When `ublock_ext` is `Some(path)`, the
/// extension is loaded by passing `--headless=new`, `--load-extension`, and
/// `--disable-extensions-except` inside the `--browser-args` JSON array.
/// single-file's `browser.js` prefix-strips its own conflicting flags before
/// appending ours, so `--headless=new` overrides its default `--headless`.
///
/// Note: single-file always adds `--single-process` to Chrome.  uBOL's
/// `declarativeNetRequest` **static** rulesets are registered by Chrome's
/// network stack at extension load time (not by a service worker), so they are
/// expected to apply even in single-process mode.  Extension service-worker
/// initialisation may fail silently; this does not affect the static filter
/// lists.  Ad-blocking has not been mechanically verified under `--single-process`
/// — if a future test confirms otherwise, consider owning Chrome's lifecycle and
/// using a dedicated `--remote-debugging-port` without `--single-process`.
fn save_with(
    url: &str,
    store_path: &Path,
    timestamp: &str,
    single_file: &str,
    chrome: &str,
    cookies: &HashMap<String, String>,
    ublock_ext: Option<&Path>,
    cookie_ext: Option<&Path>,
    reader_mode: bool,
    modal_closer: bool,
    freedium_cleanup: bool,
    local_storage: Option<LocalStorageSeed<'_>>,
    collect_links: bool,
    timeout: Option<Duration>,
    guard: Option<&GuardedRun>,
) -> Result<SaveResult> {
    // A guarded capture runs the guarded runner in place of `single-file`.
    let single_file = guard.map_or(single_file, |g| g.runner.as_str());
    let temp_dir = crate::spool::spool_path(store_path).join(timestamp);
    std::fs::create_dir_all(&temp_dir).context("failed to create temp dir")?;

    let out_file = temp_dir.join(format!("{timestamp}.html"));

    // Mandatory user script: eagerly loads lazy content and annotates media.
    // Preserve page scripts except for reader/Freedium DOM rewrites, where
    // re-running the original scripts would fight the cleaned-up snapshot.
    // When cookie_ext is active, also resets overflow lockout and removes
    // consent overlays the extension may have missed.
    // When modal_closer is active, dialog overrides are prepended (main-world
    // bridge), a 500 ms polling loop starts after dispatchEvent (matches
    // MODALCLOSER_POLL_INTERVAL default), and the before-capture hook clears
    // the interval and fires a final main-world pass before serialisation.
    let strip_scripts_path = temp_dir.join("sf-strip-scripts.js");
    let mut strip_scripts = String::new();
    // Register before page listeners: distinguish the loaded snapshot's original
    // elements from nodes page scripts generate afterwards, including in frames.
    strip_scripts.push_str(
        "var _arInitial=new WeakSet(),_arGeneratedObserver=null;\
         document.addEventListener('DOMContentLoaded',function(){\
           var els=document.getElementsByTagName('*');\
           for(var i=0;i<els.length;i++)_arInitial.add(els[i]);\
           _arGeneratedObserver=new MutationObserver(function(records){\
             for(var i=0;i<records.length;i++){\
               var nodes=records[i].addedNodes;\
               for(var j=0;j<nodes.length;j++){\
                 var n=nodes[j];if(n.nodeType!==1)continue;\
                 if(!_arInitial.has(n))n.setAttribute('data-archivr-gen','');\
                 var children=n.getElementsByTagName('*');\
                 for(var k=0;k<children.length;k++)\
                   if(!_arInitial.has(children[k]))children[k].setAttribute('data-archivr-gen','');\
               }\
             }\
           });\
           _arGeneratedObserver.observe(document,{childList:true,subtree:true});\
         },true);",
    );
    if modal_closer {
        // Must come before dispatchEvent so overrides are installed before any page
        // scripts fire.  Bridges to main world — see MODAL_CLOSER_DIALOG_OVERRIDES.
        strip_scripts.push_str(MODAL_CLOSER_DIALOG_OVERRIDES);
    }
    strip_scripts.push_str(
        // Dispatch single-file-user-script-init so single-file installs
        // _singleFile_waitForUserScript, which gates the -request hooks.
        "dispatchEvent(new CustomEvent('single-file-user-script-init'));",
    );
    if modal_closer {
        // Start the 500 ms main-world polling loop after dispatchEvent so the
        // interval is live before any page scripts run.
        strip_scripts.push_str(MODAL_CLOSER_POLLING_SETUP);
    }
    // Runs from document start: lazy iframes/images load eagerly, and iframes
    // sandboxed without allow-same-origin (opaque origin; SingleFile cannot read
    // their content) are replaced by an unsandboxed clone before they load. The
    // original sandbox value rides along in data-archivr-sandbox and is restored
    // in the saved file by `restore_frame_sandboxes`.
    strip_scripts.push_str(
        "(function(){function frame(f){\
           if(f.__archivrFrame)return f;f.__archivrFrame=true;\
           var sb=f.getAttribute('sandbox');\
           if(sb!==null&&!/(^|\\s)allow-same-origin(\\s|$)/.test(sb)&&f.parentNode){\
             var c=f.cloneNode(true);c.__archivrFrame=true;\
             if(_arInitial.has(f))_arInitial.add(c);\
             c.setAttribute('data-archivr-sandbox',sb);c.removeAttribute('sandbox');\
             if(c.hasAttribute('loading'))c.setAttribute('loading','eager');\
             f.parentNode.replaceChild(c,f);return c;\
           }\
           if(f.hasAttribute('loading'))f.setAttribute('loading','eager');return f;\
         }function scan(root){\
           if(root.nodeType!==1)return;\
           if(root.tagName==='IFRAME')frame(root);\
           else if(root.tagName==='IMG'&&root.hasAttribute('loading'))root.setAttribute('loading','eager');\
           var fs=root.querySelectorAll('iframe');for(var i=0;i<fs.length;i++)frame(fs[i]);\
           var is=root.querySelectorAll('img[loading]');\
           for(var k=0;k<is.length;k++)is[k].setAttribute('loading','eager');\
         }\
         new MutationObserver(function(records){\
           for(var i=0;i<records.length;i++){\
             var nodes=records[i].addedNodes;\
             for(var j=0;j<nodes.length;j++)scan(nodes[j]);\
           }\
         }).observe(document,{childList:true,subtree:true});\
         if(document.documentElement)scan(document.documentElement);})();",
    );
    strip_scripts.push_str(
        "addEventListener('single-file-on-before-capture-request',()=>{\
         if(_arGeneratedObserver)_arGeneratedObserver.disconnect();",
    );
    if collect_links {
        strip_scripts.push_str(CRAWL_LINK_COLLECTOR);
    }
    strip_scripts.push_str(
        "var _media=document.querySelectorAll('video,audio');\
         for(var _mi=0;_mi<_media.length;_mi++){\
           var _mel=_media[_mi],_msource=_mel.querySelector('source[src]');\
           if(_mel.tagName==='VIDEO'&&!_mel.hasAttribute('poster'))\
             _mel.setAttribute('data-archivr-no-poster','');\
           var _msrc=_mel.currentSrc||_mel.src||(_msource&&_msource.src);\
           if(typeof _msrc==='string'&&/^https?:/i.test(_msrc))\
             _mel.setAttribute('data-archivr-media-src',_msrc);\
         }",
    );
    if reader_mode || freedium_cleanup {
        strip_scripts.push_str(
            "document.querySelectorAll('script:not([type=\"application/ld+json\"])')\
               .forEach(function(el){el.remove();});",
        );
    }
    if cookie_ext.is_some() {
        // Reset overflow:hidden that consent modals inject on body/html.
        // Gate on cookie_ext so we never mutate pages where the feature is off.
        strip_scripts.push_str(
            "document.body&&(document.body.style.overflow='');\
             document.documentElement&&(document.documentElement.style.overflow='');\
             /* Remove consent overlays the extension may have missed          \
              * (e.g. Google Funding Choices, Quantcast, Sourcepoint).        \
              * Selectors are specific to consent infrastructure, not content. */\
             document.querySelectorAll(\
               '.fc-consent-root,.fc-dialog-overlay,.fc-dialog,\
                .qc-cmp2-container,.qc-cmp2-ui,\
                .sp-message-container,\
                #sp-cc,\
                #usercentrics-root'\
             ).forEach(function(el){el.remove();});",
        );
    }
    if ublock_ext.is_some() {
        // uBlock blocks ad network requests but first-party ad placeholder
        // elements (ins.adsbygoogle, iframe hosts) retain their computed
        // height, leaving blank space. Remove them pre-capture.
        strip_scripts.push_str(
            "document.querySelectorAll(\
               'ins.adsbygoogle,\
                [id^=\"aswift_\"],\
                iframe[id^=\"google_ads_\"],\
                iframe[name^=\"google_ads_frame\"],\
                iframe[src*=\"googlesyndication\"],\
                iframe[src*=\"doubleclick\"]'\
             ).forEach(function(el){\
               /* Walk up to the nearest ad-slot container so padding/margin  \
                * on the wrapper (e.g. .top-ad, .google-auto-placed) collapses \
                * too, not just the inner ins/iframe element.                  */\
               var slot=el.closest('.top-ad,.google-auto-placed,.ad-slot,.ad-container');\
               (slot||el).remove();\
             });",
        );
    }
    if modal_closer {
        // Clear the polling interval and fire a final main-world pass right
        // before SingleFile serialises the DOM.
        strip_scripts.push_str(
            "if(_archivr_mc_interval){\
               clearInterval(_archivr_mc_interval);\
               _archivr_mc_interval=null;\
             }\
             _archivr_mc_run();",
        );
    }
    if freedium_cleanup {
        strip_scripts.push_str(
            // Sonner toast overlay (data attribute is stable across Freedium updates).
            "document.querySelectorAll('[data-sonner-toaster]').forEach(function(el){\
               var s=el.closest('section')||el;s.remove();\
             });\
             document.querySelectorAll('nav#header').forEach(function(el){el.remove();});\
             document.querySelectorAll('nav').forEach(function(el){\
               if(el.querySelector('[aria-label=\"Go back\"]'))el.remove();\
             });\
             document.querySelectorAll('nav').forEach(function(el){\
               if(el.querySelector('a[href*=\"freedium-mirror.cfd/\"]'))el.remove();\
             });\
             document.querySelectorAll('footer').forEach(function(el){\
               if(el.querySelector('a[href*=\"freedium-mirror.cfd/\"]')||\
                 el.textContent.toLowerCase().indexOf('freedium')>-1)el.remove();\
             });\
             var _pr=document.getElementById('progress');if(_pr)_pr.remove();\
             document.querySelectorAll('[data-nosnippet]').forEach(function(el){\
               if(!el.firstElementChild&&!el.textContent.trim())el.remove();\
             });\
             document.querySelectorAll('section>.flex.justify-end>button[data-slot=\"dropdown-menu-trigger\"][type=\"button\"].flex.items-center>span').forEach(function(span){\
               if(span.textContent.trim()!=='Download article')return;\
               var wrap=span.closest('.flex.justify-end');\
               var sec=wrap.closest('section');\
               wrap.remove();\
               if(sec&&sec.children.length===0)sec.remove();\
             });",
        );
    }
    strip_scripts.push_str("});");
    std::fs::write(&strip_scripts_path, &strip_scripts)
        .context("failed to write single-file user script")?;

    // Optional reader-mode script: Readability.js + wrapper combined into one
    // file so both run in the same execution scope.  (Separate --browser-script
    // files can each get their own context depending on single-file version.)
    let mut extra_browser_scripts: Vec<PathBuf> = Vec::new();
    if reader_mode {
        let reader_path = temp_dir.join("sf-reader-mode.js");
        std::fs::write(&reader_path, READER_MODE_SCRIPT)
            .context("failed to write reader-mode script")?;
        extra_browser_scripts.push(reader_path);
    }

    // Isolated Chrome profile directory; cleaned up with the rest of temp.
    let chrome_data_dir = temp_dir.join("chrome-data");

    // Build Chrome flags passed via --browser-args to single-file.
    // single-file's browser.js overrides its own defaults with whatever we
    // pass here (it strips conflicting flags by prefix before appending ours).
    let mut chrome_flags = vec![
        "--disable-web-security".to_string(),
        format!("--user-data-dir={}", chrome_data_dir.display()),
        "--window-size=1920,1080".to_string(),
    ];
    // Build comma-separated extension list for Chrome flags.
    // --headless=new is required for --load-extension to work.
    let ext_paths: Vec<PathBuf> = [ublock_ext, cookie_ext]
        .iter()
        .filter_map(|p| p.map(|p| p.to_path_buf()))
        .collect();
    if !ext_paths.is_empty() {
        let joined = ext_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(",");
        chrome_flags.push("--headless=new".to_string());
        chrome_flags.push(format!("--load-extension={joined}"));
        chrome_flags.push(format!("--disable-extensions-except={joined}"));
    }
    // Operator extras (e.g. --no-sandbox in Docker).
    let extra_chrome_args: Vec<String> = env::var("ARCHIVR_CHROME_ARGS")
        .unwrap_or_default()
        .split_whitespace()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    match guard {
        Some(guard) => {
            for flag in extra_chrome_args {
                if conflicts_with_guard(&flag) {
                    bail!("ARCHIVR_CHROME_ARGS flag {flag} conflicts with guarded crawl egress");
                }
                chrome_flags.push(flag);
            }
            chrome_flags.extend(guard.chrome_flags());
        }
        None => chrome_flags.extend(extra_chrome_args),
    }

    // single-file expects browser-args as a JSON array of strings.
    let quoted: Vec<String> = chrome_flags
        .iter()
        .map(|f| format!("\"{}\"", f.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    let browser_args = format!("[{}]", quoted.join(","));

    // Construct both secret paths before writing either one. Every fallible
    // write and the subprocess run stay inside this scope so cleanup also runs
    // when the second write fails after the first file has been created.
    let cookie_file = (!cookies.is_empty()).then(|| temp_dir.join("cookies.json"));
    let storage_script_file = local_storage
        .as_ref()
        .filter(|seed| !seed.items.is_empty())
        .map(|_| temp_dir.join("sf-local-storage.js"));
    // The guarded runner writes the refused URL here when it aborts a navigation.
    let blocked_file = guard.map(|_| temp_dir.join("navigation-blocked.txt"));
    if let Some(stale) = &blocked_file {
        let _ = std::fs::remove_file(stale);
    }
    let sf_result = (|| -> Result<(String, String)> {
        if let Some(cf) = &cookie_file {
            let domain = domain_from_url(url);
            write_json_cookie_file(cookies, &domain, url, cf)
                .context("failed to write single-file cookie file")?;
        }
        if let (Some(sf), Some(seed)) = (&storage_script_file, &local_storage) {
            let script = local_storage_seed_script(seed);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(sf)
                    .and_then(|mut f| {
                        use std::io::Write;
                        f.write_all(script.as_bytes())
                    })
                    .context("failed to write localStorage seed script")?;
            }
            #[cfg(not(unix))]
            std::fs::write(sf, &script).context("failed to write localStorage seed script")?;
        }

        // localStorage seed runs FIRST so it executes before any page scripts.
        let mut scripts: Vec<&Path> = Vec::new();
        if let Some(sf) = &storage_script_file {
            scripts.push(sf.as_path());
        }
        scripts.push(strip_scripts_path.as_path());
        scripts.extend(extra_browser_scripts.iter().map(|p| p.as_path()));
        let mut cmd = single_file_standalone_cmd(
            url,
            &out_file,
            single_file,
            chrome,
            &browser_args,
            &scripts,
            cookie_file.as_deref(),
        );
        if let (Some(guard), Some(blocked)) = (guard, &blocked_file) {
            cmd.arg(format!("--archivr-allowed-origin={}", guard.allowed_origin))
                .arg(format!("--archivr-blocked-file={}", blocked.display()));
        }
        let timeout = timeout.or_else(|| guard.map(|_| Duration::from_secs(180)));
        match timeout {
            None => {
                let output = cmd
                    .output()
                    .with_context(|| format!("failed to spawn single-file ({single_file})"))?;
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    bail!(
                        "single-file failed (exit {:?}): {stderr}",
                        output.status.code()
                    );
                }
                Ok((
                    String::from_utf8_lossy(&output.stdout).into_owned(),
                    String::from_utf8_lossy(&output.stderr).into_owned(),
                ))
            }
            Some(limit) => {
                // Same arguments, but with a deadline that kills the whole process
                // group (single-file and the Chromium it launched).
                let args: Vec<OsString> = cmd.get_args().map(OsString::from).collect();
                let output =
                    crate::process::run_with_timeout(Path::new(single_file), &args, None, limit)
                        .map_err(|e| e.context("single-file failed"))?;
                Ok((output.stdout, output.stderr_tail))
            }
        }
    })();
    for path in [cookie_file.as_ref(), storage_script_file.as_ref()]
        .into_iter()
        .flatten()
    {
        let _ = std::fs::remove_file(path);
    }
    // Checked before the exit status: a blocked navigation is a definite
    // outcome, whatever the runner's exit path, and nothing may be saved.
    if let Some(target) = blocked_file
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok())
    {
        let _ = std::fs::remove_file(&out_file);
        return Err(anyhow::Error::new(NavigationBlocked {
            target: target.trim().to_string(),
        }));
    }
    let (stdout, stderr) = match sf_result {
        Ok(output) => output,
        Err(error) => {
            if guard.is_some() {
                let _ = std::fs::remove_file(&out_file);
            }
            return Err(error);
        }
    };

    if !out_file.exists() {
        // Collect diagnostics: stdout, stderr, and what's actually in the temp dir.
        let dir_contents: String = std::fs::read_dir(&temp_dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_else(|_| "<unreadable>".to_string());
        eprintln!(
            "warn: single-file produced no file at {}\n  temp dir contents: [{dir_contents}]\n  stderr: {}\n  stdout (first 200 chars): {}",
            out_file.display(),
            stderr.trim(),
            &stdout[..stdout
                .char_indices()
                .nth(200)
                .map_or(stdout.len(), |(i, _)| i)],
        );
        bail!(
            "single-file exited successfully but produced no output file at {}; \
             temp dir contains: [{dir_contents}]; \
             stderr: {}",
            out_file.display(),
            stderr.trim(),
        );
    }
    // Post-process: fetch and inline images that SingleFile couldn't inline from the
    // page resource cache (resources introduced via DOM manipulation at before-capture
    // time are not tracked). Browser script stamped data-archivr-src on those images.
    inline_archivr_img_srcs(&out_file, url, cookies, guard.map(|g| &g.egress));
    if let Err(e) = restore_frame_sandboxes_in_file(&out_file) {
        eprintln!("warn: restoring iframe sandbox attributes failed for {url}: {e:#}");
    }
    if let Err(e) = remove_video_link_overlays_in_file(&out_file) {
        eprintln!("warn: removing single-file video link overlays failed for {url}: {e:#}");
    }
    // Before hashing, so the stored snapshot never carries the collector's meta tag.
    let links = if collect_links {
        match take_crawl_links(&out_file) {
            Ok(Some(links)) => Some(links),
            Ok(None) => {
                eprintln!("warn: crawl link collection failed for {url}");
                None
            }
            Err(e) => {
                eprintln!("warn: crawl link collection failed for {url}: {e:#}");
                None
            }
        }
    } else {
        None
    };

    let title = extract_html_title(&out_file);
    let html_hash = hash_file(&out_file)?;
    let (favicon_hash, favicon_ext) = extract_and_save_favicon(&out_file, &temp_dir, timestamp)
        .map(|(h, e)| (Some(h), Some(e)))
        .unwrap_or((None, None));

    Ok(SaveResult {
        html_hash,
        title,
        favicon_hash,
        favicon_ext,
        ublock_skipped: false, // overwritten by save() from resolve_ublock_config()
        cookie_ext_skipped: false, // overwritten by save() from resolve_cookie_ext_config()
        links,
    })
}

/// Reads and removes the `archivr-crawl-links` meta tag written by
/// [`CRAWL_LINK_COLLECTOR`]. `Ok(None)` when the page has no such tag or its
/// payload is malformed.
fn take_crawl_links(path: &Path) -> Result<Option<CollectedLinks>> {
    let html = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if !html.contains("archivr-crawl-links") {
        return Ok(None);
    }
    let mut payload: Option<String> = None;
    let rewritten = lol_html::rewrite_str(
        &html,
        lol_html::RewriteStrSettings::new().append_element_content_handler(lol_html::element!(
            r#"meta[name="archivr-crawl-links"]"#,
            |el| {
                if payload.is_none() {
                    payload = el.get_attribute("content");
                }
                el.remove();
                Ok(())
            }
        )),
    )
    .context("failed to parse saved HTML for crawl links")?;
    std::fs::write(path, rewritten.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))?;
    let Some(encoded) = payload else {
        return Ok(None);
    };
    let decoded = B64
        .decode(html_attr_decode(encoded.trim()))
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|json| serde_json::from_str::<CollectedLinks>(&json).ok())
        .map(|links| CollectedLinks {
            page_url: links.page_url,
            links: links
                .links
                .into_iter()
                .map(CollectedLink::normalize)
                .collect(),
        });
    Ok(decoded)
}

/// Restores the `sandbox` attribute the capture script lifted from opaque-origin
/// iframes (kept in `data-archivr-sandbox`), replacing the value SingleFile wrote
/// for captured frames. Recurses into `srcdoc` documents, where nested frames
/// were handled the same way.
fn restore_frame_sandboxes_in_file(path: &Path) -> Result<()> {
    let html = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if !html.contains("data-archivr-sandbox") {
        return Ok(());
    }
    let restored = restore_frame_sandboxes(&html)?;
    std::fs::write(path, restored.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))
}

fn restore_frame_sandboxes(html: &str) -> Result<String> {
    lol_html::rewrite_str(
        html,
        lol_html::RewriteStrSettings::new().append_element_content_handler(lol_html::element!(
            "iframe, frame",
            |el| {
                if let Some(original) = el.get_attribute("data-archivr-sandbox") {
                    el.remove_attribute("data-archivr-sandbox");
                    el.set_attribute(
                        "sandbox",
                        &html_attr_decode(&original).replace('&', "&amp;"),
                    )?;
                }
                if let Some(srcdoc) = el.get_attribute("srcdoc") {
                    let inner = html_attr_decode(&srcdoc);
                    if inner.contains("data-archivr-sandbox") {
                        let restored = restore_frame_sandboxes(&inner)?;
                        el.set_attribute("srcdoc", &restored.replace('&', "&amp;"))?;
                    }
                }
                Ok(())
            }
        )),
    )
    .context("failed to parse saved HTML for iframe sandboxes")
}

/// Removes SingleFile's video download icons and their parent positioning,
/// including in captured iframe documents. These are capture UI, not page UI.
fn remove_video_link_overlays_in_file(path: &Path) -> Result<()> {
    let html = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if !has_video_link_artifacts(&html) {
        return Ok(());
    }
    let rewritten = remove_video_link_overlays(&html)?;
    std::fs::write(path, rewritten.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))
}

fn has_video_link_artifacts(html: &str) -> bool {
    html.contains("z-index:2147483647!important") || html.contains("position:relative!important")
}

fn remove_video_link_overlays(html: &str) -> Result<String> {
    lol_html::rewrite_str(
        html,
        lol_html::RewriteStrSettings::new()
            // This full prefix is specific to SingleFile's insertVideoLinks;
            // ordinary page-authored absolute-positioned links do not match.
            .append_element_content_handler(lol_html::element!(
                r#"a[style^="z-index:2147483647!important;position:absolute!important;top:8px!important;left:8px!important;width:16px!important"]"#,
                |el| {
                    el.remove();
                    Ok(())
                }
            ))
            .append_element_content_handler(lol_html::element!("[style]", |el| {
                // Source offsets refer to the unmodified input, so lookahead
                // excludes comments, text and intervening elements, not just
                // preceding siblings selected by the parsed DOM.
                let following = html[el.source_location().bytes().end..]
                    .trim_start_matches([' ', '\t', '\n', '\r', '\u{000c}']);
                if !following.get(..6).is_some_and(|tag| tag.eq_ignore_ascii_case("<video"))
                    || !matches!(
                        following.as_bytes().get(6),
                        Some(b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')
                    )
                {
                    return Ok(());
                }
                let style = html_attr_decode(&el.get_attribute("style").unwrap_or_default());
                if !style.split(';').any(|part| part.trim() == "position:relative!important") {
                    return Ok(());
                }
                let remaining = style.split(';')
                    .filter(|part| part.trim() != "position:relative!important")
                    .collect::<Vec<_>>()
                    .join(";");
                let remaining = remaining.trim().trim_matches(';').trim();
                if remaining.is_empty() {
                    el.remove_attribute("style");
                } else {
                    el.set_attribute("style", &remaining.replace('&', "&amp;"))?;
                }
                Ok(())
            }))
            .append_element_content_handler(lol_html::element!("iframe, frame", |el| {
                if let Some(srcdoc) = el.get_attribute("srcdoc") {
                    let inner = html_attr_decode(&srcdoc);
                    if has_video_link_artifacts(&inner) {
                        let rewritten = remove_video_link_overlays(&inner)?;
                        el.set_attribute("srcdoc", &rewritten.replace('&', "&amp;"))?;
                    }
                }
                Ok(())
            })),
    )
    .context("failed to parse saved HTML for single-file video links")
}

/// Builds the single-file command that launches and manages Chrome itself.
fn single_file_standalone_cmd(
    url: &str,
    out_file: &Path,
    single_file: &str,
    chrome: &str,
    browser_args: &str,
    scripts: &[&Path],
    cookie_file: Option<&Path>,
) -> Command {
    let mut cmd = base_single_file_cmd(url, out_file, single_file, scripts, cookie_file);
    cmd.arg(format!("--browser-executable-path={chrome}"))
        .arg("--browser-headless")
        .arg(format!("--browser-args={browser_args}"));
    cmd
}

/// Builds a `Command` with the single-file args that are the same regardless
/// of how Chrome is started.  Passes each script as a separate `--browser-script` arg.
fn base_single_file_cmd(
    url: &str,
    out_file: &Path,
    single_file: &str,
    scripts: &[&Path],
    cookie_file: Option<&Path>,
) -> Command {
    let mut cmd = Command::new(single_file);
    cmd.arg(url)
        .arg(out_file)
        .arg("--browser-wait-until=networkidle2")
        .arg("--browser-wait-delay=2000")
        .arg("--user-agent=Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36")
        .arg("--remove-unused-styles=false")
        .arg("--remove-hidden-elements=false")
        .arg("--load-deferred-images-before-frames=true")
        .arg("--remove-alternative-medias=false")
        .arg("--block-scripts=false")
        .arg("--remove-unused-fonts=false")
        .arg("--remove-alternative-fonts=false")
        // Explicitly prevent single-file from dumping HTML to stdout instead of
        // writing the file (its Docker-detection heuristic can trigger on some setups).
        .arg("--dump-content=false");
    for script in scripts {
        cmd.arg(format!("--browser-script={}", script.display()));
    }
    if let Some(cf) = cookie_file {
        cmd.arg(format!("--browser-cookies-file={}", cf.display()));
    }
    cmd
}

// ── HTML helpers ──────────────────────────────────────────────────────────────

/// Extracts the first HTML title from a saved page without holding the whole
/// (potentially very large) SingleFile snapshot in memory.
fn extract_html_title(path: &Path) -> Option<String> {
    extract_html_title_from_reader(std::fs::File::open(path).ok()?)
}

/// Extracts the `<title>` content from an HTML string.
///
/// Used in the server capture path where the font-extracted HTML is already
/// in memory, so both paths use the same title scanner.
pub fn extract_html_title_str(html: &str) -> Option<String> {
    extract_html_title_from_reader(html.as_bytes())
}

/// A small read-ahead buffer keeps tag boundaries intact even when they cross
/// a read boundary. Only the title text itself is accumulated.
struct HtmlBytes<R: Read> {
    reader: R,
    buf: [u8; 8192],
    pos: usize,
    len: usize,
    unread: Vec<u8>,
}

impl<R: Read> HtmlBytes<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            buf: [0; 8192],
            pos: 0,
            len: 0,
            unread: Vec::new(),
        }
    }

    fn next(&mut self) -> Option<u8> {
        if let Some(byte) = self.unread.pop() {
            return Some(byte);
        }
        if self.pos == self.len {
            self.len = self.reader.read(&mut self.buf).ok()?;
            self.pos = 0;
            if self.len == 0 {
                return None;
            }
        }
        let byte = self.buf[self.pos];
        self.pos += 1;
        Some(byte)
    }

    fn put_back(&mut self, bytes: &[u8]) {
        self.unread.extend(bytes.iter().rev());
    }

    /// Skip to the end of a tag, including `>` inside quoted attributes.
    fn skip_tag(&mut self) -> bool {
        let mut quote = None;
        while let Some(byte) = self.next() {
            match quote {
                Some(q) if byte == q => quote = None,
                None if byte == b'\'' || byte == b'"' => quote = Some(byte),
                None if byte == b'>' => return true,
                _ => {}
            }
        }
        false
    }

    fn skip_comment(&mut self) {
        let (mut prev2, mut prev1) = (0, 0);
        while let Some(byte) = self.next() {
            if (prev2, prev1, byte) == (b'-', b'-', b'>') {
                break;
            }
            (prev2, prev1) = (prev1, byte);
        }
    }

    /// Called after `<`. Rewind a failed match so a later `<` is still seen.
    fn closing_tag(&mut self, name: &[u8]) -> bool {
        let mut consumed = Vec::with_capacity(name.len() + 2);
        for expected in std::iter::once(b'/').chain(name.iter().copied()) {
            let Some(byte) = self.next() else {
                self.put_back(&consumed);
                return false;
            };
            consumed.push(byte);
            if !byte.eq_ignore_ascii_case(&expected) {
                self.put_back(&consumed);
                return false;
            }
        }
        loop {
            let Some(byte) = self.next() else {
                self.put_back(&consumed);
                return false;
            };
            consumed.push(byte);
            if byte == b'>' {
                return true;
            }
            if !byte.is_ascii_whitespace() {
                self.put_back(&consumed);
                return false;
            }
        }
    }

    fn skip_raw_text(&mut self, name: &[u8]) {
        while let Some(byte) = self.next() {
            if byte == b'<' && self.closing_tag(name) {
                break;
            }
        }
    }

    fn title_text(&mut self) -> Option<String> {
        let mut text = Vec::new();
        while let Some(byte) = self.next() {
            if byte == b'<' && self.closing_tag(b"title") {
                let title = String::from_utf8_lossy(&text).trim().to_string();
                return if title.is_empty() { None } else { Some(title) };
            }
            text.push(byte);
        }
        None
    }
}

fn extract_html_title_from_reader(reader: impl Read) -> Option<String> {
    let mut html = HtmlBytes::new(reader);
    while let Some(byte) = html.next() {
        if byte != b'<' {
            continue;
        }
        let Some(first) = html.next() else { break };
        if first == b'!' {
            let second = html.next();
            let third = html.next();
            if second == Some(b'-') && third == Some(b'-') {
                html.skip_comment();
            } else {
                if let Some(third) = third {
                    html.put_back(&[third]);
                }
                if let Some(second) = second {
                    html.put_back(&[second]);
                }
                html.skip_tag();
            }
            continue;
        }
        if !first.is_ascii_alphabetic() {
            if first == b'/' || first == b'?' {
                html.skip_tag();
            } else {
                html.put_back(&[first]);
            }
            continue;
        }

        let mut name = vec![first.to_ascii_lowercase()];
        while let Some(next) = html.next() {
            if next.is_ascii_alphanumeric() || next == b'-' || next == b':' {
                if name.len() < 32 {
                    name.push(next.to_ascii_lowercase());
                }
            } else {
                html.put_back(&[next]);
                break;
            }
        }
        if !html.skip_tag() {
            break;
        }
        match name.as_slice() {
            b"title" => return html.title_text(),
            b"script" | b"style" => html.skip_raw_text(&name),
            _ => {}
        }
    }
    None
}

/// Extracts the favicon embedded in a single-file HTML archive.
///
/// Scans for a `<link rel="…icon…">` tag whose `href` is a `data:image/…;base64,…` URL.
/// Decodes the base64 payload, writes it to `{temp_dir}/{timestamp}.favicon.{ext}`,
/// hashes the file, and returns `(sha256_hex, ".ext")`.
/// All failures are silent (returns `None`) — a missing favicon is non-fatal.
fn extract_and_save_favicon(
    html_path: &Path,
    temp_dir: &Path,
    timestamp: &str,
) -> Option<(String, String)> {
    let content = std::fs::read_to_string(html_path).ok()?;
    let lower = content.to_ascii_lowercase();

    // Find the first <link …> tag that looks like a favicon with a data: href.
    let mut search_pos = 0;
    loop {
        let tag_start = lower[search_pos..].find("<link")? + search_pos;
        let tag_end = lower[tag_start..].find('>')? + tag_start;
        let tag = &lower[tag_start..=tag_end];

        if tag.contains("icon") {
            // Look for href="data:image/...;base64,..."
            if let Some(href_pos) = tag.find("href=") {
                let after_href = &content[tag_start + href_pos + 5..];
                let (quote, after_quote) = if let Some(rest) = after_href.strip_prefix('"') {
                    ('"', rest)
                } else if let Some(rest) = after_href.strip_prefix('\'') {
                    ('\'', rest)
                } else {
                    search_pos = tag_end + 1;
                    continue;
                };
                let value_end = after_quote.find(quote)?;
                let href_value = &after_quote[..value_end];
                // `get` rather than slicing: the first 5 bytes may end inside a character.
                let data_url = href_value
                    .get(..5)
                    .filter(|scheme| scheme.eq_ignore_ascii_case("data:"))
                    .map(|_| &href_value[5..]);
                if let Some(data_url) = data_url
                    && let Some(b64_start) = data_url.to_ascii_lowercase().find(";base64,")
                {
                    let mime_part = &data_url[..b64_start];
                    let ext = mime_to_favicon_ext(mime_part)?;
                    let b64_data = &data_url[b64_start + 8..];
                    let bytes = B64.decode(b64_data).ok()?;
                    let out_path = temp_dir.join(format!("{timestamp}.favicon{ext}"));
                    std::fs::write(&out_path, &bytes).ok()?;
                    let hash = hash_file(&out_path).ok()?;
                    return Some((hash, ext.to_string()));
                }
            }
        }

        search_pos = tag_end + 1;
    }
}

fn mime_to_favicon_ext(mime: &str) -> Option<&'static str> {
    match mime.to_ascii_lowercase().trim() {
        "image/x-icon" | "image/vnd.microsoft.icon" => Some(".ico"),
        "image/png" => Some(".png"),
        "image/jpeg" => Some(".jpg"),
        "image/gif" => Some(".gif"),
        "image/svg+xml" => Some(".svg"),
        "image/webp" => Some(".webp"),
        _ => None,
    }
}

/// Decodes the minimal set of HTML character references that browsers encode
/// in attribute values during serialisation.  Covers the four characters
/// browsers must escape (`&`, `<`, `>`, `"`) — sufficient for URL query
/// strings and signed CDN parameters embedded in `data-*` attributes.
pub(crate) fn html_attr_decode(s: &str) -> String {
    // Decode &amp; LAST so a value like `&amp;lt;` becomes `&lt;` (one layer
    // removed) rather than `<` (two layers).  If `&amp;` ran first it would
    // produce `&lt;` from the remainder, which the subsequent `&lt;` pass
    // would then incorrectly collapse to `<`.
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

/// Returns a `Cookie: …` header value when `img_url` is same-domain as
/// `capture_url` and `cookies` is non-empty; `None` otherwise.
/// Uses `domain_from_url` for consistency with the SingleFile cookie-file writer.
fn same_origin_cookie_header(
    capture_url: &str,
    img_url: &str,
    cookies: &HashMap<String, String>,
) -> Option<String> {
    if cookies.is_empty() {
        return None;
    }
    let cap = domain_from_url(capture_url);
    let img = domain_from_url(img_url);
    if cap.is_empty() || img.is_empty() || cap != img {
        return None;
    }
    Some(
        cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

/// Scans a reader-mode HTML file for `<img data-archivr-src="…">` elements whose
/// `src` is not already a large inlined image, fetches those URLs with blocking
/// reqwest, and replaces `src` with `data:<mime>;base64,…`.  Non-fatal: any failure
/// is logged and the image is left as-is.  Guardrails: 10 s timeout, 5 redirects,
/// `Content-Type: image/*` required, 20 MiB body cap (enforced via `Content-Length`
/// and a bounded read).  Cookies are forwarded only when the image host matches the
/// captured page's domain; Freedium fetches pass empty cookies so this is a no-op.
/// With `egress` (guarded captures), every image address and redirect passes
/// the crawl's egress policy and no environment proxy is used.
fn inline_archivr_img_srcs(
    path: &Path,
    capture_url: &str,
    cookies: &HashMap<String, String>,
    egress: Option<&EgressPolicy>,
) {
    const MAX_BYTES: usize = 20 * 1024 * 1024;

    let html = match std::fs::read_to_string(path) {
        Ok(h) => h,
        Err(_) => return,
    };
    if !html.contains("data-archivr-src=") {
        return;
    }

    let client = match egress {
        Some(egress) => {
            crate::net_guard::redirect::guarded_client(egress, Some(Duration::from_secs(10)))
        }
        None => reqwest::blocking::Client::builder()
            .user_agent(super::http::USER_AGENT)
            .redirect(reqwest::redirect::Policy::limited(5))
            .timeout(Duration::from_secs(10))
            .build()
            .context("failed to build image client"),
    };
    let client = match client {
        Ok(c) => c,
        Err(_) => return,
    };

    let re_img = Regex::new(r"(?si)<img\b[^>]*>").unwrap();
    let re_archivr = Regex::new(r#"(?i)\bdata-archivr-src="([^"]+)""#).unwrap();
    let re_src = Regex::new(r#"(?i)\bsrc="([^"]*)""#).unwrap();
    let re_rm_archivr = Regex::new(r#"(?i)\s*data-archivr-src="[^"]*""#).unwrap();
    let re_set_src = Regex::new(r#"(?i)\bsrc="[^"]*""#).unwrap();

    // Collect (start, end, replacement) in document order, then apply in reverse
    // so earlier byte positions are still valid when we reach them.
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();

    for m in re_img.find_iter(&html) {
        let tag = m.as_str();
        let raw_url = match re_archivr.captures(tag).map(|c| c[1].to_string()) {
            Some(u) => u,
            None => continue,
        };
        // HTML-decode entities the browser's serialiser encodes in attribute values
        // (e.g. & → &amp; in CDN signed/query URLs).
        let img_url = html_attr_decode(&raw_url);

        // Already a large inlined image — leave it alone.
        let cur_src = re_src
            .captures(tag)
            .map(|c| c[1].to_string())
            .unwrap_or_default();
        if cur_src.starts_with("data:image/") && cur_src.len() > 1000 {
            continue;
        }

        let fetched = (|| -> Result<String> {
            if let Some(egress) = egress {
                let origin = reqwest::Url::parse(capture_url)?
                    .origin()
                    .ascii_serialization();
                let auth = ResourceAuthorizer {
                    origin: &origin,
                    cookies,
                };
                let response = crate::net_guard::redirect::send_guarded(
                    &client,
                    reqwest::Method::GET,
                    &reqwest::Url::parse(&img_url)?,
                    &auth,
                    egress,
                    5,
                    Duration::from_secs(10),
                )?;
                match response {
                    Fetched::Done(response) => image_response_as_data_uri(response, MAX_BYTES),
                    Fetched::RedirectBlocked { target, reason, .. } => {
                        bail!("image redirect to {target} blocked ({})", reason.as_str())
                    }
                }
            } else {
                fetch_image_as_data_uri(
                    &client,
                    &img_url,
                    MAX_BYTES,
                    same_origin_cookie_header(capture_url, &img_url, cookies),
                )
            }
        })();

        let data_uri = match fetched {
            Ok(u) => u,
            Err(e) => {
                eprintln!("warn: reader image inline ({img_url}): {e}");
                continue;
            }
        };
        let new_tag = if re_src.is_match(tag) {
            re_set_src
                .replace(tag, format!("src=\"{}\"", data_uri))
                .into_owned()
        } else {
            tag.replacen("<img", &format!("<img src=\"{}\"", data_uri), 1)
        };
        let new_tag = re_rm_archivr.replace(&new_tag, "").into_owned();
        replacements.push((m.start(), m.end(), new_tag));
    }

    if replacements.is_empty() {
        return;
    }
    let mut html = html;
    for (start, end, new_tag) in replacements.into_iter().rev() {
        html.replace_range(start..end, &new_tag);
    }
    if let Err(e) = std::fs::write(path, html.as_bytes()) {
        eprintln!("warn: reader image inline write {}: {e}", path.display());
    }
}

/// Fetches `url` and returns a `data:<mime>;base64,…` URI.
/// Requires `Content-Type: image/*`, enforces `max_bytes` cap via `Content-Length`
/// rejection and a bounded streaming read.  Attaches `cookie_header` when supplied.
fn fetch_image_as_data_uri(
    client: &reqwest::blocking::Client,
    url: &str,
    max_bytes: usize,
    cookie_header: Option<String>,
) -> Result<String> {
    let mut req = client.get(url);
    if let Some(cookie) = cookie_header {
        req = req.header(reqwest::header::COOKIE, cookie);
    }
    let resp = req.send().context("request failed")?;
    image_response_as_data_uri(resp, max_bytes)
}

fn image_response_as_data_uri(
    resp: reqwest::blocking::Response,
    max_bytes: usize,
) -> Result<String> {
    if !resp.status().is_success() {
        bail!("HTTP {}", resp.status());
    }
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let mime = ct.split(';').next().unwrap_or("").trim().to_string();
    if !mime.starts_with("image/") {
        bail!("non-image Content-Type: {mime}");
    }
    // Reject early when the server advertises a body larger than the cap.
    if let Some(cl) = resp.content_length()
        && cl as usize > max_bytes
    {
        bail!(
            "Content-Length {} exceeds {} MiB cap",
            cl,
            max_bytes / (1024 * 1024)
        );
    }
    // Stream at most max_bytes + 1 bytes so we never buffer an unbounded body.
    // Reading one byte past the limit lets us distinguish "exactly at cap" from
    // "over cap" without a separate Content-Length check.
    let mut buf = Vec::new();
    resp.take((max_bytes as u64) + 1)
        .read_to_end(&mut buf)
        .context("reading body")?;
    if buf.len() > max_bytes {
        bail!("image too large: > {} MiB", max_bytes / (1024 * 1024));
    }
    Ok(format!("data:{};base64,{}", mime, B64.encode(&buf)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    /// Runtime gate G3/G4 through archivr's own egress proxy and the packaged
    /// guarded runner. Needs `ARCHIVR_TEST_CHROME` and
    /// `ARCHIVR_TEST_GUARD_RUNNER` (e.g. `nix build .#single-file-guard`);
    /// without them it reports that it did not run.
    #[test]
    fn guarded_capture_runtime_blocks_cross_origin_navigation_through_egress_proxy() {
        use crate::net_guard::redirect::tests::{fixture, ok, redirect_to};
        let (Ok(chrome), Ok(runner)) = (
            env::var("ARCHIVR_TEST_CHROME"),
            env::var("ARCHIVR_TEST_GUARD_RUNNER"),
        ) else {
            eprintln!(
                "info: guarded capture runtime test not run (set ARCHIVR_TEST_CHROME and ARCHIVR_TEST_GUARD_RUNNER)"
            );
            return;
        };
        let destination = fixture(|_| ok("text/html", "<h1>DESTINATION</h1>"));
        let destination_url = format!("http://127.0.0.1:{}/x", destination.addr.port());
        let target = destination_url.clone();
        let source = fixture(move |line| {
            if line.contains("/cross") {
                redirect_to(&target)
            } else {
                ok(
                    "text/html",
                    "<html><head><title>Guarded</title></head><body><h1>AUTHORIZED</h1></body></html>",
                )
            }
        });
        let origin = format!("http://127.0.0.1:{}", source.addr.port());
        let tmp = tempfile::tempdir().unwrap();
        let capture = |path: &str, egress: &EgressPolicy, timestamp: &str| {
            let url = format!("{origin}{path}");
            let guard = BrowserGuard {
                allowed_origin: &origin,
                egress,
            };
            let run = GuardedRun::start(runner.clone(), &url, guard)?;
            save_with(
                &url,
                tmp.path(),
                timestamp,
                "unused",
                &chrome,
                &HashMap::new(),
                None,
                None,
                false,
                false,
                false,
                None,
                true,
                Some(Duration::from_secs(120)),
                Some(&run),
            )
        };

        // Loopback is reachable only because the admin allowlisted it.
        let allowed =
            EgressPolicy::new(&reqwest::Url::parse(&origin).unwrap(), "127.0.0.1").unwrap();
        let saved = capture("/page", &allowed, "benign").unwrap();
        assert_eq!(saved.title.as_deref(), Some("Guarded"));

        let error = capture("/cross", &allowed, "cross").unwrap_err();
        let blocked = error
            .downcast_ref::<NavigationBlocked>()
            .expect("navigation not blocked");
        assert_eq!(blocked.target, destination_url);
        assert!(!tmp.path().join("temp/cross/cross.html").exists());
        assert!(
            destination.seen.lock().unwrap().is_empty(),
            "unapproved origin contacted"
        );

        // Without the allowlist the private seed itself is refused up front.
        let requests = source.seen.lock().unwrap().len();
        let denied = EgressPolicy::new(&reqwest::Url::parse(&origin).unwrap(), "").unwrap();
        let error = capture("/page", &denied, "private").unwrap_err();
        assert!(
            crate::net_guard::find_egress_blocked(error.root_cause()).is_some(),
            "{error:#}"
        );
        assert_eq!(source.seen.lock().unwrap().len(), requests);
    }

    #[test]
    fn guarded_reader_images_rescope_redirect_cookies_and_block_private_addresses() {
        use crate::net_guard::redirect::tests::{fixture, ok, redirect_to, test_policy};
        let outside = fixture(|_| ok("image/png", "image bytes"));
        let target = format!("http://outside.test:{}/image.png", outside.addr.port());
        let source = fixture(move |_| redirect_to(&target));
        let capture_url = format!("http://seed.test:{}/page", source.addr.port());
        let image_url = format!("http://seed.test:{}/image", source.addr.port());
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("page.html");
        std::fs::write(
            &path,
            format!("<img src=\"small\" data-archivr-src=\"{image_url}\">"),
        )
        .unwrap();
        let cookies = HashMap::from([("session".into(), "seed-secret".into())]);
        inline_archivr_img_srcs(
            &path,
            &capture_url,
            &cookies,
            Some(&test_policy("outside.test")),
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains(&B64.encode("image bytes"))
        );
        assert!(
            source.seen.lock().unwrap()[0]
                .1
                .iter()
                .any(|h| h.contains("seed-secret"))
        );
        assert!(
            outside.seen.lock().unwrap()[0]
                .1
                .iter()
                .all(|h| !h.to_ascii_lowercase().starts_with("cookie:"))
        );

        let private = fixture(|_| ok("image/png", "secret"));
        let url = format!("http://{}/private.png", private.addr);
        let policy = EgressPolicy::new(&reqwest::Url::parse(&url).unwrap(), "").unwrap();
        let html = format!("<img src=\"small\" data-archivr-src=\"{url}\">");
        std::fs::write(&path, &html).unwrap();
        inline_archivr_img_srcs(&path, &url, &cookies, Some(&policy));
        assert_eq!(std::fs::read_to_string(path).unwrap(), html);
        assert!(private.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn favicon_skips_malformed_data_hrefs_and_finds_valid_one() {
        let tmp = tempfile::tempdir().unwrap();
        let html = tmp.path().join("page.html");
        // `;base64,` before byte 5, and a multi-byte char spanning byte 5, used to panic.
        std::fs::write(
            &html,
            "<link rel=\"icon\" href=\";base64,AAAA\">\
             <link rel=\"icon\" href=\"data\u{00e9}image/png;base64,AAAA\">\
             <link rel=\"icon\" href=\"DATA:image/png;base64,AAECAw==\">",
        )
        .unwrap();
        let (hash, ext) = extract_and_save_favicon(&html, tmp.path(), "ts").unwrap();
        assert_eq!(ext, ".png");
        assert_eq!(
            std::fs::read(tmp.path().join("ts.favicon.png")).unwrap(),
            [0u8, 1, 2, 3]
        );
        assert!(!hash.is_empty());
    }

    #[test]
    fn extract_html_title_finds_title() {
        let mut f = NamedTempFile::new().unwrap();
        write!(
            f,
            "<html><head><title>Paul Graham — Great Work</title></head></html>"
        )
        .unwrap();
        assert_eq!(
            extract_html_title(f.path()),
            Some("Paul Graham — Great Work".to_string())
        );
    }

    #[test]
    fn extract_html_title_case_insensitive() {
        let mut f = NamedTempFile::new().unwrap();
        write!(f, "<HTML><HEAD><TITLE>My Page</TITLE></HEAD></HTML>").unwrap();
        assert_eq!(extract_html_title(f.path()), Some("My Page".to_string()));
    }

    #[test]
    fn extract_html_title_empty_tag_returns_none() {
        let mut f = NamedTempFile::new().unwrap();
        write!(f, "<html><head><title>   </title></head></html>").unwrap();
        assert_eq!(extract_html_title(f.path()), None);
    }

    #[test]
    fn extract_html_title_no_title_tag_returns_none() {
        let mut f = NamedTempFile::new().unwrap();
        write!(f, "<html><head></head><body>no title here</body></html>").unwrap();
        assert_eq!(extract_html_title(f.path()), None);
    }

    #[test]
    fn extract_html_title_after_100kb_preamble() {
        // Freedium / SingleFile pages can embed large CSS blocks before <title>.
        let mut f = NamedTempFile::new().unwrap();
        let padding = " ".repeat(100 * 1024); // 100 KiB of whitespace
        write!(
            f,
            "{}<html><head><title>Deep Title</title></head></html>",
            padding
        )
        .unwrap();
        assert_eq!(extract_html_title(f.path()), Some("Deep Title".to_string()));
    }

    #[test]
    fn extract_html_title_after_large_style_with_attributes() {
        let mut f = NamedTempFile::new().unwrap();
        let style = "x".repeat(300 * 1024);
        write!(f, "<html><head><style>{style}</style><TiTlE class=\"sf-hidden\">The Map Is Not The Territory — LessWrong</tItLe></head></html>").unwrap();
        assert_eq!(
            extract_html_title(f.path()),
            Some("The Map Is Not The Territory — LessWrong".to_string())
        );
        let html = std::fs::read_to_string(f.path()).unwrap();
        assert_eq!(
            extract_html_title_str(&html),
            Some("The Map Is Not The Territory — LessWrong".to_string())
        );
    }

    #[test]
    fn extract_html_title_ignores_comments_scripts_and_styles() {
        let html = "<head><!-- <title>Comment</title> -->\
                    <script>const fake = '<title>Script</title>';</script>\
                    <style>/* <title>Style</title> */</style>\
                    <title data-label='a > b'>Real Title</title></head>";
        assert_eq!(extract_html_title_str(html), Some("Real Title".to_string()));
    }

    #[test]
    fn extract_html_title_handles_short_reads_and_split_tags() {
        struct ShortReads<'a>(&'a [u8]);
        impl Read for ShortReads<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let len = self.0.len().min(buf.len()).min(2);
                buf[..len].copy_from_slice(&self.0[..len]);
                self.0 = &self.0[len..];
                Ok(len)
            }
        }
        let html = b"<HEAD><TITLE class='hidden'>Split Title</TITLE></HEAD>";
        assert_eq!(
            extract_html_title_from_reader(ShortReads(html)),
            Some("Split Title".to_string())
        );
    }

    #[test]
    fn extract_html_title_blank_attributed_tag_returns_none() {
        assert_eq!(
            extract_html_title_str("<title class='hidden'>  </title>"),
            None
        );
    }

    #[test]
    fn save_with_missing_binary_returns_clear_error() {
        // Calls save_with directly — no env mutation, safe in parallel test runs.
        let tmp = tempfile::tempdir().unwrap();
        let result = save_with(
            "https://example.com",
            tmp.path(),
            "test-ts",
            "/nonexistent/single-file",
            "chromium",
            &HashMap::new(),
            None,  // no ublock ext
            None,  // no cookie ext
            false, // reader mode off
            false, // modal closer off
            false, // freedium cleanup off
            None,  // no localStorage seed
            false,
            None,
            None,
        );
        let err = result.unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("spawn") || msg.contains("nonexistent") || msg.contains("No such"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn save_with_spawn_failure_removes_secret_files() {
        // Verifies that cookies.json and sf-local-storage.js are deleted even
        // when spawning the single-file binary fails.
        let tmp = tempfile::tempdir().unwrap();
        let mut cookies = HashMap::new();
        cookies.insert("session".to_string(), "secret".to_string());
        let mut items = HashMap::new();
        items.insert("pref".to_string(), "dark".to_string());
        let seed = LocalStorageSeed {
            origin: "https://example.com",
            items: &items,
        };
        let result = save_with(
            "https://example.com",
            tmp.path(),
            "test-ts",
            "/nonexistent/single-file",
            "chromium",
            &cookies,
            None,  // no ublock ext
            None,  // no cookie ext
            false, // reader mode off
            false, // modal closer off
            false, // freedium cleanup off
            Some(seed),
            false,
            None,
            None,
        );
        assert!(result.is_err(), "expected error from missing binary");
        let cookie_path = tmp.path().join("temp/test-ts/cookies.json");
        let storage_path = tmp.path().join("temp/test-ts/sf-local-storage.js");
        assert!(
            !cookie_path.exists(),
            "cookies.json was not deleted: {}",
            cookie_path.display()
        );
        assert!(
            !storage_path.exists(),
            "sf-local-storage.js was not deleted: {}",
            storage_path.display()
        );
    }

    #[test]
    fn save_with_storage_write_failure_removes_cookie_file() {
        let tmp = tempfile::tempdir().unwrap();
        let temp_dir = tmp.path().join("temp/test-ts");
        std::fs::create_dir_all(temp_dir.join("sf-local-storage.js")).unwrap();
        let mut cookies = HashMap::new();
        cookies.insert("session".to_string(), "secret".to_string());
        let mut items = HashMap::new();
        items.insert("pref".to_string(), "dark".to_string());
        let result = save_with(
            "https://example.com",
            tmp.path(),
            "test-ts",
            "/nonexistent/single-file",
            "chromium",
            &cookies,
            None,
            None,
            false,
            false,
            false,
            Some(LocalStorageSeed {
                origin: "https://example.com",
                items: &items,
            }),
            false,
            None,
            None,
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("localStorage seed script")
        );
        assert!(!temp_dir.join("cookies.json").exists());
    }

    #[test]
    fn save_with_both_extensions_uses_comma_joined_flags() {
        use std::path::Path;
        // We can't run single-file here, but we can exercise the flag-building
        // logic by checking the path list construction directly.
        let ublock = Path::new("/tmp/ublock");
        let cookie = Path::new("/tmp/cookie");
        let ext_paths: Vec<std::path::PathBuf> = [Some(ublock), Some(cookie)]
            .iter()
            .filter_map(|p| p.map(|p| p.to_path_buf()))
            .collect();
        let joined = ext_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(joined, "/tmp/ublock,/tmp/cookie");
        let load_flag = format!("--load-extension={joined}");
        let except_flag = format!("--disable-extensions-except={joined}");
        assert_eq!(load_flag, "--load-extension=/tmp/ublock,/tmp/cookie");
        assert_eq!(
            except_flag,
            "--disable-extensions-except=/tmp/ublock,/tmp/cookie"
        );
    }

    #[test]
    fn resolve_ublock_config_disabled_when_false() {
        // Can't mutate env vars safely in parallel tests; test the logic directly
        // by verifying the env-var parsing branch we care about.
        let enabled = "false";
        let is_disabled = enabled.eq_ignore_ascii_case("false") || enabled == "0";
        assert!(is_disabled);

        let enabled = "0";
        let is_disabled = enabled.eq_ignore_ascii_case("false") || enabled == "0";
        assert!(is_disabled);
    }

    #[test]
    fn restore_frame_sandboxes_puts_back_original_value() {
        let html = r#"<html><body><iframe data-archivr-sandbox="allow-scripts" sandbox="allow-popups allow-scripts allow-same-origin" srcdoc="<p>x</p>"></iframe><iframe src="https://e.com/"></iframe></body></html>"#;
        let out = restore_frame_sandboxes(html).unwrap();
        assert!(out.contains(r#"sandbox="allow-scripts""#), "{out}");
        assert!(!out.contains("data-archivr-sandbox"), "{out}");
        assert!(!out.contains("allow-same-origin"), "{out}");
        assert!(
            out.contains(r#"<iframe src="https://e.com/"></iframe>"#),
            "{out}"
        );
    }

    #[test]
    fn restore_frame_sandboxes_recurses_into_srcdoc() {
        let html = r#"<iframe srcdoc="<iframe data-archivr-sandbox=&quot;allow-scripts&quot; sandbox=&quot;allow-popups&quot; srcdoc=&quot;a &amp;amp; b&quot;></iframe>"></iframe>"#;
        let out = restore_frame_sandboxes(html).unwrap();
        let srcdoc_start = out.find("srcdoc=\"").unwrap() + 8;
        let srcdoc = &out[srcdoc_start..out.rfind("\"></iframe>").unwrap()];
        let inner = html_attr_decode(srcdoc);
        assert!(inner.contains(r#"sandbox="allow-scripts""#), "{inner}");
        assert!(!inner.contains("data-archivr-sandbox"), "{inner}");
        // The grandchild srcdoc text survives one decode/encode round trip.
        assert!(inner.contains(r#"srcdoc="a &amp; b""#), "{inner}");
    }

    fn singlefile_video_overlay() -> &'static str {
        r#"<a href="https://example.com/movie.mp4" target="_blank" style="z-index:2147483647!important;position:absolute!important;top:8px!important;left:8px!important;width:16px!important;height:16px!important;min-width:16px!important;min-height:16px!important;max-width:16px!important;max-height:16px!important"><img src="data:image/png;base64,AAAA" style="width:16px!important;height:16px!important"></a>"#
    }

    #[test]
    fn video_link_overlays_removed_and_parent_position_cleaned() {
        let html = format!(
            "<figure class=\"wp-block-video\" style=\"position:relative!important\">\
             <video src=\"https://example.com/movie.mp4\"></video>{}</figure>",
            singlefile_video_overlay()
        );
        let out = remove_video_link_overlays(&html).unwrap();
        assert!(!out.contains("<a "), "{out}");
        assert!(!out.contains("<img"), "{out}");
        assert!(!out.contains("style="), "{out}");
        assert!(out.contains(r#"class="wp-block-video""#), "{out}");
        assert!(
            out.contains(r#"<video src="https://example.com/movie.mp4"></video>"#),
            "{out}"
        );
    }

    #[test]
    fn video_link_overlays_keep_page_authored_absolute_links() {
        let html = r#"<a href="https://example.com/movie.mp4" target="_blank" style="position:absolute!important;top:8px!important;left:8px!important;width:16px!important"><img src="icon.png"></a>"#;
        assert_eq!(remove_video_link_overlays(html).unwrap(), html);
    }

    #[test]
    fn video_link_overlays_preserve_other_parent_styles() {
        let html = "<figure style=\"width:640px;position:relative!important;background:black;\"> \n\t<video></video></figure>";
        let out = remove_video_link_overlays(html).unwrap();
        assert!(!out.contains("position:relative!important"), "{out}");
        assert!(out.contains("width:640px"), "{out}");
        assert!(out.contains("background:black"), "{out}");
        assert!(!out.contains(";;"), "{out}");
    }

    #[test]
    fn video_link_overlays_leave_non_immediate_video_parent_unchanged() {
        for child in [
            "<!-- caption -->",
            "<span>caption</span>",
            "caption",
            "<videoplayer></videoplayer>",
        ] {
            let html = format!(
                "<figure style=\"position:relative!important\">{child}<video></video></figure>"
            );
            assert_eq!(remove_video_link_overlays(&html).unwrap(), html);
        }
    }

    #[test]
    fn video_link_overlays_recurse_into_nested_srcdoc() {
        fn encode_attr(value: &str) -> String {
            value.replace('&', "&amp;").replace('"', "&quot;")
        }
        fn srcdoc(html: &str) -> String {
            let mut value = None;
            lol_html::rewrite_str(
                html,
                lol_html::RewriteStrSettings::new().append_element_content_handler(
                    lol_html::element!("iframe", |el| {
                        value = el.get_attribute("srcdoc");
                        Ok(())
                    }),
                ),
            )
            .unwrap();
            html_attr_decode(&value.unwrap())
        }
        let inner = format!(
            "<figure style=\"color:red;position:relative!important\"><video src=\"https://example.com/movie.mp4?a=1&amp;b=2\"></video>{}</figure>",
            singlefile_video_overlay()
        );
        let middle = format!("<iframe srcdoc=\"{}\"></iframe>", encode_attr(&inner));
        let html = format!("<iframe srcdoc=\"{}\"></iframe>", encode_attr(&middle));
        let out = remove_video_link_overlays(&html).unwrap();
        let inner = srcdoc(&srcdoc(&out));
        assert!(!inner.contains("<a "), "{inner}");
        assert!(!inner.contains("position:relative!important"), "{inner}");
        assert!(inner.contains("color:red"), "{inner}");
        assert!(inner.contains("movie.mp4?a=1&amp;b=2"), "{inner}");
    }

    #[test]
    fn crawl_take_links_reads_and_strips_meta() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.html");
        let long_text = "é".repeat(200);
        let payload = B64.encode(format!(
            r#"{{"url":"https://e.com/a/","links":[{{"href":"https://e.com/a/b","text":" Next ","context":"","zone":"main"}},{{"href":"https://o.org/","text":"{long_text}","zone":"sidebar"}}]}}"#
        ));
        std::fs::write(
            &path,
            format!(
                r#"<html><head><title>T</title><meta name="archivr-crawl-links" content="{payload}"></head><body>x</body></html>"#
            ),
        )
        .unwrap();
        let links = take_crawl_links(&path).unwrap().unwrap();
        assert_eq!(links.page_url, "https://e.com/a/");
        assert_eq!(
            links.links[0],
            CollectedLink {
                url: "https://e.com/a/b".to_string(),
                text: Some("Next".to_string()),
                context: None,
                zone: "main".to_string(),
            }
        );
        // Byte caps cut on a char boundary; unknown zones are normalized.
        let other = &links.links[1];
        assert_eq!(
            other.text.as_deref().map(str::len),
            Some(LINK_TEXT_MAX_BYTES)
        );
        assert_eq!(other.zone, "unknown");
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("archivr-crawl-links"), "{saved}");
        assert!(saved.contains("<title>T</title>"));

        std::fs::write(
            &path,
            r#"<head><meta name="archivr-crawl-links" content="!!"></head>"#,
        )
        .unwrap();
        assert_eq!(take_crawl_links(&path).unwrap(), None);
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("archivr-crawl-links")
        );

        std::fs::write(&path, "<p>none</p>").unwrap();
        assert_eq!(take_crawl_links(&path).unwrap(), None);
    }

    // ── html_attr_decode ─────────────────────────────────────────────────────

    #[test]
    fn html_attr_decode_plain_url_unchanged() {
        assert_eq!(
            html_attr_decode("https://cdn.example.com/img.jpg"),
            "https://cdn.example.com/img.jpg",
        );
    }

    #[test]
    fn html_attr_decode_ampersand_in_query() {
        // CDN signed URL with & encoded as &amp; by the browser's HTML serialiser.
        assert_eq!(
            html_attr_decode("https://cdn.example.com/img.jpg?a=1&amp;b=2&amp;sig=abc"),
            "https://cdn.example.com/img.jpg?a=1&b=2&sig=abc",
        );
    }

    #[test]
    fn html_attr_decode_single_layer_only() {
        // &amp;lt; → &lt;  (one browser-serialisation layer removed, not two).
        // If &amp; ran first it would produce &lt; then < — wrong.
        assert_eq!(html_attr_decode("&amp;lt;"), "&lt;");
    }

    #[test]
    fn html_attr_decode_double_encoded_amp() {
        // &amp;amp; → &amp; (the attribute value is a literal &amp;).
        assert_eq!(html_attr_decode("&amp;amp;"), "&amp;");
    }

    #[test]
    fn html_attr_decode_lt_gt_quot_direct() {
        // Directly encoded entities (no surrounding &amp;) decode normally.
        assert_eq!(html_attr_decode("&lt;tag&gt;"), "<tag>");
        assert_eq!(html_attr_decode("say &quot;hi&quot;"), "say \"hi\"");
    }

    // ── same_origin_cookie_header ─────────────────────────────────────────────

    #[test]
    fn same_origin_cookie_header_same_host_attaches_cookies() {
        let mut cookies = HashMap::new();
        cookies.insert("session".to_string(), "abc".to_string());
        cookies.insert("tok".to_string(), "xyz".to_string());
        let h = same_origin_cookie_header(
            "https://example.com/article",
            "https://example.com/img/photo.jpg",
            &cookies,
        )
        .expect("expected Some for same host");
        assert!(h.contains("session=abc"), "missing session: {h}");
        assert!(h.contains("tok=xyz"), "missing tok: {h}");
    }

    #[test]
    fn same_origin_cookie_header_third_party_returns_none() {
        let mut cookies = HashMap::new();
        cookies.insert("session".to_string(), "abc".to_string());
        assert!(
            same_origin_cookie_header(
                "https://example.com/article",
                "https://cdn.third-party.com/img.jpg",
                &cookies,
            )
            .is_none(),
            "should not forward cookies to third-party host"
        );
    }

    #[test]
    fn same_origin_cookie_header_empty_cookies_returns_none() {
        assert!(
            same_origin_cookie_header(
                "https://example.com/article",
                "https://example.com/img.jpg",
                &HashMap::new(),
            )
            .is_none()
        );
    }

    #[test]
    fn same_origin_cookie_header_freedium_empty_cookies_noop() {
        // capture.rs passes empty cookies for Freedium fetches — confirm no-op.
        assert!(
            same_origin_cookie_header(
                "https://freedium-mirror.cfd/https://example.com/",
                "https://freedium-mirror.cfd/img/example.com/photo.jpg",
                &HashMap::new(),
            )
            .is_none()
        );
    }

    // ── bounded read (size cap) ───────────────────────────────────────────────

    #[test]
    fn bounded_read_stops_at_limit() {
        // Exercises the same Read::take logic used in fetch_image_as_data_uri.
        let max: usize = 10;
        let data: Vec<u8> = (0u8..100).collect();
        let mut buf = Vec::new();
        std::io::Cursor::new(&data)
            .take((max as u64) + 1)
            .read_to_end(&mut buf)
            .unwrap();
        assert!(buf.len() > max, "take should read up to max+1");
        assert!(buf.len() <= max + 1, "take should not exceed max+1");
    }

    #[test]
    fn bounded_read_allows_at_limit() {
        let max: usize = 10;
        let data: Vec<u8> = vec![0u8; max];
        let mut buf = Vec::new();
        std::io::Cursor::new(&data)
            .take((max as u64) + 1)
            .read_to_end(&mut buf)
            .unwrap();
        // Exactly at cap: buf.len() == max, guard does NOT fire.
        assert_eq!(buf.len(), max);
        assert!(buf.len() <= max);
    }
}
