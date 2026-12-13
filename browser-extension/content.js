// Handy Dictation Target: content script (runs in every frame).
//
// Remembers editable elements by token when Handy captures a target, and
// inserts text into them later on request, even when the tab or window is in
// the background. Never reads or reports field contents.
(() => {
  if (globalThis.__handyDictation) return;

  const TEXT_INPUT_TYPES = new Set([
    "text",
    "search",
    "email",
    "url",
    "tel",
    "",
  ]);
  const targets = new Map(); // token -> { el, sel }
  let lastEditable = null;
  let lastFocusedAt = 0;

  function deepActiveElement() {
    let el = document.activeElement;
    while (el && el.shadowRoot && el.shadowRoot.activeElement) {
      el = el.shadowRoot.activeElement;
    }
    return el;
  }

  function editableKind(el) {
    if (!el || el.nodeType !== Node.ELEMENT_NODE) return null;
    if (el instanceof HTMLTextAreaElement) {
      return el.disabled || el.readOnly ? null : "textarea";
    }
    if (el instanceof HTMLInputElement) {
      const type = (el.getAttribute("type") || "").toLowerCase();
      if (!TEXT_INPUT_TYPES.has(type) || el.disabled || el.readOnly)
        return null;
      return "input";
    }
    if (el.isContentEditable) return "contenteditable";
    return null;
  }

  // The editing host for contenteditable (the outermost editable ancestor).
  function editingHost(el) {
    let host = el;
    while (host.parentElement && host.parentElement.isContentEditable) {
      host = host.parentElement;
    }
    return host;
  }

  document.addEventListener(
    "focusin",
    (e) => {
      const el = (e.composedPath && e.composedPath()[0]) || e.target;
      if (editableKind(el)) {
        lastEditable = el;
        lastFocusedAt = Date.now();
      }
    },
    true,
  );

  function saveSelection(el, kind) {
    if (kind === "input" || kind === "textarea") {
      return { start: el.selectionStart, end: el.selectionEnd };
    }
    const root = el.getRootNode();
    const sel = root.getSelection
      ? root.getSelection()
      : document.getSelection();
    if (sel && sel.rangeCount > 0) {
      const range = sel.getRangeAt(0);
      if (el.contains(range.commonAncestorContainer))
        return { range: range.cloneRange() };
    }
    return null;
  }

  function restoreSelection(el, kind, sel) {
    if (kind === "input" || kind === "textarea") {
      if (sel && sel.start != null) {
        const len = el.value.length;
        el.setSelectionRange(Math.min(sel.start, len), Math.min(sel.end, len));
      }
      return;
    }
    const docSel = document.getSelection();
    if (!docSel) return;
    const r = sel && sel.range;
    if (
      r &&
      r.startContainer.isConnected &&
      r.endContainer.isConnected &&
      el.contains(r.commonAncestorContainer)
    ) {
      docSel.removeAllRanges();
      docSel.addRange(r);
      return;
    }
    // The editor re-rendered the nodes we pointed at: put the caret at the end.
    const end = document.createRange();
    end.selectNodeContents(el);
    end.collapse(false);
    docSel.removeAllRanges();
    docSel.addRange(end);
  }

  function snapshot(el, kind) {
    return kind === "contenteditable" ? el.textContent : el.value;
  }

  function insertInto(el, kind, text) {
    const before = snapshot(el, kind);
    // execCommand fires trusted beforeinput/input events, which editors such
    // as ProseMirror, Lexical, Draft and React-controlled inputs handle.
    let ok = false;
    try {
      ok = document.execCommand("insertText", false, text);
    } catch (_) {
      ok = false;
    }
    if (ok && snapshot(el, kind) !== before) return true;

    if (kind === "input" || kind === "textarea") {
      const start = el.selectionStart ?? el.value.length;
      const end = el.selectionEnd ?? start;
      el.setRangeText(text, start, end, "end");
      el.dispatchEvent(
        new InputEvent("input", {
          bubbles: true,
          inputType: "insertText",
          data: text,
        }),
      );
      return snapshot(el, kind) !== before;
    }

    // Rich editors that ignore execCommand usually accept a paste event.
    const dt = new DataTransfer();
    dt.setData("text/plain", text);
    el.dispatchEvent(
      new ClipboardEvent("paste", {
        clipboardData: dt,
        bubbles: true,
        cancelable: true,
      }),
    );
    return snapshot(el, kind) !== before;
  }

  globalThis.__handyDictation = {
    // Returns a candidate for this frame, or null.
    capture(token) {
      let el = deepActiveElement();
      let kind = editableKind(el);
      if (!kind && lastEditable && lastEditable.isConnected) {
        el = lastEditable;
        kind = editableKind(el);
      }
      if (!kind) return null;
      if (kind === "contenteditable") el = editingHost(el);
      targets.set(token, { el, kind, sel: saveSelection(el, kind) });
      return {
        token,
        kind,
        hasFocus:
          document.hasFocus() && editableKind(deepActiveElement()) !== null,
        focusedAt: lastFocusedAt,
      };
    },

    insert(token, text) {
      const rec = targets.get(token);
      if (!rec || !rec.el.isConnected || !editableKind(rec.el)) {
        targets.delete(token);
        return "gone";
      }
      try {
        rec.el.focus({ preventScroll: true });
        restoreSelection(rec.el, rec.kind, rec.sel);
        const ok = insertInto(rec.el, rec.kind, text);
        if (ok) targets.delete(token);
        return ok ? "inserted" : "failed";
      } catch (_) {
        return "failed";
      }
    },

    release(token) {
      targets.delete(token);
    },
  };
})();
