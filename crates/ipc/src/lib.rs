//! Length-prefixed `postcard` framing over `interprocess` local sockets (Unix domain sockets on
//! macOS/Linux, named pipes on Windows) connecting `truongchat-daemon` and the Tauri UI shell.

use thiserror::Error;
use truongchat_protocol::{IpcWireMessage, MAX_IPC_FRAME_BYTES};

/// Default per-user IPC endpoint name (scoped to the current user in Lane B).
pub const DEFAULT_IPC_SOCKET_NAME: &str = "truongchat-daemon.sock";

/// Errors produced while encoding, decoding, or transporting local IPC frames.
#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC frame length {len} exceeds maximum {max} bytes")]
    FrameTooLarge { len: usize, max: usize },
    #[error("postcard serialization error: {0}")]
    Codec(#[from] postcard::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Encodes an [`IpcWireMessage`] with a 4-byte little-endian length prefix.
pub fn encode_frame(msg: &IpcWireMessage) -> Result<Vec<u8>, IpcError> {
    let payload = postcard::to_allocvec(msg)?;
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge {
            len: payload.len(),
            max: MAX_IPC_FRAME_BYTES,
        });
    }
    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    framed.extend_from_slice(&payload);
    Ok(framed)
}

/// Decodes an [`IpcWireMessage`] from a raw `postcard` payload slice.
pub fn decode_payload(payload: &[u8]) -> Result<IpcWireMessage, IpcError> {
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge {
            len: payload.len(),
            max: MAX_IPC_FRAME_BYTES,
        });
    }
    Ok(postcard::from_bytes(payload)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use truongchat_protocol::{DaemonRequest, IpcRequestFrame};

    #[test]
    fn length_prefixed_frame_round_trips() {
        let msg = IpcWireMessage::Request(IpcRequestFrame {
            request_id: 42,
            request: DaemonRequest::Ping,
        });
        let framed = encode_frame(&msg).unwrap();
        let len = u32::from_le_bytes(framed[0..4].try_into().unwrap()) as usize;
        assert_eq!(len, framed.len() - 4);
        assert_eq!(decode_payload(&framed[4..]).unwrap(), msg);
    }
}
