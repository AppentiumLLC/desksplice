pub mod capture;
pub mod codec;
pub mod viewer;

pub use capture::{
    DecodedFrame, EncodedFrame, MediaError, capture_monitor_rgba, capture_primary_screen,
    capture_primary_screen_rgba, capture_thumbnail_jpeg, capture_window, capture_window_rgba,
    decode_frame, encode_rgba_jpeg, list_monitors, list_windows,
};
pub use codec::{H264StreamEncoder, StreamDecoder};
pub use viewer::{ViewerConfig, run_viewer};
