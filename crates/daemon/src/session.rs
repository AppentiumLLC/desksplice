use crate::config::AppConfig;
use desksplice_media::{
    H264StreamEncoder, capture_monitor_rgba, capture_thumbnail_jpeg, capture_window_rgba,
    codec::downscale_rgba_if_needed, encode_rgba_jpeg, list_monitors, list_windows,
};
use desksplice_net::{IncomingStream, InputChannel, PeerSession};
use desksplice_platform::{
    CaptureEvent, CaptureHandle, SystemClipboard, SystemInputInjector, primary_display,
    start_input_capture,
};
use desksplice_protocol::{ControlMessage, DisplayRect, InputEvent, PeerInfo, ScreenEdge};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{info, warn};

const EDGE_INSET: i32 = 8;
const CLIPBOARD_POLL_MS: u64 = 300;

pub fn check_edge_cross(
    display: DisplayRect,
    edge: ScreenEdge,
    x: i32,
    y: i32,
    dx: i32,
    dy: i32,
) -> Option<f32> {
    let right = display.x + display.width as i32 - 1;
    let bottom = display.y + display.height as i32 - 1;
    match edge {
        ScreenEdge::Right if x >= right - 1 && dx > 0 => {
            Some(((y - display.y) as f32 / display.height as f32).clamp(0.0, 1.0))
        }
        ScreenEdge::Left if x <= display.x + 1 && dx < 0 => {
            Some(((y - display.y) as f32 / display.height as f32).clamp(0.0, 1.0))
        }
        ScreenEdge::Bottom if y >= bottom - 1 && dy > 0 => {
            Some(((x - display.x) as f32 / display.width as f32).clamp(0.0, 1.0))
        }
        ScreenEdge::Top if y <= display.y + 1 && dy < 0 => {
            Some(((x - display.x) as f32 / display.width as f32).clamp(0.0, 1.0))
        }
        _ => None,
    }
}

pub fn entry_point(display: DisplayRect, edge: ScreenEdge, normalized_pos: f32) -> (i32, i32) {
    let pos = normalized_pos.clamp(0.0, 1.0);
    let max_x = display.x + display.width as i32 - 1;
    let max_y = display.y + display.height as i32 - 1;
    match edge {
        ScreenEdge::Left => (
            (display.x + EDGE_INSET).min(max_x),
            display.y + (pos * display.height as f32) as i32,
        ),
        ScreenEdge::Right => (
            (max_x - EDGE_INSET).max(display.x),
            display.y + (pos * display.height as f32) as i32,
        ),
        ScreenEdge::Top => (
            display.x + (pos * display.width as f32) as i32,
            (display.y + EDGE_INSET).min(max_y),
        ),
        ScreenEdge::Bottom => (
            display.x + (pos * display.width as f32) as i32,
            (max_y - EDGE_INSET).max(display.y),
        ),
    }
}

pub async fn run_host_session(
    session: PeerSession,
    local_info: PeerInfo,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    run_session_inner(session, local_info, ScreenEdge::Left, false).await
}

pub async fn run_peer_session(
    session: PeerSession,
    local_info: PeerInfo,
    peer_edge: ScreenEdge,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    run_session_inner(session, local_info, peer_edge, true).await
}

async fn run_session_inner(
    session: PeerSession,
    local_info: PeerInfo,
    peer_edge: ScreenEdge,
    enable_local_capture: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (mut control, input) = session.split();
    control.send(&ControlMessage::Hello(local_info)).await?;

    let local_display = primary_display();
    let mut clipboard = SystemClipboard::new().ok();
    let mut last_clipboard = clipboard
        .as_mut()
        .and_then(|cb| cb.get_text().ok())
        .unwrap_or_default();
    let mut last_image_hash: Option<u64> = None;
    let mut injector = match SystemInputInjector::new() {
        Ok(inj) => Some(inj),
        Err(err) => {
            warn!("input injector unavailable ({err}); remote control input will be ignored");
            None
        }
    };

    let (capture_handle, mut capture_rx): (Option<CaptureHandle>, mpsc::UnboundedReceiver<CaptureEvent>) =
        if enable_local_capture {
            match start_input_capture() {
                Ok((handle, rx)) => (Some(handle), rx),
                Err(err) => {
                    warn!("input capture unavailable ({err}); running in receive-only mode");
                    let (_tx, rx) = mpsc::unbounded_channel();
                    (None, rx)
                }
            }
        } else {
            let (_tx, rx) = mpsc::unbounded_channel();
            (None, rx)
        };

    let mut controlling_remote = false;
    let mut remote_cursor: Option<(i32, i32, ScreenEdge)> = None;
    let mut stream_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut clip_tick = tokio::time::interval(Duration::from_millis(CLIPBOARD_POLL_MS));

    let file_input = input.clone();
    let _file_task = tokio::spawn(async move {
        let dest = AppConfig::downloads_dir();
        while let Ok(stream) = file_input.accept_stream().await {
            if let IncomingStream::File(mut rx) = stream {
                match rx.save_to_dir(&dest).await {
                    Ok((meta, path)) => {
                        info!("received file '{}' ({} bytes) -> {}", meta.name, meta.size, path.display());
                    }
                    Err(err) => warn!("file receive failed: {err}"),
                }
            }
        }
    });

    loop {
        tokio::select! {
            _ = clip_tick.tick() => {
                if let Some(cb) = clipboard.as_mut() {
                    if let Ok(text) = cb.get_text()
                        && text != last_clipboard
                    {
                        last_clipboard = text.clone();
                        control.send(&ControlMessage::ClipboardText(text)).await?;
                    } else if let Ok((width, height, png)) = cb.get_image_png()
                        && png.len() < 3_500_000
                    {
                        let hash = hash_bytes(&png);
                        if last_image_hash != Some(hash) {
                            last_image_hash = Some(hash);
                            control
                                .send(&ControlMessage::ClipboardImage { width, height, png })
                                .await?;
                        }
                    }
                }
            }
            Some(cap) = capture_rx.recv() => {
                match cap {
                    CaptureEvent::CursorMoved { x, y, dx, dy } if !controlling_remote => {
                        if let Some(pos) = check_edge_cross(local_display, peer_edge, x, y, dx, dy)
                            && let Some(handle) = &capture_handle
                        {
                            handle.set_grabbed(true);
                            controlling_remote = true;
                            info!("entered remote screen via {peer_edge:?} (pos={pos:.2})");
                            control.send(&ControlMessage::EnterScreen {
                                edge: peer_edge.opposite(),
                                normalized_pos: pos,
                            }).await?;
                        }
                    }
                    CaptureEvent::Input(ev) if controlling_remote => {
                        if let Err(err) = input.send(&ev) {
                            warn!("failed to send input datagram: {err}");
                        }
                    }
                    CaptureEvent::EmergencyRelease => {
                        controlling_remote = false;
                        info!("emergency release triggered");
                        control.send(&ControlMessage::LeaveScreen).await?;
                    }
                    _ => {}
                }
            }
            msg = control.recv() => {
                match msg? {
                    ControlMessage::Hello(peer) => {
                        info!(
                            "connected to {} ({:?}, displays={:?})",
                            peer.name, peer.os, peer.displays
                        );
                    }
                    ControlMessage::EnterScreen { edge, normalized_pos } => {
                        let (x, y) = entry_point(local_display, edge, normalized_pos);
                        if let Some(inj) = injector.as_mut() {
                            let _ = inj.inject(InputEvent::MouseMoveAbs { x, y });
                        }
                        remote_cursor = Some((x, y, edge));
                        info!("remote cursor entered at ({x}, {y}) from {edge:?}");
                    }
                    ControlMessage::LeaveScreen => {
                        if let Some(handle) = &capture_handle {
                            handle.set_grabbed(false);
                            let (x, y) = entry_point(local_display, peer_edge, 0.5);
                            handle.warp_cursor(x, y);
                        }
                        controlling_remote = false;
                        info!("control returned to local screen");
                    }
                    ControlMessage::ClipboardText(text) => {
                        last_clipboard = text.clone();
                        if let Some(cb) = clipboard.as_mut()
                            && let Err(err) = cb.set_text(&text)
                        {
                            warn!("clipboard write failed: {err}");
                        }
                    }
                    ControlMessage::ClipboardImage { png, .. } => {
                        last_image_hash = Some(hash_bytes(&png));
                        if let Some(cb) = clipboard.as_mut()
                            && let Err(err) = cb.set_image_png(&png)
                        {
                            warn!("clipboard image write failed: {err}");
                        }
                    }
                    ControlMessage::ListMonitors => {
                        let monitors = tokio::task::spawn_blocking(list_monitors)
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .unwrap_or_default();
                        control.send(&ControlMessage::MonitorList(monitors)).await?;
                    }
                    ControlMessage::ListWindows => {
                        let windows = tokio::task::spawn_blocking(list_windows)
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .unwrap_or_default();
                        control.send(&ControlMessage::WindowList(windows)).await?;
                    }
                    ControlMessage::RequestScreenStream { monitor_index, fps, quality } => {
                        if let Some(prev) = stream_task.take() {
                            prev.abort();
                        }
                        stream_task = Some(spawn_video_stream(
                            input.clone(),
                            StreamTarget::Monitor(monitor_index),
                            fps,
                            quality,
                        ));
                    }
                    ControlMessage::RequestWindowStream { window_id, fps, quality } => {
                        if let Some(prev) = stream_task.take() {
                            prev.abort();
                        }
                        stream_task = Some(spawn_video_stream(
                            input.clone(),
                            StreamTarget::Window(window_id),
                            fps,
                            quality,
                        ));
                    }
                    ControlMessage::RequestThumbnail { max_width } => {
                        let width_cap = max_width.clamp(120, 640);
                        if let Ok(Ok((width, height, jpeg))) = tokio::task::spawn_blocking(move || {
                            capture_thumbnail_jpeg(width_cap, 55)
                        })
                        .await
                        {
                            control
                                .send(&ControlMessage::Thumbnail { width, height, jpeg })
                                .await?;
                        }
                    }
                    ControlMessage::Thumbnail { .. } => {}
                    ControlMessage::StopStream => {
                        if let Some(prev) = stream_task.take() {
                            prev.abort();
                        }
                    }
                    ControlMessage::MonitorList(_) | ControlMessage::WindowList(_) => {}
                    ControlMessage::Ping(seq) => {
                        control.send(&ControlMessage::Pong(seq)).await?;
                    }
                    ControlMessage::Pong(_) => {}
                }
            }
            ev = input.recv() => {
                let ev = ev?;
                if let Some(inj) = injector.as_mut()
                    && let Err(err) = inj.inject(ev.clone())
                {
                    warn!("input injection failed: {err}");
                }
                if let InputEvent::MouseMove { dx, dy } = ev
                    && let Some((cx, cy, return_edge)) = remote_cursor
                {
                    let max_x = local_display.x + local_display.width as i32 - 1;
                    let max_y = local_display.y + local_display.height as i32 - 1;
                    let nx = (cx + dx).clamp(local_display.x, max_x);
                    let ny = (cy + dy).clamp(local_display.y, max_y);
                    if check_edge_cross(local_display, return_edge, nx, ny, dx, dy).is_some() {
                        remote_cursor = None;
                        control.send(&ControlMessage::LeaveScreen).await?;
                        info!("handed control back across {return_edge:?}");
                    } else {
                        remote_cursor = Some((nx, ny, return_edge));
                    }
                }
            }
        }
    }
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

#[derive(Debug, Clone, Copy)]
enum StreamTarget {
    Monitor(Option<u32>),
    Window(u32),
}

fn spawn_video_stream(
    input: InputChannel,
    target: StreamTarget,
    fps: u8,
    quality: u8,
) -> tokio::task::JoinHandle<()> {
    use std::hash::{DefaultHasher, Hash, Hasher};

    tokio::spawn(async move {
        let mut sender = match input.open_video_sender().await {
            Ok(s) => s,
            Err(err) => {
                warn!("failed to open video stream: {err}");
                return;
            }
        };
        let period = Duration::from_millis((1000 / u64::from(fps.clamp(1, 60))).max(16));
        let mut tick = tokio::time::interval(period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut encoder: Option<H264StreamEncoder> = None;
        let mut h264_disabled = false;
        let mut last_hash: Option<u64> = None;
        let mut capture_err_count: u32 = 0;
        info!("started video stream (target={target:?}, fps={fps}, quality={quality})");

        loop {
            tick.tick().await;
            let raw = tokio::task::spawn_blocking(move || match target {
                StreamTarget::Window(id) => capture_window_rgba(id),
                StreamTarget::Monitor(idx) => capture_monitor_rgba(idx),
            })
            .await;

            let frame = match raw {
                Ok(Ok(f)) => {
                    capture_err_count = 0;
                    f
                }
                Ok(Err(err)) => {
                    capture_err_count = capture_err_count.saturating_add(1);
                    if capture_err_count == 1 || capture_err_count % 30 == 0 {
                        warn!("screen capture failed ({target:?}): {err}");
                    }
                    continue;
                }
                Err(err) => {
                    warn!("screen capture task panicked: {err}");
                    continue;
                }
            };
            let mut hasher = DefaultHasher::new();
            frame.rgba.hash(&mut hasher);
            let hash = hasher.finish();
            if last_hash == Some(hash) {
                continue;
            }

            let encoded = if !h264_disabled {
                let encode_result = match encoder.as_mut() {
                    Some(e) => e.encode_rgba(frame.width, frame.height, &frame.rgba, fps, quality),
                    None => match H264StreamEncoder::new(frame.width, frame.height, fps, quality) {
                        Ok(e) => encoder
                            .insert(e)
                            .encode_rgba(frame.width, frame.height, &frame.rgba, fps, quality),
                        Err(err) => Err(err),
                    },
                };
                match encode_result {
                    Ok(Some(enc)) => Some(enc),
                    Ok(None) => None,
                    Err(err) => {
                        warn!("H.264 encode failed ({err}); falling back to JPEG stream");
                        h264_disabled = true;
                        encoder = None;
                        let (w, h, scaled) =
                            downscale_rgba_if_needed(frame.width, frame.height, &frame.rgba);
                        encode_rgba_jpeg(w, h, &scaled, quality).ok()
                    }
                }
            } else {
                let (w, h, scaled) =
                    downscale_rgba_if_needed(frame.width, frame.height, &frame.rgba);
                match encode_rgba_jpeg(w, h, &scaled, quality) {
                    Ok(enc) => Some(enc),
                    Err(err) => {
                        warn!("JPEG fallback encode failed: {err}");
                        None
                    }
                }
            };

            let Some(encoded) = encoded else {
                continue;
            };

            if let Err(err) = sender.send_frame(&encoded.header, &encoded.payload).await {
                warn!("video stream stopped: {err}");
                break;
            }
            last_hash = Some(hash);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISPLAY: DisplayRect = DisplayRect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };

    #[test]
    fn detects_right_edge_crossing() {
        assert_eq!(check_edge_cross(DISPLAY, ScreenEdge::Right, 1919, 540, 4, 0), Some(0.5));
        assert_eq!(check_edge_cross(DISPLAY, ScreenEdge::Right, 1919, 540, -2, 0), None);
        assert_eq!(check_edge_cross(DISPLAY, ScreenEdge::Right, 1000, 540, 4, 0), None);
    }

    #[test]
    fn computes_inset_entry_point() {
        assert_eq!(entry_point(DISPLAY, ScreenEdge::Left, 0.5), (EDGE_INSET, 540));
        assert_eq!(
            entry_point(DISPLAY, ScreenEdge::Right, 0.25),
            (1919 - EDGE_INSET, 270)
        );
    }
}
