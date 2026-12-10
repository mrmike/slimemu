use serde::de::DeserializeOwned;
use serde::Serialize;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Maximum framed message payload size (64 MiB — large enough for uncompressed screenshots or chunks).
pub const MAX_FRAME_LEN: usize = 64 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum FrameError {
    #[error("frame length {0} exceeds maximum allowed size {MAX_FRAME_LEN}")]
    FrameTooLarge(usize),
    #[error("unexpected EOF while reading frame")]
    UnexpectedEof,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Encode a serializable value as a 4-byte big-endian length-prefixed JSON frame.
pub fn encode_json_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, FrameError> {
    let payload = serde_json::to_vec(value)?;
    if payload.len() > MAX_FRAME_LEN {
        return Err(FrameError::FrameTooLarge(payload.len()));
    }
    let len = payload.len() as u32;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Decode a 4-byte big-endian length-prefixed JSON frame from a complete byte buffer.
pub fn decode_json_frame<T: DeserializeOwned>(buf: &[u8]) -> Result<T, FrameError> {
    if buf.len() < 4 {
        return Err(FrameError::UnexpectedEof);
    }
    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len > MAX_FRAME_LEN {
        return Err(FrameError::FrameTooLarge(len));
    }
    if buf.len() < 4 + len {
        return Err(FrameError::UnexpectedEof);
    }
    Ok(serde_json::from_slice(&buf[4..4 + len])?)
}

/// Write a length-prefixed JSON frame asynchronously.
pub async fn write_json_frame<W, T>(writer: &mut W, value: &T) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let frame = encode_json_frame(value)?;
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

/// Read a length-prefixed JSON frame asynchronously.
pub async fn read_json_frame<R, T>(reader: &mut R) -> Result<T, FrameError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(FrameError::UnexpectedEof);
        }
        Err(e) => return Err(FrameError::Io(e)),
    }
    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_FRAME_LEN {
        return Err(FrameError::FrameTooLarge(len));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            FrameError::UnexpectedEof
        } else {
            FrameError::Io(e)
        }
    })?;
    Ok(serde_json::from_slice(&payload)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentRequest, AgentResponse};

    #[tokio::test]
    async fn roundtrip_async_json_frame() {
        let (mut client, mut server) = tokio::io::duplex(1024);

        let req = AgentRequest::SyncClock {
            host_utc_ns: 1_765_000_000_000_000_000,
        };
        write_json_frame(&mut client, &req).await.unwrap();

        let decoded: AgentRequest = read_json_frame(&mut server).await.unwrap();
        assert_eq!(decoded, req);

        let resp = AgentResponse::Pong {
            boot_completed: true,
            uptime_ms: 4200,
        };
        write_json_frame(&mut server, &resp).await.unwrap();
        let decoded_resp: AgentResponse = read_json_frame(&mut client).await.unwrap();
        assert_eq!(decoded_resp, resp);
    }

    #[test]
    fn rejects_oversized_frame() {
        let bogus_len = (MAX_FRAME_LEN as u32 + 1).to_be_bytes();
        let err = decode_json_frame::<AgentRequest>(&bogus_len).unwrap_err();
        assert!(matches!(err, FrameError::FrameTooLarge(_)));
    }
}
