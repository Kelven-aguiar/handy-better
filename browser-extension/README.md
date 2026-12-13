# Handy Dictation Target (Chrome / Edge)

Optional companion extension for Handy on Windows. With it, each dictation is
inserted into the exact web field (`textarea`, `input` or `contenteditable`)
that was focused when that recording started, even if you switched to another
tab, window or app before it finished.

Without the extension Handy still works: it captures the field through UI
Automation and, if needed, briefly brings the original window back to paste.
The extension adds what UI Automation can't do reliably: inserting into a tab
that is no longer the active one, without stealing focus.

## Install (unpacked)

1. Start Handy once (it registers its native messaging host for Chrome and
   Edge under `HKEY_CURRENT_USER`, no admin rights needed).
2. Open `chrome://extensions` (or `edge://extensions`), turn on
   **Developer mode**, click **Load unpacked** and pick this folder.
3. The extension id must be `liaaofcbgjokbeofekgdlocbikpcjfap` (fixed by the
   `key` in `manifest.json`). Handy only accepts connections from that id.

The extension reconnects by itself when Handy starts or restarts.

## How it works

- `background.js` keeps a Native Messaging connection to Handy
  (`com.pais.handy.dictation_target`). Chrome starts `handy.exe` in relay mode,
  which forwards messages to the running Handy over an authenticated loopback
  socket.
- On `Ctrl+Space`, Handy asks for a capture: the extension finds the focused
  editable element of the active tab (any frame, including shadow DOM) and
  remembers it under a random token, with its selection.
- When the transcript is ready, Handy asks the extension to insert it. The
  content script focuses the element inside its own page, restores the
  selection and uses `insertText` (falling back to `setRangeText` or a
  synthetic paste), which React, ProseMirror and Lexical editors handle.
- If the tab, frame or element no longer exists, the extension answers
  `gone` and Handy pastes nothing anywhere else.

## Privacy

Field contents are never read or sent. Transcripts pass through the extension
only to be inserted and are not stored or logged.
