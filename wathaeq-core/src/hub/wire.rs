// SPDX-License-Identifier: MPL-2.0
//! The flat, bounded JSON subset used by the desktop Hub v1 protocol.
#![forbid(unsafe_code)]
use std::io::{self, Read, Write};

#[derive(Clone, Copy)]
pub enum Mode {
    Select,
    Request,
    Recent,
}

impl Mode {
    /// Arguments after the program name. No other combination is private.
    pub fn from_args(args: &[std::ffi::OsString]) -> Option<Self> {
        let [flag] = args else { return None };
        match flag.to_str()? {
            "--hub-select" => Some(Self::Select),
            "--hub-request" => Some(Self::Request),
            "--hub-recent" => Some(Self::Recent),
            _ => None,
        }
    }
}

// One canonical spelling per replay key.
pub(super) fn uuid(text: &str) -> bool {
    text.len() == 36
        && text != "00000000-0000-0000-0000-000000000000"
        && text.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

fn reference(text: &str) -> Option<()> {
    let mut parts = text.strip_prefix("maktab://open/")?.split('/');
    (matches!(parts.next()?, "us" | "eu" | "me-ksa")
        && uuid(parts.next()?)
        && uuid(parts.next()?)
        && parts.next().is_none())
    .then_some(())
}

pub enum Action {
    Status,
    Wake(u64),
    OpenRef(String),
    Recent(String),
}

/// Valid syntax confers no authority over a document or local grant.
pub struct Request {
    id: String,
    pub expires: u64,
    pub handle: String,
    pub action: Action,
}

pub enum Outcome {
    Accepted(Option<u32>),
    Rejected,
    Busy,
}

impl Request {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Selection has empty stdin. The two other modes have exactly one frame.
    pub fn read(mode: Mode, mut input: impl Read) -> Option<Self> {
        let mut prefix = [0; 4];
        input.read_exact(&mut prefix).ok()?;
        let len = u32::from_be_bytes(prefix) as usize;
        if !(1..=65536).contains(&len) {
            return None;
        }
        let mut body = vec![0; len];
        input.read_exact(&mut body).ok()?;
        if input.read(&mut [0]).ok()? != 0 {
            return None;
        }
        // All valid v1 objects are flat and none of their allowed keys or
        // values can contain a comma. Count separators before accepting the
        // map: Value coalesces duplicate keys, including escaped spellings.
        let json: serde_json::Value = serde_json::from_slice(&body).ok()?;
        let fields = json.as_object()?;
        if body.iter().filter(|&&byte| byte == b',').count() + 1 != fields.len()
            || json["v"].as_u64()? != 1
        {
            return None;
        }
        let id = json["request_id"].as_str()?;
        let handle = json["scope_handle"].as_str()?;
        let expires = json["expires"].as_u64()?;
        if !uuid(id) || !uuid(handle) {
            return None;
        }
        // Each alternative requires all its fields and the exact number
        // of keys. No extensions (including explicit nulls) are accepted.
        let action = match mode {
            Mode::Recent if fields.len() == 5 => {
                let book = json["bookmark"].as_str()?;
                if !uuid(book) {
                    return None;
                }
                Action::Recent(book.to_owned())
            }
            Mode::Request if json["target_app"].as_str()? == "wathaeq" => {
                match (json["kind"].as_str()?, fields.len()) {
                    ("Status", 6) => Action::Status,
                    ("Wake", 7) => Action::Wake(json["change_seq"].as_u64()?),
                    ("OpenRef", 7) => {
                        let url = json["reference"].as_str()?;
                        reference(url)?;
                        Action::OpenRef(url.to_owned())
                    }
                    _ => return None,
                }
            }
            _ => return None,
        };
        Some(Self {
            id: id.to_owned(),
            expires,
            handle: handle.to_owned(),
            action,
        })
    }

    pub fn write_reply(&self, mut output: impl Write, outcome: &Outcome) -> io::Result<()> {
        let (result, count) = match outcome {
            Outcome::Accepted(n) => ("Accepted", *n),
            Outcome::Rejected => ("Rejected", None),
            Outcome::Busy => ("Busy", None),
        };
        let extra = count
            .map(|n| format!(r#","pending_count":{n}"#))
            .unwrap_or_default();
        // id is private and can only contain canonical UUID characters.
        let body = format!(
            r#"{{"v":1,"request_id":"{}","result":"{result}"{extra}}}"#,
            self.id
        );
        output.write_all(&(body.len() as u32).to_be_bytes())?;
        output.write_all(body.as_bytes())?;
        output.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reply_shape_and_correlation() {
        let request = Request {
            id: "11111111-1111-1111-1111-111111111111".into(),
            expires: 100,
            handle: "22222222-2222-2222-2222-222222222222".into(),
            action: Action::Status,
        };
        for (outcome, tail) in [
            (
                Outcome::Accepted(Some(3)),
                r#""Accepted","pending_count":3"#,
            ),
            (Outcome::Accepted(None), r#""Accepted""#),
            (Outcome::Busy, r#""Busy""#),
            (Outcome::Rejected, r#""Rejected""#),
        ] {
            let mut frame = Vec::new();
            request.write_reply(&mut frame, &outcome).unwrap();
            let expected = format!(
                r#"{{"v":1,"request_id":"{}","result":{tail}}}"#,
                request.id()
            );
            assert_eq!(frame[..4], (expected.len() as u32).to_be_bytes());
            assert_eq!(&frame[4..], expected.as_bytes());
        }
    }
}
