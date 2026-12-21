# Changelog

No public release has been published yet. Version 0.1.8 is the current unpacked development build.

## 0.1.8 — development build

- Crawl captures forward the **External links** mode (off, ask me, approve all), **Pages per external site** and **Suggest which links to keep** options from the shared Capture dialog.
- A crawl waiting for you to review outside links (or paused after a server restart) shows one **Crawl waiting for review · N links** notice in its tab and in the popup's recent captures. **Open in Archivr** opens that crawl's monitor. While crawls only wait, background polling slows to every two minutes.
- **Trace** captures now follow the whole reply chain across authors and include reposted sources, making Trace a superset of **Thread**.

## 0.1.7 — development build

- **Add to Collection** in completed-capture toasts, with an inline picker, confirmation, public-visibility warning, and batch support. Uses each capture's saved archive; existing memberships retain their visibility.

## 0.1.6 — development build

- Fix Tweet, Thread and Trace right-click targeting on current X permalink pages, including main posts, replies and embedded quotes.

## 0.1.5 — development build

- X **Trace this tweet** native context-menu action (`x:trace:<tweet-id>`) and shared Capture dialog **Thread**/**Trace** checkboxes for X status URLs.
- Thread/Trace shorthands preselect their capture mode; unchecking the mode updates the submitted locator.
- Optional browser cookie and localStorage capture from the in-page dialog, with editable values and a settings permission grant. Cookie use defaults on for ordinary sites and off for social sites; localStorage is limited to the current page origin.
- Include cookies partitioned to the current tab's top-level site when the browser supports partition-key lookup.
- Repository documentation, agent instructions, contributor/security/privacy guides and contribution templates.
- Root CI builds against the shared web UI from the same commit.
- MIT and third-party notices included in packaged builds.

## 0.1.4 — development build

- Server onboarding, token-based pairing, archive selection and connection recovery.
- Page and selected-text captures with editable title/body and optional manual title generation.
- X Tweet/Thread actions and video capture in native and recognized English custom menus, including dynamic reinsertion and the rounded Archivr mark.
- YouTube video targeting and playlist/channel capture links; one applicable page context-menu action.
- Shared CaptureDialog with media quality and advanced options, fallback capture page and durable job polling.
- Consistent onboarding/settings/popup/capture/notification styling and local fonts.
- Capture notification cleanup for batches/repeated locators; preserved warning details.
- Deterministic production JSX builds and manifest validation.
