//! Reads large request bodies without letting clients fill the gateway's memory.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use axum::{
    body::{Body, Bytes},
    extract::multipart::{Multipart, MultipartError},
    http::StatusCode,
};
use futures_util::StreamExt;
use serde_json::{Map, Value};

pub const MIB: usize = 1024 * 1024;
/// What all uploads may take at once, and those of one key.
const ROOM: usize = 512 * MIB;
const ROOM_PER_KEY: usize = 256 * MIB;
/// All of a form's fields that aren't files.
const MAX_FIELDS: usize = MIB;
const MAX_FILES: usize = 20;
const MAX_TIME: Duration = Duration::from_secs(600);

/// Bytes of uploads in memory, by key.
#[derive(Clone, Default)]
pub struct Room(Arc<Mutex<BTreeMap<String, usize>>>);

/// One request's share of the room, which it gives back at the end.
pub struct Held {
    room: Room,
    key: String,
    bytes: usize,
}

impl Room {
    pub fn hold(&self, key: &str) -> Held {
        Held {
            room: self.clone(),
            key: key.to_owned(),
            bytes: 0,
        }
    }
}

impl Held {
    pub fn grow(&mut self, bytes: usize) -> Result<(), Refusal> {
        let mut used = self.room.0.lock().unwrap_or_else(PoisonError::into_inner);
        let all: usize = used.values().sum();
        let own = used.entry(self.key.clone()).or_default();
        if *own + bytes > ROOM_PER_KEY || all + bytes > ROOM {
            return Err(Refusal {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "uploads_busy",
                message: "Too many large uploads are in progress. Try again shortly.".to_owned(),
            });
        }
        *own += bytes;
        self.bytes += bytes;
        Ok(())
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut used = self.room.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(own) = used.get_mut(&self.key) {
            *own -= self.bytes;
            if *own == 0 {
                used.remove(&self.key);
            }
        }
    }
}

/// Why a body wasn't accepted.
#[derive(Debug)]
pub struct Refusal {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

impl Refusal {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "unsupported_request",
            message: message.into(),
        }
    }

    fn too_large(what: &str, limit: usize) -> Self {
        Self {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            code: "too_large",
            message: format!("{what} can have at most {} MB.", limit / MIB),
        }
    }
}

impl From<MultipartError> for Refusal {
    fn from(err: MultipartError) -> Self {
        Self::invalid(format!("Could not read the form: {}", err.body_text()))
    }
}

/// A file from a form.
#[derive(Clone)]
pub struct Upload {
    pub field: String,
    pub filename: String,
    pub content_type: Option<String>,
    pub data: Bytes,
}

/// A form's fields, and its files in the pieces they arrived in.
pub struct Form {
    pub fields: Value,
    pub files: Vec<(Upload, Vec<Bytes>)>,
}

async fn in_time<T>(
    reading: impl std::future::Future<Output = Result<T, Refusal>>,
) -> Result<T, Refusal> {
    tokio::time::timeout(MAX_TIME, reading)
        .await
        .unwrap_or_else(|_| {
            Err(Refusal {
                status: StatusCode::REQUEST_TIMEOUT,
                code: "upload_timeout",
                message: "The upload took longer than ten minutes.".to_owned(),
            })
        })
}

/// Reads a form whose files can each have `limit` bytes.
pub async fn read_form(
    mut form: Multipart,
    limit: usize,
    held: &mut Held,
) -> Result<Form, Refusal> {
    in_time(async {
        let (mut fields, mut files) = (Map::new(), Vec::new());
        let mut text_bytes = 0;
        while let Some(mut field) = form.next_field().await? {
            let name = field.name().unwrap_or_default().to_owned();
            let Some(filename) = field.file_name().map(str::to_owned) else {
                let mut text = Vec::new();
                while let Some(piece) = field.chunk().await? {
                    text_bytes += piece.len();
                    if text_bytes > MAX_FIELDS {
                        return Err(Refusal::too_large("A form's text fields", MAX_FIELDS));
                    }
                    text.extend_from_slice(&piece);
                }
                let text = String::from_utf8(text)
                    .map_err(|_| Refusal::invalid(format!("{name} isn't text.")))?;
                // A repeated field is a list.
                match fields.get_mut(&name) {
                    Some(Value::Array(list)) => list.push(text.into()),
                    Some(first) => *first = Value::Array(vec![first.take(), text.into()]),
                    None => {
                        fields.insert(name, text.into());
                    }
                }
                continue;
            };
            if files.len() == MAX_FILES {
                return Err(Refusal::invalid("The form has too many files."));
            }
            let content_type = field.content_type().map(str::to_owned);
            let (mut pieces, mut size) = (Vec::new(), 0);
            while let Some(piece) = field.chunk().await? {
                size += piece.len();
                if size > limit {
                    return Err(Refusal::too_large("Each file", limit));
                }
                held.grow(piece.len())?;
                pieces.push(piece);
            }
            let upload = Upload {
                field: name,
                filename,
                content_type,
                data: Bytes::new(),
            };
            files.push((upload, pieces));
        }
        Ok(Form {
            fields: Value::Object(fields),
            files,
        })
    })
    .await
}

impl Form {
    /// The fields, and each file as one piece.
    pub fn joined(self) -> (Value, Vec<Upload>) {
        let join = |(upload, pieces): (Upload, Vec<Bytes>)| Upload {
            data: pieces.concat().into(),
            ..upload
        };
        (self.fields, self.files.into_iter().map(join).collect())
    }
}

/// Reads a body that isn't a form.
pub async fn read_body(body: Body, limit: usize, held: &mut Held) -> Result<Vec<u8>, Refusal> {
    in_time(async {
        let (mut stream, mut data) = (body.into_data_stream(), Vec::new());
        while let Some(piece) = stream.next().await {
            let piece = piece.map_err(|_| Refusal::invalid("The request body broke off."))?;
            if data.len() + piece.len() > limit {
                return Err(Refusal::too_large("The request", limit));
            }
            held.grow(piece.len())?;
            data.extend_from_slice(&piece);
        }
        Ok(data)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_key_cannot_take_all_the_room() {
        let room = Room::default();
        let mut first = room.hold("one");
        first.grow(ROOM_PER_KEY).unwrap();
        assert!(room.hold("one").grow(1).is_err());
        let mut second = room.hold("two");
        second.grow(ROOM_PER_KEY).unwrap();
        assert!(room.hold("three").grow(1).is_err());
        drop(first);
        room.hold("three").grow(1).unwrap();
        drop(second);
        assert!(room.0.lock().unwrap().is_empty());
    }
}
