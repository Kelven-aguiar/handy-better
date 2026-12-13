//! What a recording remembers about the place it was started from.
//!
//! A [`TargetSnapshot`] is plain data. Live platform handles (a UI Automation
//! element, for instance) stay inside the platform backend, keyed by
//! [`NativeTarget::element_key`], so snapshots can move freely between threads
//! and be inspected in tests.

use serde::{Deserialize, Serialize};

/// The Chromium-family browser a window or an extension connection belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserKind {
    Chrome,
    Edge,
    Brave,
    Opera,
    Vivaldi,
    Chromium,
}

impl BrowserKind {
    /// Maps an executable file name (`chrome.exe`, `msedge.exe`, ...) to the
    /// browser it runs. Case-insensitive, with or without the extension.
    pub fn from_executable(exe: &str) -> Option<Self> {
        let name = exe
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(exe)
            .to_ascii_lowercase();
        let stem = name.strip_suffix(".exe").unwrap_or(&name);
        match stem {
            "chrome" => Some(Self::Chrome),
            "msedge" => Some(Self::Edge),
            "brave" => Some(Self::Brave),
            "opera" | "opera_gx" => Some(Self::Opera),
            "vivaldi" => Some(Self::Vivaldi),
            "chromium" => Some(Self::Chromium),
            _ => None,
        }
    }
}

/// Selection inside a text control, in UTF-16 code units (Win32 convention).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextSelection {
    pub start: u32,
    pub end: u32,
}

/// The field as the operating system sees it.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct NativeTarget {
    /// Top-level window that was in the foreground (HWND as an integer).
    pub window: isize,
    /// Process that owns [`Self::window`].
    pub process_id: u32,
    /// Executable file name of that process, e.g. `chrome.exe`.
    pub executable: Option<String>,
    /// The child window holding keyboard focus (may equal `window`).
    pub focus_window: isize,
    /// Window class of [`Self::focus_window`], e.g. `Edit`, `RichEditD2DPT`.
    pub focus_class: Option<String>,
    /// Caret rectangle in client coordinates of the caret window, if any.
    pub caret_rect: Option<[i32; 4]>,
    /// Selection captured from classic edit controls.
    pub selection: Option<TextSelection>,
    /// Key of the focused UI Automation element held by the backend.
    pub element_key: Option<u64>,
    /// UIA control type id of the focused element (diagnostics only).
    pub control_type: Option<i32>,
    /// UIA framework id (`Win32`, `Chrome`, `WPF`, ...; diagnostics only).
    pub framework: Option<String>,
}

impl NativeTarget {
    /// Classic Win32 edit controls that accept `EM_REPLACESEL` without focus.
    pub fn is_classic_edit(&self) -> bool {
        self.focus_class
            .as_deref()
            .map(is_classic_edit_class)
            .unwrap_or(false)
    }

    pub fn browser(&self) -> Option<BrowserKind> {
        self.executable
            .as_deref()
            .and_then(BrowserKind::from_executable)
    }
}

pub fn is_classic_edit_class(class: &str) -> bool {
    let c = class.to_ascii_lowercase();
    c == "edit"
        || c.starts_with("richedit")
        || c == "richeditd2dpt"
        || c == "windowsforms10.edit"
        || c.starts_with("windowsforms10.edit.")
        || c.starts_with("windowsforms10.richedit")
}

/// The field as a browser extension sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserTarget {
    pub browser: BrowserKind,
    pub tab_id: i64,
    pub window_id: i64,
    pub frame_id: i64,
    /// Opaque token the content script maps back to the DOM element.
    pub token: String,
    /// `input`, `textarea` or `contenteditable`.
    pub kind: String,
}

/// Everything captured for one recording.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TargetSnapshot {
    pub native: Option<NativeTarget>,
    pub browser: Option<BrowserTarget>,
}

impl TargetSnapshot {
    pub fn is_empty(&self) -> bool {
        self.native.is_none() && self.browser.is_none()
    }

    /// One line safe for logs: identifiers and kinds only, never field text
    /// or titles.
    pub fn describe(&self) -> String {
        let native = match &self.native {
            Some(n) => format!(
                "window={:#x} pid={} exe={} focus_class={} uia={} sel={}",
                n.window,
                n.process_id,
                n.executable.as_deref().unwrap_or("?"),
                n.focus_class.as_deref().unwrap_or("?"),
                n.element_key.is_some(),
                n.selection.is_some()
            ),
            None => "native=none".into(),
        };
        let browser = match &self.browser {
            Some(b) => format!(
                " browser={:?} tab={} frame={} kind={}",
                b.browser, b.tab_id, b.frame_id, b.kind
            ),
            None => String::new(),
        };
        format!("{native}{browser}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_kind_from_executable() {
        assert_eq!(
            BrowserKind::from_executable(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            Some(BrowserKind::Chrome)
        );
        assert_eq!(
            BrowserKind::from_executable("MSEDGE.EXE"),
            Some(BrowserKind::Edge)
        );
        assert_eq!(BrowserKind::from_executable("Code.exe"), None);
        assert_eq!(BrowserKind::from_executable("WhatsApp.exe"), None);
    }

    #[test]
    fn classic_edit_classes() {
        for c in ["Edit", "RichEdit20W", "RICHEDIT50W", "RichEditD2DPT"] {
            assert!(is_classic_edit_class(c), "{c}");
        }
        for c in [
            "Chrome_RenderWidgetHostHWND",
            "_WwG",
            "Windows.UI.Core.CoreWindow",
        ] {
            assert!(!is_classic_edit_class(c), "{c}");
        }
    }

    #[test]
    fn describe_never_contains_text_fields() {
        let snap = TargetSnapshot {
            native: Some(NativeTarget {
                window: 0x10,
                process_id: 42,
                executable: Some("notepad.exe".into()),
                focus_class: Some("Edit".into()),
                ..Default::default()
            }),
            browser: None,
        };
        let d = snap.describe();
        assert!(d.contains("notepad.exe"));
        assert!(d.contains("pid=42"));
    }
}
