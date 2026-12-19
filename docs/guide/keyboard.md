# Keyboard shortcuts

The web UI can be driven from the keyboard with Vim-style keys. Press `?` anywhere to show the full list; the in-app list is generated from the same keymap (`apps/web/src/keyboard.js`) as the handler, so it is always current.

Shortcuts are ignored while you type in a text field, and while the Capture, Export or tag-picker dialogs are open. Press `Esc` to leave a text field.

## General and navigation

| Keys | Action |
| --- | --- |
| `?` | Show or hide the shortcut list |
| `/` or `⌘K` | Search the archive (`Enter` or `Esc` returns to the results) |
| `c` | Open Capture |
| `g a`, `g t`, `g c`, `g r`, `g d`, `g s` | Go to Archive, Tags, Collections, Runs, Admin, Settings |
| `H` / `L` | Previous / next section in the top navigation |
| `[` / `]` | Previous / next tab in Settings and Admin |
| `Esc` | Leave a text field, clear the selection, or close |

## Lists

These keys work in the archive entry list and in the Tags, Collections and Runs lists.

| Keys | Action |
| --- | --- |
| `j` / `k` | Next / previous item |
| `g g` / `G` | First / last item |
| `l` | Expand a site or playlist row, or move into its children; in Tags, move to the first child tag; in Runs, show a failed run's error |
| `h` | Collapse, or move to the parent row or tag |
| `o` | Open: preview or play the selected entry; activate other items (`Enter` also works) |

In the entry list:

| Keys | Action |
| --- | --- |
| `J` / `K` | Extend the selection down / up (like shift-click) |
| `O` | Open the entry's original URL in a new tab |
| `t` | Focus the tag input in the side rail |
| `e` | Rename the entry |

## Entry context menu

Right-click an entry row to open archivr's menu for it: preview or play, open the preview in a new tab, open the original URL, copy a link to the entry or its original URL, expand or collapse children, and, when signed in, rename, tag, export or delete. Right-clicking a row that is part of a multi-selection keeps the selection and offers the bulk actions instead. Right-click again while the menu is open to get the browser's own menu, for example to copy selected text.

The menu shows the matching shortcut next to each item and accepts it while open; `↑`/`↓` move, `Enter` chooses and `Esc` closes. The context-menu key or `Shift+F10` opens it for the focused row. On touch screens, long-press a row instead; see [Phones, tablets and the app](mobile.md).

## Preview

| Keys | Action |
| --- | --- |
| `j` / `k` | Preview the next / previous entry without closing |
| `O` | Open the original URL in a new tab |
| `q` or `Esc` | Close the preview |

Keys pressed inside an archived web page go to that page. An `Esc` the page does not handle is passed back to archivr, so `Esc` closes the preview from inside the page as well.
