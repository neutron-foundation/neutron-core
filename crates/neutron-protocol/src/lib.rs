//! Framing for the Neutron core protocol: a 4-byte little-endian length,
//! then that many bytes of UTF-8 JSON holding one object. See
//! `docs/protocol.md`.

use serde_json::{json, Map, Value};
use std::io::{self, Read, Write};

/// Protocol version this crate speaks.
pub const VERSION: u64 = 1;
/// Largest frame either side accepts.
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

/// Reads one message. Returns `Ok(None)` at a clean end of input.
pub fn read(r: &mut impl Read) -> io::Result<Option<Map<String, Value>>> {
    let mut header = [0u8; 4];
    match r.read_exact(&mut header) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(header) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("frame of {len} bytes is too large")));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    match serde_json::from_slice(&body) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        Ok(_) => Err(io::Error::new(io::ErrorKind::InvalidData, "message is not a JSON object")),
        Err(e) => Err(io::Error::new(io::ErrorKind::InvalidData, e)),
    }
}

/// Writes one message and flushes it.
pub fn write(w: &mut impl Write, message: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(message)?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "message is too large"));
    }
    w.write_all(&(body.len() as u32).to_le_bytes())?;
    w.write_all(&body)?;
    w.flush()
}

/// One decoded message.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Request { id: i64, method: String, params: Value },
    Response { id: i64, outcome: Result<Value, Value> },
    Event { name: String, params: Value },
}

impl Message {
    pub fn parse(map: Map<String, Value>) -> Option<Message> {
        let params = |m: &Map<String, Value>| m.get("params").cloned().unwrap_or_else(|| json!({}));
        if let Some(method) = map.get("method").and_then(Value::as_str) {
            return Some(Message::Request { id: map.get("id")?.as_i64()?, method: method.to_owned(), params: params(&map) });
        }
        if let Some(name) = map.get("event").and_then(Value::as_str) {
            return Some(Message::Event { name: name.to_owned(), params: params(&map) });
        }
        let id = map.get("id")?.as_i64()?;
        let outcome = match (map.get("result"), map.get("error")) {
            (_, Some(error)) => Err(error.clone()),
            (Some(result), None) => Ok(result.clone()),
            (None, None) => Ok(json!({})),
        };
        Some(Message::Response { id, outcome })
    }

    pub fn to_value(&self) -> Value {
        match self {
            Message::Request { id, method, params } => json!({ "id": id, "method": method, "params": params }),
            Message::Response { id, outcome: Ok(result) } => json!({ "id": id, "result": result }),
            Message::Response { id, outcome: Err(error) } => json!({ "id": id, "error": error }),
            Message::Event { name, params } => json!({ "event": name, "params": params }),
        }
    }
}

/// An error object, as used in error responses.
pub fn error(code: &str, message: impl Into<String>) -> Value {
    json!({ "code": code, "message": message.into() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_rejects_bad_frames() {
        let mut buf = Vec::new();
        write(&mut buf, &json!({ "id": 3, "method": "window.create", "params": { "url": "particle://app/" } })).unwrap();
        write(&mut buf, &json!({ "event": "core.hello", "params": { "protocol": 1 } })).unwrap();
        let first_len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
        assert_eq!(&buf[4..4 + first_len][..1], b"{", "length prefix is little-endian and covers one object");
        let mut r = &buf[..];
        let first = Message::parse(read(&mut r).unwrap().unwrap()).unwrap();
        assert_eq!(first, Message::Request { id: 3, method: "window.create".into(), params: json!({ "url": "particle://app/" }) });
        let second = Message::parse(read(&mut r).unwrap().unwrap()).unwrap();
        assert!(matches!(second, Message::Event { ref name, .. } if name == "core.hello"));
        assert!(read(&mut r).unwrap().is_none());

        // A truncated body is an error, not a clean end.
        let mut short = &buf[..10];
        assert!(read(&mut short).is_err());
        // An oversized length is rejected before allocating.
        let huge = ((MAX_FRAME + 1) as u32).to_le_bytes();
        assert!(read(&mut &huge[..]).is_err());
        // Non-object JSON is rejected.
        let mut arr = Vec::new();
        write(&mut arr, &json!([1, 2])).unwrap();
        assert!(read(&mut &arr[..]).is_err());
    }

    #[test]
    fn error_responses_parse_as_err() {
        let m = Message::parse(serde_json::from_value(json!({ "id": 9, "error": { "code": "no_window" } })).unwrap()).unwrap();
        assert_eq!(m, Message::Response { id: 9, outcome: Err(json!({ "code": "no_window" })) });
    }
}
