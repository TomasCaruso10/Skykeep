//! What `skykeep mcp` and the running app say to each other over the private channel
//! ([`crate::channel`]): length-prefixed JSON frames, each request answered by the same id.
//!
//! Versioned as the session bus's `Today1` is: the version is in every frame, and an app that
//! speaks another refuses with words a person can act on, rather than misreading a field. A
//! request may be answered with `Waiting` first (a change waiting for the person to allow it),
//! then with its one final answer.

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The version of this protocol. Raised only for a change an older side would misread.
pub const VERSION: u32 = 1;

/// The largest frame either side takes. A note's page is at most 8,000 characters and lists
/// are bounded, so an answer is far under this; a bigger length is a broken or hostile peer.
pub const MAX_FRAME: usize = 1 << 20;

/// A request from `skykeep mcp`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub v: u32,
    pub id: u64,
    pub call: Call,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Call {
    /// The first request on a connection: the key the AI app was set up with.
    Hello { key: String },
    /// A tool, by its MCP name, with the arguments the AI app gave.
    Tool {
        name: String,
        arguments: serde_json::Value,
    },
    /// One reply to a challenge issued on this authenticated socket. Never a tool.
    Decision { challenge: String, allow: bool },
    /// The AI app gave up on request `id` (the person stopped it): it ends, and a change it
    /// was waiting on stops waiting. Answered by nothing; `id`'s own answer says it ended.
    Cancel { id: u64 },
}

/// An answer from the app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub v: u32,
    pub id: u64,
    pub answer: Answer,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Answer {
    /// The key is good: the connection's name, as the person gave it.
    Welcome { name: String },
    /// Not final: the request waits for the person, said in words.
    Waiting { message: String },
    /// Non-final, only issued by a host that trusts its interactive MCP client.
    Confirm { challenge: String, message: String },
    /// The tool's answer.
    Done { value: serde_json::Value },
    /// The tool could not do what was asked, and what to do next.
    Failed { error: ToolError },
}

/// Why a request was not done, said for the AI app's model and the person reading along: what
/// happened, and the next step that fixes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolError {
    /// Stable, for a program: `not_allowed`, `denied`, `removed`, `paused`, `not_found`, …
    pub code: String,
    pub message: String,
    pub next_step: String,
}

impl ToolError {
    #[must_use]
    pub fn new(code: &str, message: impl Into<String>, next_step: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            next_step: next_step.into(),
        }
    }
}

/// Write one frame: its length as four bytes, big-endian, then its JSON.
pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    w: &mut W,
    value: &T,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(value)?;
    if body.len() > MAX_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "a frame larger than the channel takes",
        ));
    }
    let len = u32::try_from(body.len()).map_err(std::io::Error::other)?;
    w.write_all(&len.to_be_bytes()).await?;
    w.write_all(&body).await?;
    w.flush().await
}

/// Read one frame, waiting as long as it takes for it to begin — a chat may sit for hours
/// between requests — but no longer than `within` for the rest of it once it has: a peer that
/// starts a frame and stops can't hold the reader for ever.
pub async fn read_frame_within<R: AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(
    r: &mut R,
    within: std::time::Duration,
) -> std::io::Result<Option<T>> {
    let mut first = [0u8; 1];
    match r.read_exact(&mut first).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let rest = async {
        let mut len = [0u8; 4];
        len[0] = first[0];
        r.read_exact(&mut len[1..]).await?;
        body(r, len).await
    };
    match tokio::time::timeout(within, rest).await {
        Ok(read) => read.map(Some),
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "a frame was begun and not finished",
        )),
    }
}

async fn body<R: AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(
    r: &mut R,
    len: [u8; 4],
) -> std::io::Result<T> {
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "a frame larger than the channel takes",
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    serde_json::from_slice(&body)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Read one frame. `None` when the other side closed the channel between frames; an error for
/// one cut off, too large, or not the JSON expected.
pub async fn read_frame<R: AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(
    r: &mut R,
) -> std::io::Result<Option<T>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    body(r, len).await.map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame reads back as written; a length past the limit is refused before anything is
    /// allocated for it; a channel closed between frames is an end, not an error.
    #[tokio::test]
    async fn frames_round_trip_and_refuse_what_is_too_large() {
        let (mut a, mut b) = tokio::io::duplex(4096);
        let sent = Request {
            v: VERSION,
            id: 7,
            call: Call::Tool {
                name: "notes_search".into(),
                arguments: serde_json::json!({ "query": "milk" }),
            },
        };
        write_frame(&mut a, &sent).await.unwrap();
        let got: Request = read_frame(&mut b).await.unwrap().unwrap();
        assert_eq!(got, sent);

        a.write_all(&(u32::MAX).to_be_bytes()).await.unwrap();
        let err = read_frame::<_, Request>(&mut b).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        drop(a);
        assert!(read_frame::<_, Request>(&mut b).await.unwrap().is_none());
    }

    /// A frame begun and left unfinished is given up on, not waited on for ever; an idle
    /// channel between frames is waited on.
    #[tokio::test]
    async fn a_frame_begun_and_left_is_given_up_on() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[0, 0]).await.unwrap();
        let err = read_frame_within::<_, Request>(&mut b, std::time::Duration::from_millis(50))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        let (mut a, mut b) = tokio::io::duplex(4096);
        let waiting = tokio::spawn(async move {
            read_frame_within::<_, Request>(&mut b, std::time::Duration::from_millis(50)).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let sent = Request {
            v: VERSION,
            id: 1,
            call: Call::Cancel { id: 9 },
        };
        write_frame(&mut a, &sent).await.unwrap();
        assert_eq!(waiting.await.unwrap().unwrap().unwrap(), sent);
    }

    /// The shape on the wire, which an older or newer side reads: tagged by `type`.
    #[test]
    fn the_wire_shape_is_tagged() {
        let r = Response {
            v: 1,
            id: 2,
            answer: Answer::Failed {
                error: ToolError::new("paused", "Paused.", "Resume it in Skykeep."),
            },
        };
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            serde_json::json!({
                "v": 1, "id": 2,
                "answer": { "type": "failed", "error": {
                    "code": "paused", "message": "Paused.", "nextStep": "Resume it in Skykeep."
                } }
            })
        );
    }
}
