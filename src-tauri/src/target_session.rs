//! Per-session dictation targets: app glue.
//!
//! Each recording captures the field that was focused when its shortcut was
//! pressed, and its transcript is delivered to that field when it is ready,
//! whatever the user is doing by then. The platform work and the delivery
//! rules live in the `dictation-target` crate; this module wires them to the
//! shortcut, the recording lifecycle and Handy's own paste.
//!
//! Windows only for now. Elsewhere (or with the setting off) nothing here
//! runs and Handy pastes into the focused window as before.

use std::sync::mpsc;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use dictation_target::{ArmedCapture, Delivered, DeliveryError, SessionId, SessionRegistry};
#[cfg(target_os = "windows")]
use dictation_target::{PasteFailure, TargetSnapshot};
use log::{debug, info, warn};
use tauri::{AppHandle, Manager};

use crate::settings::get_settings;

/// How long after a key press its capture may still start a recording (a
/// press during processing is replayed when processing ends).
const ARMED_MAX_AGE: Duration = Duration::from_secs(30);
/// Upper bound for a capture (UIA + browser extension) to finish.
const CAPTURE_WAIT: Duration = Duration::from_secs(3);

/// Serializes deliveries: two focus swaps must never interleave.
static DELIVER_LOCK: Mutex<()> = Mutex::new(());

pub struct TargetService {
    registry: SessionRegistry,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    armed: ArmedCapture<mpsc::Receiver<Captured>>,
    #[cfg(target_os = "windows")]
    backend: std::sync::Arc<dictation_target::windows::WindowsBackend>,
}

#[cfg(target_os = "windows")]
type Captured = TargetSnapshot;
#[cfg(not(target_os = "windows"))]
type Captured = ();

pub fn init(app: &AppHandle) {
    #[cfg(target_os = "windows")]
    let backend = {
        use dictation_target::bridge::{default_bridge_file, BrowserBridge};
        let bridge = match BrowserBridge::start(&default_bridge_file()) {
            Ok(b) => Some(b),
            Err(e) => {
                warn!("[target] browser bridge not started: {e}");
                None
            }
        };
        if let Err(e) = register_native_host() {
            warn!("[target] could not register the browser extension host: {e}");
        }
        let settle = Duration::from_millis(get_settings(app).paste_delay_after_ms.max(250));
        std::sync::Arc::new(dictation_target::windows::WindowsBackend::new(
            bridge, settle,
        ))
    };
    app.manage(TargetService {
        registry: SessionRegistry::new(),
        armed: ArmedCapture::new(ARMED_MAX_AGE),
        #[cfg(target_os = "windows")]
        backend,
    });
}

/// Whether recordings capture and deliver to their own target.
pub fn enabled(app: &AppHandle) -> bool {
    cfg!(target_os = "windows") && get_settings(app).insert_into_captured_target
}

fn service(app: &AppHandle) -> Option<tauri::State<'_, TargetService>> {
    app.try_state::<TargetService>()
}

#[cfg(target_os = "windows")]
fn spawn_capture(svc: &TargetService) -> mpsc::Receiver<Captured> {
    let (tx, rx) = mpsc::channel();
    let backend = std::sync::Arc::clone(&svc.backend);
    let _ = std::thread::Builder::new()
        .name("target-capture".into())
        .spawn(move || {
            let started = Instant::now();
            let snap = backend.capture();
            debug!(
                "[target] captured in {:?}: {}",
                started.elapsed(),
                snap.describe()
            );
            if let Err(mpsc::SendError(snap)) = tx.send(snap) {
                backend.release(&snap);
            }
        });
    rx
}

#[cfg(target_os = "windows")]
fn release_later(svc: &TargetService, rx: mpsc::Receiver<Captured>) {
    let backend = std::sync::Arc::clone(&svc.backend);
    std::thread::spawn(move || {
        if let Ok(snap) = rx.recv_timeout(CAPTURE_WAIT) {
            backend.release(&snap);
        }
    });
}

/// Called on every press of a transcribe shortcut, before anything else
/// reacts to it, so the capture sees the field the user was in.
pub fn on_transcribe_press(app: &AppHandle) {
    if !enabled(app) {
        return;
    }
    #[cfg(target_os = "windows")]
    if let Some(svc) = service(app) {
        let rx = spawn_capture(&svc);
        if let Some(replaced) = svc.armed.arm(Instant::now(), rx) {
            release_later(&svc, replaced);
        }
    }
}

/// A recording started: opens its session with the capture from the press
/// that started it (or a fresh one for CLI/signal starts).
pub fn begin_session(app: &AppHandle) -> Option<SessionId> {
    if !enabled(app) {
        return None;
    }
    let svc = service(app)?;
    #[cfg(target_os = "windows")]
    {
        let rx = match svc.armed.take(Instant::now()) {
            Ok(Some(rx)) => rx,
            Ok(None) => spawn_capture(&svc),
            Err(stale) => {
                release_later(&svc, stale);
                spawn_capture(&svc)
            }
        };
        let (id, stale) = svc.registry.begin_awaiting();
        if let Some(ended) = stale.and_then(|e| e.target) {
            svc.backend.release(&ended);
        }
        let app = app.clone();
        std::thread::spawn(move || {
            let snap = rx.recv_timeout(CAPTURE_WAIT).unwrap_or_default();
            if let Some(svc) = service(&app) {
                if let Err(back) = svc.registry.attach(id, snap) {
                    svc.backend.release(&back);
                }
            }
        });
        debug!("[target] session {id} recording");
        Some(id)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = svc;
        None
    }
}

/// Recording stopped: the open session (if any) moves to transcribing.
pub fn stop_recording(app: &AppHandle) -> Option<SessionGuard> {
    let svc = service(app)?;
    // The press that stopped this recording also armed a capture; it must
    // not become the target of some later start that had no press of its own.
    #[cfg(target_os = "windows")]
    match svc.armed.take(Instant::now()) {
        Ok(Some(rx)) | Err(rx) => release_later(&svc, rx),
        Ok(None) => {}
    }
    let id = svc.registry.stop_recording()?;
    Some(SessionGuard {
        app: app.clone(),
        id: Some(id),
    })
}

/// The recording was cancelled or failed to start.
pub fn cancel_recording(app: &AppHandle) {
    if let Some(svc) = service(app) {
        if let Some(ended) = svc.registry.cancel_recording() {
            debug!("[target] session {} cancelled", ended.id);
            release(&svc, ended.target);
        }
    }
}

#[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
fn release(svc: &TargetService, target: Option<dictation_target::TargetSnapshot>) {
    #[cfg(target_os = "windows")]
    if let Some(t) = target {
        svc.backend.release(&t);
    }
}

/// Owns a transcribing session. Dropping it without delivering (cancel,
/// error, empty transcript) ends the session and releases its target, so a
/// target never outlives its recording.
pub struct SessionGuard {
    app: AppHandle,
    id: Option<SessionId>,
}

impl SessionGuard {
    pub fn id(&self) -> Option<SessionId> {
        self.id
    }

    /// Delivers `text` to this session's target. Call from a worker thread:
    /// it may wait for focus and for the target to read the clipboard.
    pub fn deliver(mut self, text: &str) -> Result<Delivered, DeliveryError> {
        let id = self.id.take().ok_or(DeliveryError::NoTarget)?;
        let svc = service(&self.app).ok_or(DeliveryError::NoTarget)?;
        let _serial = DELIVER_LOCK.lock().unwrap_or_else(PoisonError::into_inner);

        let deadline = Instant::now() + CAPTURE_WAIT;
        while svc.registry.is_awaiting(id) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let Some(target) = svc.registry.begin_insert(id) else {
            svc.registry.fail(id);
            return Err(DeliveryError::NoTarget);
        };

        let result = deliver_to(&self.app, &svc, &target, text);
        match &result {
            Ok(how) => {
                info!("[target] session {id} delivered via {how:?}");
                svc.registry.complete(id);
            }
            Err(e) => {
                warn!(
                    "[target] session {id} not delivered ({e:?}); target {}",
                    target.describe()
                );
                svc.registry.fail(id);
            }
        }
        release(&svc, Some(target));
        result
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            if let Some(svc) = service(&self.app) {
                if let Some(ended) = svc.registry.cancel(id) {
                    debug!("[target] session {id} ended without delivery");
                    release(&svc, ended.target);
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn deliver_to(
    app: &AppHandle,
    svc: &TargetService,
    target: &TargetSnapshot,
    text: &str,
) -> Result<Delivered, DeliveryError> {
    let settings = get_settings(app);
    // Handy's own paste adds the trailing space itself; the browser and
    // background paths insert text directly, so add it for them.
    let direct_text = if settings.append_trailing_space {
        format!("{text} ")
    } else {
        text.to_string()
    };
    let original = text.to_string();
    let paste = |_: &str| -> Result<(), PasteFailure> {
        match crate::clipboard::paste(original.clone(), app.clone()) {
            Ok(crate::clipboard::PasteOutcome::Pasted) => Ok(()),
            Ok(crate::clipboard::PasteOutcome::Blocked) => Err(PasteFailure::Blocked),
            Err(e) => Err(PasteFailure::Failed(e)),
        }
    };
    dictation_target::deliver(&*svc.backend, target, &direct_text, &paste)
}

#[cfg(not(target_os = "windows"))]
fn deliver_to(
    _app: &AppHandle,
    _svc: &TargetService,
    _target: &dictation_target::TargetSnapshot,
    _text: &str,
) -> Result<Delivered, DeliveryError> {
    Err(DeliveryError::NoTarget)
}

/// Registers Handy as the native messaging host of the browser extension
/// for Chrome and Edge (per user, no admin rights).
#[cfg(target_os = "windows")]
fn register_native_host() -> std::io::Result<()> {
    use dictation_target::protocol::{EXTENSION_ID, HOST_NAME};
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let exe = std::env::current_exe()?;
    let manifest_path = dictation_target::bridge::default_bridge_file()
        .with_file_name("native-messaging-host.json");
    let manifest = serde_json::json!({
        "name": HOST_NAME,
        "description": "Handy dictation target bridge",
        "path": exe,
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{EXTENSION_ID}/")],
    });
    if let Some(dir) = manifest_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).map_err(std::io::Error::other)?,
    )?;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    for browser_key in [
        r"Software\Google\Chrome\NativeMessagingHosts",
        r"Software\Microsoft\Edge\NativeMessagingHosts",
    ] {
        let (key, _) = hkcu.create_subkey(format!(r"{browser_key}\{HOST_NAME}"))?;
        key.set_value("", &manifest_path.to_string_lossy().to_string())?;
    }
    Ok(())
}

/// Whether this process was started by Chrome/Edge as the native messaging
/// host (its first argument is the extension's origin).
pub fn is_native_host_invocation() -> bool {
    std::env::args()
        .nth(1)
        .is_some_and(|a| a.starts_with("chrome-extension://"))
}

/// Native messaging host mode: relay frames between the browser and the
/// running Handy. Returns the process exit code.
pub fn run_native_host() -> i32 {
    let file = dictation_target::bridge::default_bridge_file();
    match dictation_target::bridge::run_relay(&file, std::io::stdin(), std::io::stdout()) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}
