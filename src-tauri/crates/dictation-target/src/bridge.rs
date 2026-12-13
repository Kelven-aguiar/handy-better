//! Local bridge between Handy and the browser extension.
//!
//! Chrome/Edge start the native messaging host (Handy's own executable in
//! relay mode) when the extension connects. The relay authenticates to the
//! running Handy over a loopback TCP socket with a per-run secret read from
//! the bridge file, then copies frames in both directions.
//!
//! Loopback is used instead of a named pipe so the same code runs (and is
//! tested) on every platform; the secret keeps other local processes from
//! driving the extension.

use std::collections::HashMap;
use std::io::{self, BufWriter, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::deliver::BrowserInsert;
use crate::protocol::{
    read_message, write_frame, write_message, FromExtension, InsertOutcome, RelayHello, ToExtension,
};
use crate::target::{BrowserKind, BrowserTarget};

/// Contents of the bridge file the relay reads.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BridgeInfo {
    pub port: u16,
    pub token: String,
}

/// Where the bridge file lives: next to Handy's other per-user data.
pub fn default_bridge_file() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    base.join("com.pais.handy").join("dictation-bridge.json")
}

fn random_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..4u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i);
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default(),
        );
        h.write_u32(std::process::id());
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

type Pending = Arc<Mutex<HashMap<u64, Sender<FromExtension>>>>;

struct Connection {
    id: u64,
    browser: BrowserKind,
    writer: Mutex<BufWriter<TcpStream>>,
}

pub struct BrowserBridge {
    info: BridgeInfo,
    connections: Mutex<Vec<Arc<Connection>>>,
    pending: Pending,
    next_id: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl BrowserBridge {
    /// Listens on an ephemeral loopback port and writes the bridge file.
    pub fn start(bridge_file: &Path) -> io::Result<Arc<Self>> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        let info = BridgeInfo {
            port: listener.local_addr()?.port(),
            token: random_token(),
        };
        if let Some(dir) = bridge_file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(
            bridge_file,
            serde_json::to_vec(&info).map_err(io::Error::other)?,
        )?;
        let bridge = Arc::new(Self {
            info,
            connections: Mutex::new(Vec::new()),
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: AtomicU64::new(1),
        });
        let accept = Arc::clone(&bridge);
        std::thread::Builder::new()
            .name("dictation-bridge".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    match stream {
                        Ok(s) => {
                            let b = Arc::clone(&accept);
                            let _ = std::thread::Builder::new()
                                .name("dictation-bridge-conn".into())
                                .spawn(move || b.serve(s));
                        }
                        Err(e) => log::debug!("[bridge] accept failed: {e}"),
                    }
                }
            })?;
        Ok(bridge)
    }

    pub fn info(&self) -> &BridgeInfo {
        &self.info
    }

    fn serve(self: Arc<Self>, stream: TcpStream) {
        let _ = stream.set_nodelay(true);
        let mut reader = match stream.try_clone() {
            Ok(r) => r,
            Err(_) => return,
        };
        // Authenticate quickly or drop.
        let _ = reader.set_read_timeout(Some(Duration::from_secs(5)));
        match read_message::<RelayHello>(&mut reader) {
            Ok(Some(RelayHello::Auth { token })) if token == self.info.token => {}
            _ => {
                log::warn!("[bridge] rejected an unauthenticated connection");
                return;
            }
        }
        let browser = match read_message::<FromExtension>(&mut reader) {
            Ok(Some(FromExtension::Hello { browser, version })) => {
                log::info!("[bridge] extension connected: {browser:?} v{version}");
                browser
            }
            _ => return,
        };
        let _ = reader.set_read_timeout(None);
        let conn = Arc::new(Connection {
            id: self.next_id.fetch_add(1, Ordering::SeqCst),
            browser,
            writer: Mutex::new(BufWriter::new(stream)),
        });
        lock(&self.connections).push(Arc::clone(&conn));

        loop {
            match read_message::<FromExtension>(&mut reader) {
                Ok(Some(msg)) => {
                    let id = match &msg {
                        FromExtension::Captured { id, .. }
                        | FromExtension::InsertResult { id, .. } => Some(*id),
                        FromExtension::Hello { .. } => None,
                    };
                    if let Some(id) = id {
                        if let Some(tx) = lock(&self.pending).remove(&id) {
                            let _ = tx.send(msg);
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    log::debug!("[bridge] connection closed: {e}");
                    break;
                }
            }
        }
        lock(&self.connections).retain(|c| c.id != conn.id);
        log::info!("[bridge] extension disconnected: {:?}", conn.browser);
    }

    pub fn connected_browsers(&self) -> Vec<BrowserKind> {
        lock(&self.connections)
            .iter()
            .map(|c| c.browser.clone())
            .collect()
    }

    fn connection_for(&self, browser: &BrowserKind) -> Option<Arc<Connection>> {
        let conns = lock(&self.connections);
        conns
            .iter()
            .rev()
            .find(|c| &c.browser == browser)
            .or_else(|| {
                // An extension that could not tell its brand still serves
                // the only Chromium-family browser it can be.
                let generic: Vec<_> = conns
                    .iter()
                    .filter(|c| c.browser == BrowserKind::Chromium)
                    .collect();
                (generic.len() == 1).then(|| generic[0])
            })
            .cloned()
    }

    fn request(
        &self,
        conn: &Connection,
        make: impl FnOnce(u64) -> ToExtension,
        timeout: Duration,
    ) -> Option<FromExtension> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        lock(&self.pending).insert(id, tx);
        let sent = {
            let mut w = lock(&conn.writer);
            write_message(&mut *w, &make(id))
        };
        if let Err(e) = sent {
            log::debug!("[bridge] send failed: {e}");
            lock(&self.pending).remove(&id);
            return None;
        }
        let reply = rx.recv_timeout(timeout).ok();
        lock(&self.pending).remove(&id);
        reply
    }

    /// Asks the extension in `browser` for its focused editable element.
    pub fn capture(&self, browser: &BrowserKind, timeout: Duration) -> Option<BrowserTarget> {
        let conn = self.connection_for(browser)?;
        match self.request(&conn, |id| ToExtension::Capture { id }, timeout)? {
            FromExtension::Captured {
                target: Some(el), ..
            } => Some(BrowserTarget {
                browser: conn.browser.clone(),
                tab_id: el.tab_id,
                window_id: el.window_id,
                frame_id: el.frame_id,
                token: el.token,
                kind: el.kind,
            }),
            _ => None,
        }
    }

    pub fn insert(&self, target: &BrowserTarget, text: &str, timeout: Duration) -> BrowserInsert {
        let Some(conn) = self.connection_for(&target.browser) else {
            return BrowserInsert::Unavailable("extension not connected".into());
        };
        let reply = self.request(
            &conn,
            |id| ToExtension::Insert {
                id,
                target: target.clone(),
                text: text.to_string(),
            },
            timeout,
        );
        match reply {
            Some(FromExtension::InsertResult { outcome, .. }) => match outcome {
                InsertOutcome::Inserted => BrowserInsert::Inserted,
                InsertOutcome::Gone => BrowserInsert::Gone,
                // The element is still there; native delivery may manage.
                InsertOutcome::Failed => {
                    BrowserInsert::Unavailable("extension could not insert".into())
                }
            },
            _ => BrowserInsert::Unavailable("no answer from extension".into()),
        }
    }

    pub fn release(&self, target: &BrowserTarget) {
        if let Some(conn) = self.connection_for(&target.browser) {
            let mut w = lock(&conn.writer);
            let _ = write_message(
                &mut *w,
                &ToExtension::Release {
                    target: target.clone(),
                },
            );
        }
    }
}

/// Native messaging host relay: what Handy's executable does when Chrome or
/// Edge starts it. Copies frames between the browser (`browser_in` /
/// `browser_out`, i.e. stdin/stdout) and the running Handy's bridge.
pub fn run_relay(
    bridge_file: &Path,
    browser_in: impl Read + Send + 'static,
    browser_out: impl Write,
) -> io::Result<()> {
    let info: BridgeInfo = serde_json::from_slice(&std::fs::read(bridge_file)?)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let stream = TcpStream::connect_timeout(
        &SocketAddr::from((Ipv4Addr::LOCALHOST, info.port)),
        Duration::from_secs(2),
    )?;
    let _ = stream.set_nodelay(true);
    let mut to_handy = stream.try_clone()?;
    write_message(&mut to_handy, &RelayHello::Auth { token: info.token })?;

    // Browser -> Handy on a thread; Handy -> browser here.
    let up = std::thread::spawn(move || -> io::Result<()> {
        let mut browser_in = browser_in;
        while let Some(frame) = crate::protocol::read_frame(&mut browser_in)? {
            write_frame(&mut to_handy, &frame)?;
        }
        let _ = to_handy.shutdown(std::net::Shutdown::Both);
        Ok(())
    });
    let mut from_handy = stream;
    let mut browser_out = browser_out;
    while let Some(frame) = crate::protocol::read_frame(&mut from_handy)? {
        write_frame(&mut browser_out, &frame)?;
    }
    let _ = up.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{read_frame, CapturedElement};

    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dictation-target-test-{}-{}",
            std::process::id(),
            name
        ));
        dir.join("bridge.json")
    }

    /// A fake extension speaking over a raw authenticated socket.
    fn fake_extension(
        info: &BridgeInfo,
        browser: BrowserKind,
        answer: impl Fn(ToExtension) -> Option<FromExtension> + Send + 'static,
    ) {
        let mut s = TcpStream::connect(("127.0.0.1", info.port)).unwrap();
        write_message(
            &mut s,
            &RelayHello::Auth {
                token: info.token.clone(),
            },
        )
        .unwrap();
        write_message(
            &mut s,
            &FromExtension::Hello {
                browser,
                version: "test".into(),
            },
        )
        .unwrap();
        std::thread::spawn(move || {
            let mut r = s.try_clone().unwrap();
            while let Ok(Some(msg)) = read_message::<ToExtension>(&mut r) {
                if let Some(reply) = answer(msg) {
                    write_message(&mut s, &reply).unwrap();
                }
            }
        });
    }

    fn wait_connected(b: &BrowserBridge, n: usize) {
        for _ in 0..200 {
            if b.connected_browsers().len() >= n {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("extension did not connect");
    }

    #[test]
    fn capture_and_insert_roundtrip_routes_by_browser() {
        let file = temp_file("roundtrip");
        let bridge = BrowserBridge::start(&file).unwrap();
        let info: BridgeInfo = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(&info, bridge.info());

        for (browser, tab) in [(BrowserKind::Chrome, 1), (BrowserKind::Edge, 2)] {
            fake_extension(&info, browser, move |m| match m {
                ToExtension::Capture { id } => Some(FromExtension::Captured {
                    id,
                    target: Some(CapturedElement {
                        tab_id: tab,
                        window_id: 1,
                        frame_id: 0,
                        token: format!("tok{tab}"),
                        kind: "textarea".into(),
                    }),
                }),
                ToExtension::Insert { id, target, .. } => Some(FromExtension::InsertResult {
                    id,
                    outcome: if target.token == format!("tok{tab}") {
                        InsertOutcome::Inserted
                    } else {
                        InsertOutcome::Gone
                    },
                }),
                ToExtension::Release { .. } => None,
            });
        }
        wait_connected(&bridge, 2);

        let t = Duration::from_secs(2);
        let edge = bridge.capture(&BrowserKind::Edge, t).unwrap();
        assert_eq!(edge.tab_id, 2);
        assert_eq!(edge.browser, BrowserKind::Edge);
        let chrome = bridge.capture(&BrowserKind::Chrome, t).unwrap();
        assert_eq!(chrome.tab_id, 1);
        assert!(bridge.capture(&BrowserKind::Brave, t).is_none());

        assert_eq!(bridge.insert(&edge, "x", t), BrowserInsert::Inserted);
        let mut stale = chrome.clone();
        stale.token = "old".into();
        assert_eq!(bridge.insert(&stale, "x", t), BrowserInsert::Gone);
    }

    #[test]
    fn wrong_token_is_rejected() {
        let file = temp_file("auth");
        let bridge = BrowserBridge::start(&file).unwrap();
        let mut bad = bridge.info().clone();
        bad.token = "nope".into();
        fake_extension(&bad, BrowserKind::Chrome, |_| None);
        std::thread::sleep(Duration::from_millis(200));
        assert!(bridge.connected_browsers().is_empty());
    }

    #[test]
    fn silent_extension_times_out_as_unavailable() {
        let file = temp_file("timeout");
        let bridge = BrowserBridge::start(&file).unwrap();
        fake_extension(bridge.info(), BrowserKind::Chrome, |_| None);
        wait_connected(&bridge, 1);
        let target = BrowserTarget {
            browser: BrowserKind::Chrome,
            tab_id: 1,
            window_id: 1,
            frame_id: 0,
            token: "t".into(),
            kind: "input".into(),
        };
        assert!(matches!(
            bridge.insert(&target, "x", Duration::from_millis(100)),
            BrowserInsert::Unavailable(_)
        ));
    }

    #[test]
    fn relay_copies_frames_both_ways() {
        let file = temp_file("relay");
        let bridge = BrowserBridge::start(&file).unwrap();

        // Browser side: stdin carries hello + a captured reply; stdout gets
        // whatever Handy sends.
        let (mut browser_tx, relay_stdin) = os_pipe();
        let out = Arc::new(Mutex::new(Vec::<u8>::new()));
        let out2 = Arc::clone(&out);
        let file2 = file.clone();
        std::thread::spawn(move || {
            let _ = run_relay(&file2, relay_stdin, SharedVec(out2));
        });
        write_message(
            &mut browser_tx,
            &FromExtension::Hello {
                browser: BrowserKind::Chrome,
                version: "1".into(),
            },
        )
        .unwrap();
        wait_connected(&bridge, 1);

        // Handy asks for a capture; read it from the relay's stdout and answer.
        let b2 = Arc::clone(&bridge);
        let asker =
            std::thread::spawn(move || b2.capture(&BrowserKind::Chrome, Duration::from_secs(2)));
        let id = loop {
            let buf = lock(&out).clone();
            if let Ok(Some(frame)) = read_frame(&mut std::io::Cursor::new(buf)) {
                let m: ToExtension = serde_json::from_slice(&frame).unwrap();
                match m {
                    ToExtension::Capture { id } => break id,
                    other => panic!("unexpected {other:?}"),
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        write_message(
            &mut browser_tx,
            &FromExtension::Captured {
                id,
                target: Some(CapturedElement {
                    tab_id: 9,
                    window_id: 1,
                    frame_id: 3,
                    token: "z".into(),
                    kind: "contenteditable".into(),
                }),
            },
        )
        .unwrap();
        let got = asker.join().unwrap().unwrap();
        assert_eq!((got.tab_id, got.frame_id), (9, 3));
    }

    struct SharedVec(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedVec {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            lock(&self.0).extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// In-process pipe: a writer and a blocking reader.
    fn os_pipe() -> (PipeWriter, PipeReader) {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        (
            PipeWriter(tx),
            PipeReader {
                rx,
                buf: Vec::new(),
            },
        )
    }
    struct PipeWriter(Sender<Vec<u8>>);
    impl Write for PipeWriter {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.send(b.to_vec()).map_err(io::Error::other)?;
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    struct PipeReader {
        rx: mpsc::Receiver<Vec<u8>>,
        buf: Vec<u8>,
    }
    impl Read for PipeReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.buf.is_empty() {
                match self.rx.recv() {
                    Ok(b) => self.buf = b,
                    Err(_) => return Ok(0),
                }
            }
            let n = out.len().min(self.buf.len());
            out[..n].copy_from_slice(&self.buf[..n]);
            self.buf.drain(..n);
            Ok(n)
        }
    }
}
