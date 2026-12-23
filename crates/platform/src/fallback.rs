use crate::{CaptureEvent, CaptureHandle, PlatformError};
use onedesktop_protocol::DisplayRect;
use tokio::sync::mpsc;

pub fn primary_display() -> DisplayRect {
    DisplayRect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    }
}

pub fn start_input_capture() -> Result<(CaptureHandle, mpsc::UnboundedReceiver<CaptureEvent>), PlatformError> {
    Err(PlatformError::Capture(
        "input capture not yet implemented on this OS".into(),
    ))
}
