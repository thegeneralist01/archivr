# Phones, tablets and the installable app

The web UI adapts to the screen it runs on and can be installed as an app.

## Layouts

| Width | Layout |
| --- | --- |
| Up to 760 px (phones) | The entry list fills the screen as two-line cards. Tapping an entry opens its details as a full screen; **Back**, or the system back gesture, returns to the list. A tab bar at the bottom holds Archive, Tags, Capture, Collections and More (Runs, Admin, Settings, theme, Log out). |
| 761–1100 px (tablets, narrow windows) | The desktop layout with a narrower side rail. The Original URL column is hidden, and below 900 px the Added column too. |
| Wider | The full desktop layout. |

On touch screens:

- Tap the checkbox at the start of a row to build a multi-selection. A bar at the bottom shows the count, with **Actions** for the bulk panel and **Clear**.
- Long-press a row for its menu (preview, copy link, rename, tag, export, delete and more), shown as a sheet at the bottom of the screen.
- Text inputs use a 16 px font, so iOS does not zoom in when they get focus.

## Installing the app

Archivr publishes a web app manifest and a service worker, so a browser can install it:

- **iOS and iPadOS (Safari):** Share → *Add to Home Screen*.
- **Android (Chrome):** menu → *Install app* (or *Add to Home screen*).
- **Desktop Chrome and Edge:** the install icon in the address bar.

Browsers only install apps and run service workers on **HTTPS**, or on `localhost`. Serve archivr through a TLS reverse
proxy (see [Deployment](deployment.md)) to install it on other devices.

The installed app opens without browser chrome. Its icon's shortcut menu has **Capture**, which opens the Capture
dialog directly.

### Sharing to archivr

On Android, the installed app appears in the system share sheet:

- Sharing a page or link opens Capture with that URL filled in.
- Sharing plain text without a link opens Capture with a text note.

Shares go to the first archive on the server. You need to be signed in; if you are not, archivr asks you to sign in and
then opens Capture. iOS does not let web apps receive shares.

### Offline

The service worker keeps the app shell (HTML, scripts, styles, icons), so the installed app opens without a
connection and says that it is offline. Entries, previews and every `/api` request always go to the server and are never
cached on the device. The shell is revalidated on navigation, so a new deploy is picked up on the next launch
(a hard refresh clears a stale pre-fix shell).
