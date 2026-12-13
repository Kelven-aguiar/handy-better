//! Per-session dictation targets.
//!
//! Each recording captures the field that had focus when it started and the
//! transcript is delivered to that field, whatever is in the foreground when
//! transcription ends. See `deliver` for the delivery order and `session` for
//! the per-recording lifecycle.

pub mod bridge;
pub mod deliver;
pub mod protocol;
pub mod session;
pub mod target;

#[cfg(windows)]
pub mod windows;

pub use deliver::{
    deliver, BackgroundInsert, BrowserInsert, Delivered, DeliveryError, Liveness, PasteFailure,
    SwapError, TargetBackend,
};
pub use session::{ArmedCapture, SessionId, SessionRegistry, SessionState};
pub use target::{BrowserKind, BrowserTarget, NativeTarget, TargetSnapshot, TextSelection};
