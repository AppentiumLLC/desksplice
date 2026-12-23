use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;

pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("encode failed: {0}")]
    Encode(#[from] postcard::Error),
    #[error("frame size {0} exceeds limit {MAX_FRAME_BYTES}")]
    FrameTooLarge(usize),
    #[error("frame truncated")]
    Truncated,
}

pub fn encode_datagram<T: Serialize>(value: &T) -> Result<Vec<u8>, ProtocolError> {
    Ok(postcard::to_allocvec(value)?)
}

pub fn decode_datagram<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ProtocolError> {
    Ok(postcard::from_bytes(bytes)?)
}

pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, ProtocolError> {
    let payload = postcard::to_allocvec(value)?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(payload.len()));
    }
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn decode_frame<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ProtocolError> {
    if bytes.len() < 4 {
        return Err(ProtocolError::Truncated);
    }
    let len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(len));
    }
    if bytes.len() < 4 + len {
        return Err(ProtocolError::Truncated);
    }
    Ok(postcard::from_bytes(&bytes[4..4 + len])?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::{ControlMessage, DeviceId, InputEvent, MouseButton, OsKind, PeerInfo};

    #[test]
    fn roundtrip_control_frame() {
        let msg = ControlMessage::Hello(PeerInfo {
            id: DeviceId::random(),
            name: "macbook".into(),
            os: OsKind::MacOs,
            displays: vec![],
        });
        let encoded = encode_frame(&msg).unwrap();
        let decoded: ControlMessage = decode_frame(&encoded).unwrap();
        assert_eq!(msg, decoded);
    }

    #[test]
    fn roundtrip_input_datagram() {
        let event = InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        };
        let encoded = encode_datagram(&event).unwrap();
        let decoded: InputEvent = decode_datagram(&encoded).unwrap();
        assert_eq!(event, decoded);
    }
}
