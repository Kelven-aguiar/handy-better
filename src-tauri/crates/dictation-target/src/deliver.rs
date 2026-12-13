//! Delivering a transcript to the target captured for its session.
//!
//! The order of strategies is fixed and every step that could put text in the
//! wrong place first proves it is talking to the captured field. When none of
//! them can, delivery fails and the caller keeps the transcript (history,
//! notice); it never falls back to "whatever is focused now".

use crate::target::{BrowserTarget, NativeTarget, TargetSnapshot};

/// Result of asking the browser extension to insert.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserInsert {
    Inserted,
    /// The extension answered: the element, frame or tab no longer exists.
    Gone,
    /// The extension could not be reached or did not answer in time. Native
    /// delivery may still be tried.
    Unavailable(String),
}

/// Liveness of a native target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Liveness {
    Alive,
    Gone,
}

/// Result of a background (no focus change) insertion attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackgroundInsert {
    Inserted,
    /// The control does not support background insertion; try another way.
    Unsupported,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwapError {
    /// Focus could not be put back on exactly the captured field. Nothing was
    /// pasted.
    FocusNotConfirmed,
    /// Focus was confirmed but the paste itself failed.
    Paste(PasteFailure),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasteFailure {
    /// The target runs elevated and drops Handy's input.
    Blocked,
    Failed(String),
}

/// Pastes into whatever has keyboard focus right now. Supplied by the app
/// (it owns clipboard preservation, paste method, auto-submit). Only called
/// after the backend has confirmed focus is on the captured field.
pub type PasteFocused<'a> = dyn Fn(&str) -> Result<(), PasteFailure> + 'a;

/// Platform operations delivery needs. Implemented for Windows in
/// [`crate::windows`] and by fakes in tests.
pub trait TargetBackend {
    fn browser_insert(&self, target: &BrowserTarget, text: &str) -> BrowserInsert;
    fn liveness(&self, target: &NativeTarget) -> Liveness;
    /// Whether keyboard focus is on exactly this field right now.
    fn is_focused(&self, target: &NativeTarget) -> bool;
    fn insert_background(&self, target: &NativeTarget, text: &str) -> BackgroundInsert;
    /// Temporarily focuses the field, verifies focus, pastes, and restores
    /// the window/element the user was in.
    fn insert_with_focus_swap(
        &self,
        target: &NativeTarget,
        text: &str,
        paste: &PasteFocused<'_>,
    ) -> Result<(), SwapError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivered {
    Browser,
    FocusedPaste,
    Background,
    FocusSwap,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeliveryError {
    /// Nothing was captured when the recording started.
    NoTarget,
    /// The captured field, tab or window no longer exists.
    TargetGone,
    /// The field exists but focus could not be confirmed on it.
    TargetUnreachable,
    /// The target dropped Handy's input (elevated window).
    Blocked,
    PasteFailed(String),
}

/// Delivers `text` to the session's captured `target`.
pub fn deliver(
    backend: &dyn TargetBackend,
    target: &TargetSnapshot,
    text: &str,
    paste_focused: &PasteFocused<'_>,
) -> Result<Delivered, DeliveryError> {
    if target.is_empty() {
        return Err(DeliveryError::NoTarget);
    }

    if let Some(browser) = &target.browser {
        match backend.browser_insert(browser, text) {
            BrowserInsert::Inserted => return Ok(Delivered::Browser),
            // The page told us the field is gone: any other field would be
            // the wrong one.
            BrowserInsert::Gone => return Err(DeliveryError::TargetGone),
            BrowserInsert::Unavailable(reason) => {
                log::info!("[target] extension unavailable ({reason}); trying native delivery");
            }
        }
    }

    let Some(native) = &target.native else {
        // Only a browser reference was captured and the extension is gone.
        return Err(DeliveryError::TargetUnreachable);
    };

    if backend.liveness(native) == Liveness::Gone {
        return Err(DeliveryError::TargetGone);
    }

    if backend.is_focused(native) {
        return match paste_focused(text) {
            Ok(()) => Ok(Delivered::FocusedPaste),
            Err(e) => Err(paste_error(e)),
        };
    }

    if native.is_classic_edit() {
        if let BackgroundInsert::Inserted = backend.insert_background(native, text) {
            return Ok(Delivered::Background);
        }
    }

    match backend.insert_with_focus_swap(native, text, paste_focused) {
        Ok(()) => Ok(Delivered::FocusSwap),
        Err(SwapError::FocusNotConfirmed) => {
            // It may have vanished while we tried.
            if backend.liveness(native) == Liveness::Gone {
                Err(DeliveryError::TargetGone)
            } else {
                Err(DeliveryError::TargetUnreachable)
            }
        }
        Err(SwapError::Paste(e)) => Err(paste_error(e)),
    }
}

fn paste_error(e: PasteFailure) -> DeliveryError {
    match e {
        PasteFailure::Blocked => DeliveryError::Blocked,
        PasteFailure::Failed(m) => DeliveryError::PasteFailed(m),
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! A simulated desktop: windows with fields, one foreground window, and a
    //! browser with tabs. Insertions are recorded per field so tests can
    //! assert exactly where text went.

    use super::*;
    use crate::target::{BrowserKind, TextSelection};
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[derive(Default)]
    pub struct Desktop {
        /// field key -> content
        pub fields: RefCell<HashMap<String, String>>,
        /// window id -> field key of its focused field
        pub windows: RefCell<HashMap<isize, String>>,
        pub foreground: RefCell<isize>,
        /// (tab, token) -> field key, for the browser extension
        pub tabs: RefCell<HashMap<(i64, String), String>>,
        pub extension_connected: RefCell<bool>,
        /// Windows whose focus cannot be confirmed (e.g. a hidden tab).
        pub unfocusable: RefCell<Vec<isize>>,
        pub log: RefCell<Vec<String>>,
    }

    impl Desktop {
        pub fn add_window(&self, window: isize, field: &str) {
            self.fields.borrow_mut().insert(field.into(), String::new());
            self.windows.borrow_mut().insert(window, field.into());
        }
        pub fn add_tab(&self, tab: i64, token: &str, field: &str) {
            self.fields.borrow_mut().insert(field.into(), String::new());
            self.tabs
                .borrow_mut()
                .insert((tab, token.into()), field.into());
        }
        pub fn close_window(&self, window: isize) {
            self.windows.borrow_mut().remove(&window);
        }
        pub fn close_tab(&self, tab: i64) {
            self.tabs.borrow_mut().retain(|(t, _), _| *t != tab);
        }
        pub fn focus(&self, window: isize) {
            *self.foreground.borrow_mut() = window;
        }
        pub fn content(&self, field: &str) -> String {
            self.fields.borrow().get(field).cloned().unwrap_or_default()
        }
        fn append(&self, field: &str, text: &str) {
            self.fields
                .borrow_mut()
                .get_mut(field)
                .expect("field exists")
                .push_str(text);
        }
        /// Capture as the shortcut press would.
        pub fn capture(&self, browser_tab: Option<(i64, &str)>) -> TargetSnapshot {
            let fg = *self.foreground.borrow();
            let native = self.windows.borrow().get(&fg).map(|_| NativeTarget {
                window: fg,
                process_id: fg as u32,
                focus_window: fg,
                focus_class: Some(if fg % 2 == 0 { "Edit" } else { "Other" }.into()),
                element_key: Some(fg as u64),
                selection: Some(TextSelection { start: 0, end: 0 }),
                ..Default::default()
            });
            let browser = browser_tab.map(|(tab, token)| BrowserTarget {
                browser: BrowserKind::Chrome,
                tab_id: tab,
                window_id: 1,
                frame_id: 0,
                token: token.into(),
                kind: "contenteditable".into(),
            });
            TargetSnapshot { native, browser }
        }
        /// Paste into whatever is focused now (what Handy did before).
        pub fn paste_focused(&self, text: &str) -> Result<(), PasteFailure> {
            let fg = *self.foreground.borrow();
            let field = self
                .windows
                .borrow()
                .get(&fg)
                .cloned()
                .ok_or_else(|| PasteFailure::Failed("nothing focused".into()))?;
            self.append(&field, text);
            Ok(())
        }
    }

    impl TargetBackend for Desktop {
        fn browser_insert(&self, t: &BrowserTarget, text: &str) -> BrowserInsert {
            if !*self.extension_connected.borrow() {
                return BrowserInsert::Unavailable("not connected".into());
            }
            let field = self
                .tabs
                .borrow()
                .get(&(t.tab_id, t.token.clone()))
                .cloned();
            match field {
                Some(f) => {
                    self.append(&f, text);
                    self.log.borrow_mut().push("browser".into());
                    BrowserInsert::Inserted
                }
                None => BrowserInsert::Gone,
            }
        }
        fn liveness(&self, t: &NativeTarget) -> Liveness {
            if self.windows.borrow().contains_key(&t.window) {
                Liveness::Alive
            } else {
                Liveness::Gone
            }
        }
        fn is_focused(&self, t: &NativeTarget) -> bool {
            *self.foreground.borrow() == t.window
        }
        fn insert_background(&self, t: &NativeTarget, text: &str) -> BackgroundInsert {
            let field = self.windows.borrow().get(&t.window).cloned();
            match field {
                Some(f) => {
                    self.append(&f, text);
                    self.log.borrow_mut().push("background".into());
                    BackgroundInsert::Inserted
                }
                None => BackgroundInsert::Unsupported,
            }
        }
        fn insert_with_focus_swap(
            &self,
            t: &NativeTarget,
            text: &str,
            paste: &PasteFocused<'_>,
        ) -> Result<(), SwapError> {
            if self.unfocusable.borrow().contains(&t.window)
                || !self.windows.borrow().contains_key(&t.window)
            {
                return Err(SwapError::FocusNotConfirmed);
            }
            let user = *self.foreground.borrow();
            self.focus(t.window);
            let r = paste(text).map_err(SwapError::Paste);
            self.focus(user);
            self.log.borrow_mut().push("swap".into());
            r
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::Desktop;
    use super::*;

    const CLAUDE: isize = 11; // odd: not a classic edit (browser)
    const VSCODE: isize = 21; // odd: Electron
    const NOTEPAD: isize = 30; // even: classic edit
    const WHATSAPP: isize = 41;
    const CHATGPT: isize = 51;

    fn desktop() -> Desktop {
        let d = Desktop::default();
        d.add_window(CLAUDE, "claude");
        d.add_window(VSCODE, "vscode");
        d.add_window(NOTEPAD, "notepad");
        d.add_window(WHATSAPP, "whatsapp");
        d.add_window(CHATGPT, "chatgpt");
        d
    }

    fn run(d: &Desktop, target: &TargetSnapshot, text: &str) -> Result<Delivered, DeliveryError> {
        deliver(d, target, text, &|t| d.paste_focused(t))
    }

    #[test]
    fn test_a_claude_then_vscode_inserts_into_claude() {
        let d = desktop();
        d.focus(CLAUDE);
        let target = d.capture(None);
        d.focus(VSCODE); // Alt+Tab
        assert_eq!(run(&d, &target, "olá").unwrap(), Delivered::FocusSwap);
        assert_eq!(d.content("claude"), "olá");
        assert_eq!(d.content("vscode"), "");
        assert_eq!(*d.foreground.borrow(), VSCODE, "user stays where they were");
    }

    #[test]
    fn test_b_vscode_then_claude_inserts_into_vscode() {
        let d = desktop();
        d.focus(VSCODE);
        let target = d.capture(None);
        d.focus(CLAUDE);
        run(&d, &target, "texto").unwrap();
        assert_eq!(d.content("vscode"), "texto");
        assert_eq!(d.content("claude"), "");
        assert_eq!(*d.foreground.borrow(), CLAUDE);
    }

    #[test]
    fn test_c_chatgpt_then_whatsapp_inserts_into_chatgpt() {
        let d = desktop();
        d.focus(CHATGPT);
        let target = d.capture(None);
        d.focus(WHATSAPP);
        run(&d, &target, "oi").unwrap();
        assert_eq!(d.content("chatgpt"), "oi");
        assert_eq!(d.content("whatsapp"), "");
    }

    #[test]
    fn test_d_original_tab_via_extension() {
        let d = desktop();
        *d.extension_connected.borrow_mut() = true;
        d.add_tab(5, "tok-claude", "claude-tab");
        d.add_tab(6, "tok-other", "other-tab");
        d.focus(CLAUDE);
        let target = d.capture(Some((5, "tok-claude")));
        // User switches to another tab in the same window: native focus
        // can't reach the hidden tab, but the extension can.
        d.unfocusable.borrow_mut().push(CLAUDE);
        assert_eq!(run(&d, &target, "aba").unwrap(), Delivered::Browser);
        assert_eq!(d.content("claude-tab"), "aba");
        assert_eq!(d.content("other-tab"), "");
        assert_eq!(d.content("claude"), "");
    }

    #[test]
    fn test_d_without_extension_hidden_tab_is_not_pasted_elsewhere() {
        let d = desktop();
        d.focus(CLAUDE);
        let target = d.capture(None);
        d.unfocusable.borrow_mut().push(CLAUDE);
        d.focus(VSCODE);
        assert_eq!(
            run(&d, &target, "x").unwrap_err(),
            DeliveryError::TargetUnreachable
        );
        assert_eq!(d.content("vscode"), "");
        assert_eq!(d.content("claude"), "");
    }

    #[test]
    fn test_e_five_sessions_five_targets() {
        use crate::session::SessionRegistry;
        let d = desktop();
        let reg = SessionRegistry::new();
        let order = [
            (CLAUDE, "claude", VSCODE),
            (VSCODE, "vscode", NOTEPAD),
            (NOTEPAD, "notepad", WHATSAPP),
            (WHATSAPP, "whatsapp", CHATGPT),
            (CHATGPT, "chatgpt", CLAUDE),
        ];
        for (i, (start, field, elsewhere)) in order.iter().enumerate() {
            d.focus(*start);
            let (id, _) = reg.begin(d.capture(None));
            d.focus(*elsewhere);
            reg.stop_recording();
            let target = reg.begin_insert(id).unwrap();
            run(&d, &target, &format!("t{i}")).unwrap();
            reg.complete(id);
            assert_eq!(d.content(field), format!("t{i}"));
        }
        // Every field received exactly its own transcript once.
        for (i, (_, field, _)) in order.iter().enumerate() {
            assert_eq!(d.content(field), format!("t{i}"));
        }
    }

    #[test]
    fn test_e_overlapping_sessions_keep_their_targets() {
        use crate::session::SessionRegistry;
        let d = desktop();
        let reg = SessionRegistry::new();
        d.focus(CLAUDE);
        let (a, _) = reg.begin(d.capture(None));
        reg.stop_recording();
        // While A transcribes, B starts in VS Code.
        d.focus(VSCODE);
        let (b, _) = reg.begin(d.capture(None));
        d.focus(NOTEPAD);
        let ta = reg.begin_insert(a).unwrap();
        run(&d, &ta, "A").unwrap();
        reg.complete(a);
        reg.stop_recording();
        let tb = reg.begin_insert(b).unwrap();
        run(&d, &tb, "B").unwrap();
        reg.complete(b);
        assert_eq!(d.content("claude"), "A");
        assert_eq!(d.content("vscode"), "B");
        assert_eq!(d.content("notepad"), "");
    }

    #[test]
    fn test_f_closed_window_is_not_pasted_anywhere() {
        let d = desktop();
        d.focus(CLAUDE);
        let target = d.capture(None);
        d.close_window(CLAUDE);
        d.focus(VSCODE);
        assert_eq!(
            run(&d, &target, "x").unwrap_err(),
            DeliveryError::TargetGone
        );
        for f in ["vscode", "notepad", "whatsapp", "chatgpt"] {
            assert_eq!(d.content(f), "", "{f}");
        }
    }

    #[test]
    fn test_f_closed_tab_is_not_pasted_natively() {
        let d = desktop();
        *d.extension_connected.borrow_mut() = true;
        d.add_tab(5, "tok", "claude-tab");
        d.focus(CLAUDE);
        let target = d.capture(Some((5, "tok")));
        d.close_tab(5);
        assert_eq!(
            run(&d, &target, "x").unwrap_err(),
            DeliveryError::TargetGone
        );
        // The window still exists and is even focused: still nothing pasted.
        assert_eq!(d.content("claude"), "");
    }

    #[test]
    fn classic_edit_is_filled_in_background_without_focus_change() {
        let d = desktop();
        d.focus(NOTEPAD);
        let target = d.capture(None);
        d.focus(VSCODE);
        assert_eq!(run(&d, &target, "bg").unwrap(), Delivered::Background);
        assert_eq!(d.content("notepad"), "bg");
        assert_eq!(*d.log.borrow(), vec!["background".to_string()]);
    }

    #[test]
    fn still_focused_target_uses_plain_paste() {
        let d = desktop();
        d.focus(VSCODE);
        let target = d.capture(None);
        assert_eq!(run(&d, &target, "x").unwrap(), Delivered::FocusedPaste);
        assert_eq!(d.content("vscode"), "x");
    }

    #[test]
    fn empty_capture_refuses_to_paste() {
        let d = desktop();
        d.focus(999); // desktop / nothing with a field
        let target = d.capture(None);
        d.focus(VSCODE);
        assert_eq!(run(&d, &target, "x").unwrap_err(), DeliveryError::NoTarget);
        assert_eq!(d.content("vscode"), "");
    }

    #[test]
    fn extension_unavailable_falls_back_to_native() {
        let d = desktop();
        d.add_tab(5, "tok", "claude-tab");
        d.focus(CLAUDE);
        let target = d.capture(Some((5, "tok")));
        d.focus(VSCODE);
        // extension_connected = false
        assert_eq!(run(&d, &target, "x").unwrap(), Delivered::FocusSwap);
        assert_eq!(d.content("claude"), "x");
    }

    #[test]
    fn blocked_paste_is_reported() {
        let d = desktop();
        d.focus(VSCODE);
        let target = d.capture(None);
        let r = deliver(&d, &target, "x", &|_| Err(PasteFailure::Blocked));
        assert_eq!(r.unwrap_err(), DeliveryError::Blocked);
    }
}
