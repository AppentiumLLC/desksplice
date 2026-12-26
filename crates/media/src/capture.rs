use image::codecs::jpeg::JpegEncoder;
use image::{ColorType, DynamicImage, RgbaImage, imageops::FilterType};
use desksplice_protocol::{DisplayRect, MonitorInfo, VideoCodec, VideoFrameHeader, WindowInfo};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;
use xcap::{Monitor, Window};

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("capture error: {0}")]
    Capture(#[from] xcap::XCapError),
    #[error("image codec error: {0}")]
    Image(#[from] image::ImageError),
    #[error("no primary monitor found")]
    NoMonitor,
    #[error("window {0} not found")]
    WindowNotFound(u32),
    #[error("viewer error: {0}")]
    Viewer(String),
    #[error("codec error: {0}")]
    Codec(String),
}

pub struct EncodedFrame {
    pub header: VideoFrameHeader,
    pub payload: Vec<u8>,
}

#[derive(Clone)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn list_monitors() -> Result<Vec<MonitorInfo>, MediaError> {
    let mut out = Vec::new();
    for (idx, m) in Monitor::all()?.into_iter().enumerate() {
        out.push(MonitorInfo {
            index: idx as u32,
            name: m.name().unwrap_or_else(|_| format!("Monitor {}", idx + 1)),
            is_primary: m.is_primary().unwrap_or(false),
            rect: DisplayRect {
                x: m.x().unwrap_or(0),
                y: m.y().unwrap_or(0),
                width: m.width().unwrap_or(0),
                height: m.height().unwrap_or(0),
            },
        });
    }
    Ok(out)
}

pub fn list_windows() -> Result<Vec<WindowInfo>, MediaError> {
    let mut out = Vec::new();
    for win in Window::all()? {
        if win.is_minimized().unwrap_or(true) {
            continue;
        }
        let width = win.width().unwrap_or(0);
        let height = win.height().unwrap_or(0);
        if width < 64 || height < 64 {
            continue;
        }
        let title = win.title().unwrap_or_default();
        let app = win.app_name().unwrap_or_default();
        if title.is_empty() && app.is_empty() {
            continue;
        }
        out.push(WindowInfo {
            id: win.id().unwrap_or(0),
            title,
            app,
            rect: DisplayRect {
                x: win.x().unwrap_or(0),
                y: win.y().unwrap_or(0),
                width,
                height,
            },
        });
    }
    Ok(out)
}

pub fn capture_primary_screen(quality: u8) -> Result<EncodedFrame, MediaError> {
    let monitors = Monitor::all()?;
    let monitor = monitors
        .iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .or_else(|| monitors.first())
        .ok_or(MediaError::NoMonitor)?;
    let rgba = monitor.capture_image()?;
    encode_rgba_jpeg(rgba.width(), rgba.height(), rgba.as_raw(), quality)
}

pub fn capture_window(window_id: u32, quality: u8) -> Result<EncodedFrame, MediaError> {
    let windows = Window::all()?;
    let win = windows
        .into_iter()
        .find(|w| w.id().ok() == Some(window_id))
        .ok_or(MediaError::WindowNotFound(window_id))?;
    let rgba = win.capture_image()?;
    encode_rgba_jpeg(rgba.width(), rgba.height(), rgba.as_raw(), quality)
}

pub fn encode_rgba_jpeg(
    width: u32,
    height: u32,
    rgba: &[u8],
    quality: u8,
) -> Result<EncodedFrame, MediaError> {
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    for px in rgba.as_chunks::<4>().0 {
        rgb.extend_from_slice(&px[..3]);
    }
    let mut payload = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut payload, quality.clamp(10, 95));
    encoder.encode(&rgb, width, height, ColorType::Rgb8.into())?;

    let header = VideoFrameHeader {
        width,
        height,
        codec: VideoCodec::Jpeg,
        timestamp_ms: now_ms(),
        payload_len: payload.len() as u32,
    };
    Ok(EncodedFrame { header, payload })
}

pub fn capture_monitor_rgba(monitor_index: Option<u32>) -> Result<DecodedFrame, MediaError> {
    let monitors = Monitor::all()?;
    let monitor = monitor_index
        .and_then(|idx| monitors.get(idx as usize))
        .or_else(|| monitors.iter().find(|m| m.is_primary().unwrap_or(false)))
        .or_else(|| monitors.first())
        .ok_or(MediaError::NoMonitor)?;
    let rgba = monitor.capture_image()?;
    Ok(DecodedFrame {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    })
}

pub fn capture_primary_screen_rgba() -> Result<DecodedFrame, MediaError> {
    capture_monitor_rgba(None)
}

pub fn capture_thumbnail_jpeg(max_width: u32, quality: u8) -> Result<(u32, u32, Vec<u8>), MediaError> {
    let frame = capture_monitor_rgba(None)?;
    let img = RgbaImage::from_raw(frame.width, frame.height, frame.rgba)
        .ok_or_else(|| MediaError::Codec("invalid RGBA buffer dimensions".into()))?;
    let max_w = max_width.max(1);
    let (width, height, rgba) = if img.width() > max_w {
        let ratio = max_w as f32 / img.width() as f32;
        let target_h = ((img.height() as f32 * ratio).round() as u32).max(1);
        let resized = DynamicImage::ImageRgba8(img)
            .resize_exact(max_w, target_h, FilterType::Triangle)
            .to_rgba8();
        (resized.width(), resized.height(), resized.into_raw())
    } else {
        (img.width(), img.height(), img.into_raw())
    };
    let encoded = encode_rgba_jpeg(width, height, &rgba, quality)?;
    Ok((width, height, encoded.payload))
}

pub fn capture_window_rgba(window_id: u32) -> Result<DecodedFrame, MediaError> {
    let windows = Window::all()?;
    let win = windows
        .into_iter()
        .find(|w| w.id().ok() == Some(window_id))
        .ok_or(MediaError::WindowNotFound(window_id))?;
    let rgba = win.capture_image()?;
    Ok(DecodedFrame {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    })
}

pub fn decode_frame(codec: VideoCodec, payload: &[u8]) -> Result<DecodedFrame, MediaError> {
    match codec {
        VideoCodec::Jpeg => {
            let img: DynamicImage = image::load_from_memory_with_format(payload, image::ImageFormat::Jpeg)?;
            let rgba = img.to_rgba8();
            Ok(DecodedFrame {
                width: rgba.width(),
                height: rgba.height(),
                rgba: rgba.into_raw(),
            })
        }
        VideoCodec::H264 => Err(MediaError::Codec("use StreamDecoder for H.264".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_jpeg_frame() {
        let rgba = [120u8, 180, 220, 255].repeat(16 * 16);
        let encoded = encode_rgba_jpeg(16, 16, &rgba, 80).unwrap();
        assert_eq!(encoded.header.width, 16);
        assert_eq!(encoded.header.height, 16);
        let decoded = decode_frame(encoded.header.codec, &encoded.payload).unwrap();
        assert_eq!(decoded.width, 16);
        assert_eq!(decoded.height, 16);
        assert_eq!(decoded.rgba.len(), 16 * 16 * 4);
    }
}
