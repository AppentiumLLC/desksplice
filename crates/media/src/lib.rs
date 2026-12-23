pub mod capture;
pub mod viewer;

pub use capture::{
    DecodedFrame, EncodedFrame, MediaError, capture_primary_screen, capture_window, decode_frame,
    list_windows,
};
pub use viewer::{ViewerConfig, run_viewer};
