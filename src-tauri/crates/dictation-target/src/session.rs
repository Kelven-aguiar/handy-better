//! One record per recording cycle, each with its own target.
//!
//! The registry never holds a "current target": a target belongs to exactly
//! one session, is handed out once for insertion, and is gone when the
//! session ends. A new recording can start (and capture a new target) while an
//! older session is still transcribing or inserting.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::target::TargetSnapshot;

pub type SessionId = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    /// Not a live state of a session: reported for ids the registry has never
    /// seen. A fresh registry is "idle" as a whole.
    Idle,
    Recording,
    Transcribing,
    Inserting,
    Completed,
    Error,
    Cancelled,
}

impl SessionState {
    pub fn is_final(self) -> bool {
        matches!(self, Self::Completed | Self::Error | Self::Cancelled)
    }
}

#[derive(Debug)]
struct Session {
    state: SessionState,
    target: Option<TargetSnapshot>,
    /// The capture for this session is still running (see [`SessionRegistry::begin_awaiting`]).
    awaiting: bool,
}

#[derive(Debug, Default)]
struct Inner {
    next_id: SessionId,
    live: BTreeMap<SessionId, Session>,
    /// The session whose microphone is open, if any.
    recording: Option<SessionId>,
    /// Final states of recent sessions, newest last (for diagnostics/tests).
    finished: VecDeque<(SessionId, SessionState)>,
}

const FINISHED_HISTORY: usize = 32;

/// Thread-safe registry of dictation sessions.
#[derive(Debug, Default)]
pub struct SessionRegistry {
    inner: Mutex<Inner>,
}

/// What ending a session handed back, so the caller can release platform
/// handles held for its target.
#[derive(Debug)]
pub struct Ended {
    pub id: SessionId,
    pub target: Option<TargetSnapshot>,
}

impl SessionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts a new recording session bound to `target`.
    ///
    /// If a previous session was somehow still marked as recording (a stop
    /// that never arrived), it is cancelled and its target returned in the
    /// second slot so it can be released; its target is never carried over.
    pub fn begin(&self, target: TargetSnapshot) -> (SessionId, Option<Ended>) {
        self.begin_inner(Some(target))
    }

    /// Starts a session whose capture is still in flight (a browser capture
    /// can take a few hundred milliseconds and must not delay the
    /// microphone). The capture is added with [`Self::attach`].
    pub fn begin_awaiting(&self) -> (SessionId, Option<Ended>) {
        self.begin_inner(None)
    }

    fn begin_inner(&self, target: Option<TargetSnapshot>) -> (SessionId, Option<Ended>) {
        let mut inner = self.lock();
        let stale = inner
            .recording
            .take()
            .and_then(|old| Self::finish_locked(&mut inner, old, SessionState::Cancelled));
        inner.next_id += 1;
        let id = inner.next_id;
        inner.live.insert(
            id,
            Session {
                state: SessionState::Recording,
                awaiting: target.is_none(),
                target,
            },
        );
        inner.recording = Some(id);
        (id, stale)
    }

    /// Adds the capture of a session started with [`Self::begin_awaiting`].
    /// A capture that arrives for a session that already ended, or that was
    /// not waiting for one, is handed back so it can be released.
    pub fn attach(&self, id: SessionId, target: TargetSnapshot) -> Result<(), TargetSnapshot> {
        let mut inner = self.lock();
        match inner.live.get_mut(&id) {
            Some(s) if s.awaiting => {
                s.awaiting = false;
                s.target = Some(target);
                Ok(())
            }
            _ => Err(target),
        }
    }

    /// Whether the session's capture is still in flight.
    pub fn is_awaiting(&self, id: SessionId) -> bool {
        self.lock().live.get(&id).is_some_and(|s| s.awaiting)
    }

    /// The recording session, if one is open.
    pub fn recording(&self) -> Option<SessionId> {
        self.lock().recording
    }

    /// Recording stopped: the open session moves to `Transcribing`.
    /// Returns its id so the transcription task can carry it.
    pub fn stop_recording(&self) -> Option<SessionId> {
        let mut inner = self.lock();
        let id = inner.recording.take()?;
        if let Some(s) = inner.live.get_mut(&id) {
            s.state = SessionState::Transcribing;
        }
        Some(id)
    }

    /// The transcript is ready: hands out the session's own target exactly
    /// once and moves to `Inserting`. `None` when the session is unknown or
    /// already past this point.
    pub fn begin_insert(&self, id: SessionId) -> Option<TargetSnapshot> {
        let mut inner = self.lock();
        let s = inner.live.get_mut(&id)?;
        if s.state != SessionState::Transcribing {
            return None;
        }
        s.state = SessionState::Inserting;
        s.target.take()
    }

    pub fn complete(&self, id: SessionId) -> Option<Ended> {
        let mut inner = self.lock();
        Self::finish_locked(&mut inner, id, SessionState::Completed)
    }

    pub fn fail(&self, id: SessionId) -> Option<Ended> {
        let mut inner = self.lock();
        Self::finish_locked(&mut inner, id, SessionState::Error)
    }

    pub fn cancel(&self, id: SessionId) -> Option<Ended> {
        let mut inner = self.lock();
        Self::finish_locked(&mut inner, id, SessionState::Cancelled)
    }

    /// Cancels the session that is currently recording, if any.
    pub fn cancel_recording(&self) -> Option<Ended> {
        let mut inner = self.lock();
        let id = inner.recording.take()?;
        Self::finish_locked(&mut inner, id, SessionState::Cancelled)
    }

    fn finish_locked(inner: &mut Inner, id: SessionId, state: SessionState) -> Option<Ended> {
        let session = inner.live.remove(&id)?;
        if inner.recording == Some(id) {
            inner.recording = None;
        }
        inner.finished.push_back((id, state));
        while inner.finished.len() > FINISHED_HISTORY {
            inner.finished.pop_front();
        }
        Some(Ended {
            id,
            target: session.target,
        })
    }

    pub fn state(&self, id: SessionId) -> SessionState {
        let inner = self.lock();
        if let Some(s) = inner.live.get(&id) {
            return s.state;
        }
        inner
            .finished
            .iter()
            .rev()
            .find(|(fid, _)| *fid == id)
            .map(|(_, st)| *st)
            .unwrap_or(SessionState::Idle)
    }

    /// Whether the session still holds its target (not yet handed out or
    /// released).
    pub fn holds_target(&self, id: SessionId) -> bool {
        self.lock()
            .live
            .get(&id)
            .is_some_and(|s| s.target.is_some())
    }

    pub fn live_count(&self) -> usize {
        self.lock().live.len()
    }
}

/// A capture taken at the moment a shortcut key went down, waiting for the
/// recording it may start.
///
/// The shortcut coordinator can defer a start (a press during processing is
/// remembered and replayed later). The field the user meant is the one
/// focused when they pressed, so the press captures, and the start consumes
/// the newest capture that is still fresh.
pub struct ArmedCapture<T> {
    slot: Mutex<Option<(Instant, T)>>,
    max_age: Duration,
}

impl<T> ArmedCapture<T> {
    pub fn new(max_age: Duration) -> Self {
        Self {
            slot: Mutex::new(None),
            max_age,
        }
    }

    /// Stores the capture for the newest press; returns the replaced one so
    /// the caller can release it.
    pub fn arm(&self, at: Instant, value: T) -> Option<T> {
        self.slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace((at, value))
            .map(|(_, v)| v)
    }

    /// Takes the armed capture if it is fresh at `now`. A stale capture is
    /// returned in `Err` so it can be released; it is never used.
    pub fn take(&self, now: Instant) -> Result<Option<T>, T> {
        let taken = self
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match taken {
            None => Ok(None),
            Some((at, v)) if now.saturating_duration_since(at) <= self.max_age => Ok(Some(v)),
            Some((_, v)) => Err(v),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::NativeTarget;

    fn target(window: isize) -> TargetSnapshot {
        TargetSnapshot {
            native: Some(NativeTarget {
                window,
                process_id: window as u32,
                ..Default::default()
            }),
            browser: None,
        }
    }

    fn window_of(t: &TargetSnapshot) -> isize {
        t.native.as_ref().unwrap().window
    }

    #[test]
    fn lifecycle_walks_through_all_states() {
        let reg = SessionRegistry::new();
        assert_eq!(reg.state(1), SessionState::Idle);
        let (id, stale) = reg.begin(target(1));
        assert!(stale.is_none());
        assert_eq!(reg.state(id), SessionState::Recording);
        assert_eq!(reg.stop_recording(), Some(id));
        assert_eq!(reg.state(id), SessionState::Transcribing);
        let t = reg.begin_insert(id).unwrap();
        assert_eq!(window_of(&t), 1);
        assert_eq!(reg.state(id), SessionState::Inserting);
        reg.complete(id).unwrap();
        assert_eq!(reg.state(id), SessionState::Completed);
        assert_eq!(reg.live_count(), 0);
    }

    #[test]
    fn each_recording_gets_its_own_target() {
        let reg = SessionRegistry::new();
        let (a, _) = reg.begin(target(100));
        reg.stop_recording();
        let (b, _) = reg.begin(target(200));
        assert_ne!(a, b);
        // Session A is still transcribing while B records: both keep their own.
        assert_eq!(window_of(&reg.begin_insert(a).unwrap()), 100);
        reg.complete(a);
        reg.stop_recording();
        assert_eq!(window_of(&reg.begin_insert(b).unwrap()), 200);
    }

    #[test]
    fn target_is_handed_out_once() {
        let reg = SessionRegistry::new();
        let (id, _) = reg.begin(target(1));
        reg.stop_recording();
        assert!(reg.begin_insert(id).is_some());
        assert!(reg.begin_insert(id).is_none());
    }

    #[test]
    fn finished_session_target_is_cleared_and_never_reused() {
        let reg = SessionRegistry::new();
        let (a, _) = reg.begin(target(1));
        reg.stop_recording();
        let ended = reg.fail(a).unwrap();
        assert_eq!(window_of(ended.target.as_ref().unwrap()), 1);
        assert!(!reg.holds_target(a));
        assert!(reg.begin_insert(a).is_none());
        // A new session never sees A's target.
        let (b, _) = reg.begin(target(2));
        reg.stop_recording();
        assert_eq!(window_of(&reg.begin_insert(b).unwrap()), 2);
    }

    #[test]
    fn cancel_recording_releases_its_target() {
        let reg = SessionRegistry::new();
        let (a, _) = reg.begin(target(7));
        let ended = reg.cancel_recording().unwrap();
        assert_eq!(ended.id, a);
        assert_eq!(reg.state(a), SessionState::Cancelled);
        assert!(reg.recording().is_none());
        assert!(reg.stop_recording().is_none());
    }

    #[test]
    fn dangling_recording_is_cancelled_not_inherited() {
        let reg = SessionRegistry::new();
        let (a, _) = reg.begin(target(1));
        let (b, stale) = reg.begin(target(2));
        let stale = stale.unwrap();
        assert_eq!(stale.id, a);
        assert_eq!(reg.state(a), SessionState::Cancelled);
        assert_eq!(reg.stop_recording(), Some(b));
        assert_eq!(window_of(&reg.begin_insert(b).unwrap()), 2);
    }

    #[test]
    fn insert_is_refused_while_still_recording() {
        let reg = SessionRegistry::new();
        let (a, _) = reg.begin(target(1));
        assert!(reg.begin_insert(a).is_none());
        assert!(reg.holds_target(a));
    }

    #[test]
    fn five_consecutive_sessions_keep_distinct_targets() {
        let reg = SessionRegistry::new();
        let mut seen = Vec::new();
        for w in 1..=5 {
            let (id, stale) = reg.begin(target(w * 10));
            assert!(stale.is_none());
            assert_eq!(reg.stop_recording(), Some(id));
            let t = reg.begin_insert(id).unwrap();
            seen.push(window_of(&t));
            reg.complete(id);
        }
        assert_eq!(seen, vec![10, 20, 30, 40, 50]);
        assert_eq!(reg.live_count(), 0);
    }

    #[test]
    fn concurrent_sessions_from_threads_do_not_mix_targets() {
        use std::sync::Arc;
        let reg = Arc::new(SessionRegistry::new());
        // Start and stop sequentially (the microphone is exclusive), then
        // insert from many threads at once.
        let mut ids = Vec::new();
        for w in 1..=16 {
            let (id, _) = reg.begin(target(w));
            reg.stop_recording();
            ids.push((id, w));
        }
        let handles: Vec<_> = ids
            .into_iter()
            .map(|(id, w)| {
                let reg = Arc::clone(&reg);
                std::thread::spawn(move || {
                    let t = reg.begin_insert(id).unwrap();
                    assert_eq!(window_of(&t), w);
                    reg.complete(id);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(reg.live_count(), 0);
    }

    #[test]
    fn awaiting_session_receives_its_capture_once() {
        let reg = SessionRegistry::new();
        let (a, _) = reg.begin_awaiting();
        assert!(reg.is_awaiting(a));
        assert!(reg.attach(a, target(5)).is_ok());
        assert!(!reg.is_awaiting(a));
        // A second capture for the same session is refused, not swapped in.
        assert!(reg.attach(a, target(6)).is_err());
        reg.stop_recording();
        assert_eq!(window_of(&reg.begin_insert(a).unwrap()), 5);
    }

    #[test]
    fn late_capture_for_ended_session_is_handed_back() {
        let reg = SessionRegistry::new();
        let (a, _) = reg.begin_awaiting();
        reg.cancel_recording();
        let back = reg.attach(a, target(5)).unwrap_err();
        assert_eq!(window_of(&back), 5);
        // And it never reaches the next session.
        let (b, _) = reg.begin_awaiting();
        assert!(reg.attach(b, target(9)).is_ok());
        reg.stop_recording();
        assert_eq!(window_of(&reg.begin_insert(b).unwrap()), 9);
    }

    #[test]
    fn armed_capture_is_consumed_once_and_expires() {
        let armed = ArmedCapture::new(Duration::from_secs(2));
        let t0 = Instant::now();
        assert!(armed.arm(t0, 1).is_none());
        // A newer press replaces the older capture.
        assert_eq!(armed.arm(t0, 2), Some(1));
        assert_eq!(armed.take(t0 + Duration::from_millis(500)), Ok(Some(2)));
        assert_eq!(armed.take(t0), Ok(None));
        armed.arm(t0, 3);
        assert_eq!(armed.take(t0 + Duration::from_secs(3)), Err(3));
    }
}
