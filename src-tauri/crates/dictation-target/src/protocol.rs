//! Messages between Handy and the browser extension.
//!
//! Transport: Chrome Native Messaging frames (a 4-byte little-endian length,
//! then UTF-8 JSON). The same framing is used between the native host relay
//! and Handy's local bridge, so the relay only copies frames.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

use crate::target::{BrowserKind, BrowserTarget};

/// Chrome caps messages *to* the extension at 1 MB; refuse anything larger in
/// either direction rather than allocating whatever a peer claims.
pub const MAX_FRAME: usize = 1024 * 1024;

/// Name of the native messaging host registered for Chrome and Edge.
pub const HOST_NAME: &str = "com.pais.handy.dictation_target";

/// Fixed extension id (derived from the public key in the extension's
/// manifest). The host manifest allows only this origin.
pub const EXTENSION_ID: &str = "liaaofcbgjokbeofekgdlocbikpcjfap";

pub fn read_frame(r: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {len} bytes exceeds {MAX_FRAME}"),
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

pub fn write_frame(w: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame too large",
        ));
    }
    w.write_all(&(payload.len() as u32).to_le_bytes())?;
    w.write_all(payload)?;
    w.flush()
}

pub fn write_message<T: Serialize>(w: &mut impl Write, msg: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(msg).map_err(io::Error::other)?;
    write_frame(w, &bytes)
}

pub fn read_message<T: for<'de> Deserialize<'de>>(r: &mut impl Read) -> io::Result<Option<T>> {
    match read_frame(r)? {
        None => Ok(None),
        Some(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
    }
}

/// Handy → extension.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToExtension {
    /// Remember the focused editable element of the active tab.
    Capture { id: u64 },
    /// Insert into a previously captured element.
    Insert {
        id: u64,
        target: BrowserTarget,
        text: String,
    },
    /// Forget a captured element (session ended without inserting).
    Release { target: BrowserTarget },
}

/// Extension → Handy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromExtension {
    Hello {
        browser: BrowserKind,
        version: String,
    },
    Captured {
        id: u64,
        /// `None` when no editable element had focus.
        target: Option<CapturedElement>,
    },
    InsertResult {
        id: u64,
        outcome: InsertOutcome,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapturedElement {
    pub tab_id: i64,
    pub window_id: i64,
    pub frame_id: i64,
    pub token: String,
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InsertOutcome {
    Inserted,
    /// Tab, frame or element no longer exists.
    Gone,
    /// The element exists but insertion failed.
    Failed,
}

/// Relay → Handy, first frame on a bridge connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayHello {
    Auth { token: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frame_roundtrip() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"{\"a\":1}").unwrap();
        assert_eq!(&buf[..4], &7u32.to_le_bytes());
        let mut c = Cursor::new(buf);
        assert_eq!(read_frame(&mut c).unwrap().unwrap(), b"{\"a\":1}");
        assert!(read_frame(&mut c).unwrap().is_none());
    }

    #[test]
    fn oversized_frame_is_rejected() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&((MAX_FRAME as u32) + 1).to_le_bytes());
        assert!(read_frame(&mut Cursor::new(buf)).is_err());
    }

    #[test]
    fn messages_match_extension_json() {
        let m: FromExtension = serde_json::from_str(
            r#"{"type":"captured","id":3,"target":{"tabId":5,"windowId":1,"frameId":0,"token":"t","kind":"textarea"}}"#,
        )
        .unwrap();
        assert!(matches!(
            m,
            FromExtension::Captured {
                id: 3,
                target: Some(_)
            }
        ));
        let m: FromExtension =
            serde_json::from_str(r#"{"type":"insert_result","id":4,"outcome":"gone"}"#).unwrap();
        assert_eq!(
            m,
            FromExtension::InsertResult {
                id: 4,
                outcome: InsertOutcome::Gone
            }
        );
        let m: FromExtension =
            serde_json::from_str(r#"{"type":"hello","browser":"edge","version":"1"}"#).unwrap();
        assert!(matches!(
            m,
            FromExtension::Hello {
                browser: BrowserKind::Edge,
                ..
            }
        ));
        let out = serde_json::to_string(&ToExtension::Capture { id: 9 }).unwrap();
        assert_eq!(out, r#"{"type":"capture","id":9}"#);
    }
}
