//! Windows backend: Win32 + UI Automation, plus the browser bridge.
//!
//! All UI Automation objects live on one dedicated MTA thread and are
//! addressed by key, so snapshots stay plain data and COM pointers never
//! cross threads.

use std::collections::HashMap;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId, OpenProcess,
    QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation, IUIAutomationElement};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GetAncestor, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo,
    GetWindowThreadProcessId, IsIconic, IsWindow, SendMessageTimeoutW, SetForegroundWindow,
    ShowWindow, GA_ROOT, GUITHREADINFO, SMTO_ABORTIFHUNG, SMTO_BLOCK, SW_RESTORE,
    SW_SHOWMINNOACTIVE,
};

use crate::bridge::BrowserBridge;
use crate::deliver::{
    BackgroundInsert, BrowserInsert, Liveness, PasteFocused, SwapError, TargetBackend,
};
use crate::target::{BrowserTarget, NativeTarget, TargetSnapshot, TextSelection};

const WM_GETTEXTLENGTH: u32 = 0x000E;
const EM_GETSEL: u32 = 0x00B0;
const EM_SETSEL: u32 = 0x00B1;
const EM_REPLACESEL: u32 = 0x00C2;
const MESSAGE_TIMEOUT_MS: u32 = 500;

/// How long to wait for the extension to report the focused element.
const BROWSER_CAPTURE_TIMEOUT: Duration = Duration::from_millis(400);
const BROWSER_INSERT_TIMEOUT: Duration = Duration::from_secs(3);
/// How long to wait for focus to land on the target during a swap.
const FOCUS_CONFIRM_TIMEOUT: Duration = Duration::from_millis(600);

fn hwnd(v: isize) -> HWND {
    HWND(v as *mut core::ffi::c_void)
}
fn raw(h: HWND) -> isize {
    h.0 as isize
}

// ---------------------------------------------------------------------------
// UI Automation worker
// ---------------------------------------------------------------------------

struct UiaState {
    automation: Option<IUIAutomation>,
    elements: HashMap<u64, IUIAutomationElement>,
    next_key: u64,
}

type Job = Box<dyn FnOnce(&mut UiaState) + Send>;

struct UiaWorker {
    tx: Mutex<Sender<Job>>,
}

impl UiaWorker {
    fn spawn() -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        let _ = std::thread::Builder::new()
            .name("dictation-uia".into())
            .spawn(move || {
                // SAFETY: COM is initialised once for this thread, which owns
                // every UIA object it creates.
                let automation = unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                    CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                };
                if let Err(e) = &automation {
                    log::warn!("[target] UI Automation unavailable: {e}");
                }
                let mut state = UiaState {
                    automation: automation.ok(),
                    elements: HashMap::new(),
                    next_key: 1,
                };
                while let Ok(job) = rx.recv() {
                    job(&mut state);
                }
            });
        Self { tx: Mutex::new(tx) }
    }

    /// Runs `f` on the UIA thread and waits for its result.
    fn call<R: Send + 'static>(
        &self,
        timeout: Duration,
        f: impl FnOnce(&mut UiaState) -> R + Send + 'static,
    ) -> Option<R> {
        let (rtx, rrx) = mpsc::sync_channel(1);
        let job: Job = Box::new(move |s| {
            let _ = rtx.send(f(s));
        });
        self.tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .send(job)
            .ok()?;
        rrx.recv_timeout(timeout).ok()
    }
}

struct FocusedInfo {
    key: u64,
    process_id: u32,
    control_type: i32,
    framework: Option<String>,
}

fn uia_capture_focused(s: &mut UiaState) -> Option<FocusedInfo> {
    let automation = s.automation.as_ref()?;
    // SAFETY: plain UIA calls on the thread that owns `automation`.
    unsafe {
        let el = automation.GetFocusedElement().ok()?;
        let process_id = el.CurrentProcessId().ok()? as u32;
        let control_type = el.CurrentControlType().map(|c| c.0).unwrap_or(0);
        let framework = el.CurrentFrameworkId().ok().map(|b| b.to_string());
        let key = s.next_key;
        s.next_key += 1;
        s.elements.insert(key, el);
        Some(FocusedInfo {
            key,
            process_id,
            control_type,
            framework,
        })
    }
}

fn uia_element_alive(s: &mut UiaState, key: u64, pid: u32) -> bool {
    let Some(el) = s.elements.get(&key) else {
        return false;
    };
    // SAFETY: UIA call on the owning thread. A removed element fails with
    // UIA_E_ELEMENTNOTAVAILABLE.
    unsafe {
        el.CurrentProcessId()
            .map(|p| p as u32 == pid)
            .unwrap_or(false)
    }
}

fn uia_focus_is(s: &mut UiaState, key: u64) -> bool {
    let (Some(automation), Some(el)) = (s.automation.as_ref(), s.elements.get(&key)) else {
        return false;
    };
    // SAFETY: UIA calls on the owning thread.
    unsafe {
        match automation.GetFocusedElement() {
            Ok(focused) => automation
                .CompareElements(&focused, el)
                .map(|b| b.as_bool())
                .unwrap_or(false),
            Err(_) => false,
        }
    }
}

fn uia_set_focus(s: &mut UiaState, key: u64) -> bool {
    let Some(el) = s.elements.get(&key) else {
        return false;
    };
    // SAFETY: UIA call on the owning thread.
    unsafe { el.SetFocus().is_ok() }
}

// ---------------------------------------------------------------------------
// Win32 helpers
// ---------------------------------------------------------------------------

fn window_process(h: HWND) -> (u32, u32) {
    let mut pid = 0u32;
    // SAFETY: `pid` outlives the call.
    let tid = unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    (tid, pid)
}

fn class_name(h: HWND) -> Option<String> {
    let mut buf = [0u16; 256];
    // SAFETY: the buffer is sized by the slice.
    let n = unsafe { GetClassNameW(h, &mut buf) };
    (n > 0).then(|| String::from_utf16_lossy(&buf[..n as usize]))
}

fn executable(pid: u32) -> Option<String> {
    // SAFETY: the handle is checked and closed; the buffer outlives the call.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        r.ok()?;
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Some(full.rsplit('\\').next().unwrap_or(&full).to_string())
    }
}

fn gui_thread_info(tid: u32) -> Option<GUITHREADINFO> {
    let mut gti = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `gti` is a correctly sized out-parameter.
    unsafe { GetGUIThreadInfo(tid, &mut gti).ok()? };
    Some(gti)
}

fn send_timeout(h: HWND, msg: u32, w: usize, l: isize) -> Option<usize> {
    let mut result = 0usize;
    // SAFETY: only scalar parameters, or (EM_REPLACESEL) a string pointer the
    // system marshals into the target process for this system message.
    let ok = unsafe {
        SendMessageTimeoutW(
            h,
            msg,
            WPARAM(w),
            LPARAM(l),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            MESSAGE_TIMEOUT_MS,
            Some(&mut result),
        )
    };
    (ok.0 != 0).then_some(result)
}

fn text_length(h: HWND) -> Option<usize> {
    send_timeout(h, WM_GETTEXTLENGTH, 0, 0)
}

/// Selection of a classic edit control. Uses the packed return value only
/// (no pointers into another process), so it is limited to 16-bit offsets.
fn edit_selection(h: HWND) -> Option<TextSelection> {
    if text_length(h)? > 0xFFFF {
        return None;
    }
    let packed = send_timeout(h, EM_GETSEL, 0, 0)? as u32;
    Some(TextSelection {
        start: packed & 0xFFFF,
        end: packed >> 16,
    })
}

fn foreground_root() -> HWND {
    // SAFETY: no preconditions.
    unsafe {
        let fg = GetForegroundWindow();
        let root = GetAncestor(fg, GA_ROOT);
        if root.0.is_null() {
            fg
        } else {
            root
        }
    }
}

/// Lets this process take the foreground: Windows grants it to the process
/// that produced the last input event, so emit a zero-length mouse move.
fn grant_foreground_rights() {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    // SAFETY: one well-formed INPUT.
    unsafe {
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

fn bring_to_front(target: HWND) -> bool {
    // SAFETY: Win32 window calls with handles checked by IsWindow.
    unsafe {
        if !IsWindow(Some(target)).as_bool() {
            return false;
        }
        if foreground_root() == target {
            return true;
        }
        grant_foreground_rights();
        if SetForegroundWindow(target).as_bool() && foreground_root() == target {
            return true;
        }
        // Fallback: share the current foreground thread's input state.
        let (fg_tid, _) = window_process(GetForegroundWindow());
        let me = GetCurrentThreadId();
        let attached = fg_tid != 0 && fg_tid != me && AttachThreadInput(me, fg_tid, true).as_bool();
        let _ = BringWindowToTop(target);
        let _ = SetForegroundWindow(target);
        if attached {
            let _ = AttachThreadInput(me, fg_tid, false);
        }
        foreground_root() == target
    }
}

fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

// ---------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------

pub struct WindowsBackend {
    uia: UiaWorker,
    bridge: Option<Arc<BrowserBridge>>,
    /// Time to leave focus on the target after pasting, so the target reads
    /// the clipboard before focus moves back.
    settle: Duration,
}

impl WindowsBackend {
    pub fn new(bridge: Option<Arc<BrowserBridge>>, settle: Duration) -> Self {
        Self {
            uia: UiaWorker::spawn(),
            bridge,
            settle,
        }
    }

    /// Captures the focused field. Call on the shortcut press, before any
    /// Handy window appears.
    pub fn capture(&self) -> TargetSnapshot {
        let native = self.capture_native();
        let browser = native.as_ref().and_then(|n| n.browser()).and_then(|kind| {
            self.bridge
                .as_ref()?
                .capture(&kind, BROWSER_CAPTURE_TIMEOUT)
        });
        TargetSnapshot { native, browser }
    }

    fn capture_native(&self) -> Option<NativeTarget> {
        let root = foreground_root();
        if root.0.is_null() {
            return None;
        }
        let (tid, pid) = window_process(root);
        if pid == 0 {
            return None;
        }
        let gti = gui_thread_info(tid);
        let focus = gti.map(|g| g.hwndFocus).filter(|h| !h.0.is_null());
        let focus_window = focus.unwrap_or(root);
        let focus_class = class_name(focus_window);
        let caret_rect = gti.filter(|g| !g.hwndCaret.0.is_null()).map(|g| {
            let RECT {
                left,
                top,
                right,
                bottom,
            } = g.rcCaret;
            [left, top, right, bottom]
        });
        let selection = focus_class
            .as_deref()
            .filter(|c| crate::target::is_classic_edit_class(c))
            .and_then(|_| edit_selection(focus_window));

        let focused = self
            .uia
            .call(Duration::from_millis(800), uia_capture_focused)
            .flatten();
        // The focused element must belong to the foreground process;
        // otherwise focus moved while we looked and it isn't the field.
        let (element_key, control_type, framework) = match focused {
            Some(f) if f.process_id == pid => (Some(f.key), Some(f.control_type), f.framework),
            Some(f) => {
                self.release_element(f.key);
                (None, None, None)
            }
            None => (None, None, None),
        };

        Some(NativeTarget {
            window: raw(root),
            process_id: pid,
            executable: executable(pid),
            focus_window: raw(focus_window),
            focus_class,
            caret_rect,
            selection,
            element_key,
            control_type,
            framework,
        })
    }

    fn release_element(&self, key: u64) {
        let _ = self.uia.call(Duration::from_millis(200), move |s| {
            s.elements.remove(&key);
        });
    }

    /// Releases everything a snapshot holds (UIA element, extension token).
    pub fn release(&self, snapshot: &TargetSnapshot) {
        if let Some(key) = snapshot.native.as_ref().and_then(|n| n.element_key) {
            self.release_element(key);
        }
        if let (Some(b), Some(bridge)) = (&snapshot.browser, &self.bridge) {
            bridge.release(b);
        }
    }

    fn focused_now(&self) -> Option<(HWND, Option<u64>)> {
        let root = foreground_root();
        if root.0.is_null() {
            return None;
        }
        let el = self
            .uia
            .call(Duration::from_millis(500), uia_capture_focused)
            .flatten()
            .map(|f| f.key);
        Some((root, el))
    }

    fn restore_selection(&self, t: &NativeTarget) {
        if let (true, Some(sel)) = (t.is_classic_edit(), t.selection) {
            let _ = send_timeout(
                hwnd(t.focus_window),
                EM_SETSEL,
                sel.start as usize,
                sel.end as isize,
            );
        }
    }
}

impl TargetBackend for WindowsBackend {
    fn browser_insert(&self, target: &BrowserTarget, text: &str) -> BrowserInsert {
        match &self.bridge {
            Some(b) => b.insert(target, text, BROWSER_INSERT_TIMEOUT),
            None => BrowserInsert::Unavailable("bridge not running".into()),
        }
    }

    fn liveness(&self, t: &NativeTarget) -> Liveness {
        let w = hwnd(t.window);
        // SAFETY: IsWindow accepts any value.
        if !unsafe { IsWindow(Some(w)) }.as_bool() || window_process(w).1 != t.process_id {
            return Liveness::Gone;
        }
        if t.focus_window != t.window {
            let f = hwnd(t.focus_window);
            // SAFETY: as above.
            if !unsafe { IsWindow(Some(f)) }.as_bool() {
                return Liveness::Gone;
            }
        }
        if let Some(key) = t.element_key {
            let pid = t.process_id;
            let alive = self
                .uia
                .call(Duration::from_millis(800), move |s| {
                    uia_element_alive(s, key, pid)
                })
                .unwrap_or(false);
            if !alive {
                return Liveness::Gone;
            }
        }
        Liveness::Alive
    }

    fn is_focused(&self, t: &NativeTarget) -> bool {
        if raw(foreground_root()) != t.window {
            return false;
        }
        match t.element_key {
            Some(key) => self
                .uia
                .call(Duration::from_millis(500), move |s| uia_focus_is(s, key))
                .unwrap_or(false),
            None => {
                let (tid, _) = window_process(hwnd(t.window));
                gui_thread_info(tid).map(|g| raw(g.hwndFocus)) == Some(t.focus_window)
            }
        }
    }

    fn insert_background(&self, t: &NativeTarget, text: &str) -> BackgroundInsert {
        let h = hwnd(t.focus_window);
        let Some(before) = text_length(h) else {
            return BackgroundInsert::Unsupported;
        };
        self.restore_selection(t);
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        // wParam TRUE: the replacement can be undone.
        if send_timeout(h, EM_REPLACESEL, 1, wide.as_ptr() as isize).is_none() {
            return BackgroundInsert::Unsupported;
        }
        match text_length(h) {
            Some(after) if after != before => BackgroundInsert::Inserted,
            _ => {
                log::info!("[target] background insert had no effect; trying focus swap");
                BackgroundInsert::Unsupported
            }
        }
    }

    fn insert_with_focus_swap(
        &self,
        t: &NativeTarget,
        text: &str,
        paste: &PasteFocused<'_>,
    ) -> Result<(), SwapError> {
        let target = hwnd(t.window);
        let user = self.focused_now();
        // SAFETY: handle validated by liveness; IsIconic accepts any value.
        let was_minimized = unsafe { IsIconic(target) }.as_bool();
        if was_minimized {
            // SAFETY: as above.
            unsafe {
                let _ = ShowWindow(target, SW_RESTORE);
            }
        }

        let restore_user = |me: &Self| {
            if let Some((user_window, user_el)) = user {
                if user_window != target {
                    bring_to_front(user_window);
                }
                if let Some(key) = user_el {
                    let _ = me
                        .uia
                        .call(Duration::from_millis(500), move |s| uia_set_focus(s, key));
                    me.release_element(key);
                }
            }
            if was_minimized {
                // SAFETY: as above.
                unsafe {
                    let _ = ShowWindow(target, SW_SHOWMINNOACTIVE);
                }
            }
        };

        let focused = bring_to_front(target) && {
            match t.element_key {
                Some(key) => {
                    let _ = self
                        .uia
                        .call(Duration::from_millis(800), move |s| uia_set_focus(s, key));
                }
                None => {
                    // HWND-only target: focus the captured child window via
                    // its thread's input state.
                    let (tid, _) = window_process(target);
                    // SAFETY: attach/detach pair on valid thread ids.
                    unsafe {
                        let me = GetCurrentThreadId();
                        if AttachThreadInput(me, tid, true).as_bool() {
                            let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(
                                hwnd(t.focus_window),
                            ));
                            let _ = AttachThreadInput(me, tid, false);
                        }
                    }
                }
            }
            wait_until(FOCUS_CONFIRM_TIMEOUT, || self.is_focused(t))
        };

        if !focused {
            log::info!("[target] focus could not be confirmed on the captured field");
            restore_user(self);
            return Err(SwapError::FocusNotConfirmed);
        }

        self.restore_selection(t);
        let result = paste(text).map_err(SwapError::Paste);
        std::thread::sleep(self.settle);
        restore_user(self);
        result
    }
}

/// Whether `pid` is this process (Handy's own windows).
pub fn is_own_process(pid: u32) -> bool {
    // SAFETY: no preconditions.
    pid == unsafe { GetCurrentProcessId() }
}
