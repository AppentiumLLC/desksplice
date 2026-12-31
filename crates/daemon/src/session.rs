use crate::config::AppConfig;
use desksplice_media::{
    H264StreamEncoder, capture_monitor_rgba, capture_thumbnail_jpeg, capture_window_rgba,
    codec::downscale_rgba_if_needed, encode_rgba_jpeg, list_monitors, list_windows,
};
use desksplice_net::{IncomingStream, InputChannel, PeerSession};
use desksplice_platform::{
    CaptureEvent, CaptureHandle, ClipboardContent, ClipboardService, SystemInputInjector,
    start_input_capture, virtual_desktop_bounds,
};
use desksplice_protocol::{
    ControlMessage, DisplayRect, InputEvent, OsKind, PeerInfo, ScreenEdge, ShareInfo, StorageEvent,
};
use desksplice_storage::{StorageHost, StorageMesh};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tracing::{info, warn};

const EDGE_INSET: i32 = 8;

#[derive(Debug, Clone)]
pub enum HostSessionEvent {
    PeerIdentified {
        name: String,
        os: OsKind,
        storage_only: bool,
    },
    StreamingChanged(bool),
}

struct ReleaseGrabOnDrop(Option<CaptureHandle>);

impl Drop for ReleaseGrabOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = &self.0 {
            handle.set_grabbed(false);
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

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
    let storage_host = StorageHost::new(AppConfig::load().shares);
    run_session_inner(
        session,
        local_info,
        ScreenEdge::Left,
        false,
        None,
        Some(storage_host),
        None,
    )
    .await
}

pub async fn run_host_session_with_events(
    session: PeerSession,
    local_info: PeerInfo,
    events_tx: mpsc::UnboundedSender<HostSessionEvent>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let storage_host = StorageHost::new(AppConfig::load().shares);
    run_session_inner(
        session,
        local_info,
        ScreenEdge::Left,
        false,
        Some(events_tx),
        Some(storage_host),
        None,
    )
    .await
}

pub async fn run_host_session_with_storage(
    session: PeerSession,
    local_info: PeerInfo,
    events_tx: mpsc::UnboundedSender<HostSessionEvent>,
    storage_host: StorageHost,
    storage_mesh: StorageMesh,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    run_session_inner(
        session,
        local_info,
        ScreenEdge::Left,
        false,
        Some(events_tx),
        Some(storage_host),
        Some(storage_mesh),
    )
    .await
}

pub async fn run_host_session_with_storage_host(
    session: PeerSession,
    local_info: PeerInfo,
    events_tx: mpsc::UnboundedSender<HostSessionEvent>,
    storage_host: StorageHost,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    run_session_inner(
        session,
        local_info,
        ScreenEdge::Left,
        false,
        Some(events_tx),
        Some(storage_host),
        None,
    )
    .await
}

pub async fn run_peer_session(
    session: PeerSession,
    local_info: PeerInfo,
    peer_edge: ScreenEdge,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let storage_host = StorageHost::new(AppConfig::load().shares);
    run_session_inner(
        session,
        local_info,
        peer_edge,
        true,
        None,
        Some(storage_host),
        None,
    )
    .await
}

async fn run_session_inner(
    session: PeerSession,
    local_info: PeerInfo,
    peer_edge: ScreenEdge,
    enable_local_capture: bool,
    events_tx: Option<mpsc::UnboundedSender<HostSessionEvent>>,
    storage_host: Option<StorageHost>,
    storage_mesh: Option<StorageMesh>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (mut control, input) = session.split();
    control.send(&ControlMessage::Hello(local_info)).await?;

    let local_display = virtual_desktop_bounds();
    let clipboard = ClipboardService::global();
    let mut clip_rx: Option<broadcast::Receiver<ClipboardContent>> = if enable_local_capture {
        Some(clipboard.subscribe())
    } else {
        None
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
    let _release_guard = ReleaseGrabOnDrop(capture_handle.clone());

    let mut controlling_remote = false;
    let remote_cursor: Arc<Mutex<Option<(i32, i32, ScreenEdge)>>> = Arc::new(Mutex::new(None));
    let allow_elevated = Arc::new(AtomicBool::new(false));
    let mut stream_task: Option<tokio::task::JoinHandle<()>> = None;
    let (leave_tx, mut leave_rx) = mpsc::unbounded_channel::<()>();
    let (out_ctrl_tx, mut out_ctrl_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let thumb_in_flight = Arc::new(AtomicBool::new(false));

    // Dedicated input injection task so clipboard polling and control messages never add keyboard/mouse lag.
    let input_recv_ch = input.clone();
    let input_remote_cursor = remote_cursor.clone();
    let input_allow_elevated = allow_elevated.clone();
    let input_task = tokio::spawn(async move {
        let mut injector: Option<SystemInputInjector> = None;
        while let Ok(ev) = input_recv_ch.recv().await {
            if injector.is_none() {
                match SystemInputInjector::new() {
                    Ok(inj) => injector = Some(inj),
                    Err(err) => {
                        warn!("input injector unavailable ({err}); remote control input will be ignored");
                    }
                }
            }
            if let Some(inj) = injector.as_mut() {
                inj.set_allow_elevated(input_allow_elevated.load(Ordering::SeqCst));
                if let Err(err) = inj.inject(ev.clone()) {
                    warn!("input injection failed: {err}");
                }
            }
            if let InputEvent::MouseMove { dx, dy } = ev {
                let bounds = virtual_desktop_bounds();
                let mut guard = input_remote_cursor.lock().unwrap();
                if let Some((cx, cy, return_edge)) = *guard {
                    let max_x = bounds.x + bounds.width as i32 - 1;
                    let max_y = bounds.y + bounds.height as i32 - 1;
                    let nx = (cx + dx).clamp(bounds.x, max_x);
                    let ny = (cy + dy).clamp(bounds.y, max_y);
                    if check_edge_cross(bounds, return_edge, nx, ny, dx, dy).is_some() {
                        *guard = None;
                        let _ = leave_tx.send(());
                        info!("handed control back across {return_edge:?}");
                    } else {
                        *guard = Some((nx, ny, return_edge));
                    }
                }
            }
        }
    });

    let remote_peer_name: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let pending_shares: Arc<Mutex<Option<Vec<ShareInfo>>>> = Arc::new(Mutex::new(None));
    let storage_session_id: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
    let mut storage_probe_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut host_events_rx: Option<broadcast::Receiver<StorageEvent>> =
        storage_host.as_ref().map(|h| h.subscribe());
    let storage_host_task = storage_host
        .as_ref()
        .map(|host| host.serve_peer(input.clone()));

    let file_input = input.clone();
    let mesh_for_events = storage_mesh.clone();
    let peer_name_for_events = remote_peer_name.clone();
    let pending_for_events = pending_shares.clone();
    let file_task = tokio::spawn(async move {
        let dest = AppConfig::downloads_dir();
        let mut _active_events_guard: Option<AbortOnDrop> = None;
        while let Ok(stream) = file_input.accept_stream().await {
            match stream {
                IncomingStream::File(mut rx) => match rx.save_to_dir(&dest).await {
                    Ok((meta, path)) => {
                        info!(
                            "received file '{}' ({} bytes) -> {}",
                            meta.name,
                            meta.size,
                            path.display()
                        );
                    }
                    Err(err) => warn!("file receive failed: {err}"),
                },
                IncomingStream::StorageEvents(mut ev_rx) => {
                    let mesh_opt = mesh_for_events.clone();
                    let name_arc = peer_name_for_events.clone();
                    let pending_arc = pending_for_events.clone();
                    _active_events_guard = Some(AbortOnDrop(tokio::spawn(async move {
                        while let Ok(ev) = ev_rx.recv_event().await {
                            if let (Some(mesh), Some(peer_name)) =
                                (&mesh_opt, name_arc.lock().unwrap().clone())
                            {
                                mesh.apply_event(&peer_name, ev);
                            } else if let StorageEvent::SharesUpdated(shares) = ev {
                                *pending_arc.lock().unwrap() = Some(shares);
                            }
                        }
                    })));
                }
                IncomingStream::Video(_) => {}
            }
        }
    });

    let result: Result<(), Box<dyn std::error::Error + Send + Sync>> = loop {
        tokio::select! {
            ev = async {
                match host_events_rx.as_mut() {
                    Some(rx) => Some(rx.recv().await),
                    None => std::future::pending().await,
                }
            } => {
                match ev {
                    Some(Ok(StorageEvent::SharesUpdated(shares))) => {
                        if let Err(err) = control.send(&ControlMessage::ShareList(shares)).await {
                            break Err(Box::new(err));
                        }
                    }
                    Some(Err(broadcast::error::RecvError::Lagged(_))) => {
                        if let Some(host) = &storage_host {
                            let shares = host.list_shares_info();
                            if let Err(err) = control.send(&ControlMessage::ShareList(shares)).await {
                                break Err(Box::new(err));
                            }
                        }
                    }
                    _ => {}
                }
            }
            Some(out_msg) = out_ctrl_rx.recv() => {
                if let Err(err) = control.send(&out_msg).await {
                    break Err(Box::new(err));
                }
            }
            Some(()) = leave_rx.recv() => {
                if let Err(err) = control.send(&ControlMessage::LeaveScreen).await {
                    break Err(Box::new(err));
                }
            }
            ev = async {
                match clip_rx.as_mut() {
                    Some(rx) => Some(rx.recv().await),
                    None => std::future::pending().await,
                }
            } => {
                match ev {
                    Some(Ok(ClipboardContent::Text(text))) => {
                        if let Err(err) = control.send(&ControlMessage::ClipboardText(text)).await {
                            break Err(Box::new(err));
                        }
                    }
                    Some(Ok(ClipboardContent::ImagePng { width, height, png })) => {
                        if let Err(err) = control
                            .send(&ControlMessage::ClipboardImage { width, height, png })
                            .await
                        {
                            break Err(Box::new(err));
                        }
                    }
                    Some(Err(broadcast::error::RecvError::Lagged(_)))
                    | Some(Err(broadcast::error::RecvError::Closed))
                    | None => {}
                }
            }
            Some(cap) = capture_rx.recv() => {
                match cap {
                    CaptureEvent::CursorMoved { x, y, dx, dy } if !controlling_remote => {
                        let bounds = virtual_desktop_bounds();
                        if let Some(pos) = check_edge_cross(bounds, peer_edge, x, y, dx, dy)
                            && let Some(handle) = &capture_handle
                        {
                            handle.set_grabbed(true);
                            controlling_remote = true;
                            info!("entered remote screen via {peer_edge:?} (pos={pos:.2})");
                            if let Err(err) = control.send(&ControlMessage::EnterScreen {
                                edge: peer_edge.opposite(),
                                normalized_pos: pos,
                            }).await {
                                break Err(Box::new(err));
                            }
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
                        if let Err(err) = control.send(&ControlMessage::LeaveScreen).await {
                            break Err(Box::new(err));
                        }
                    }
                    _ => {}
                }
            }
            msg = control.recv() => {
                let msg = match msg {
                    Ok(m) => m,
                    Err(err) => break Err(Box::new(err)),
                };
                match msg {
                    ControlMessage::Hello(peer) => {
                        let storage_only = peer.displays.is_empty();
                        if !storage_only && clip_rx.is_none() {
                            clip_rx = Some(clipboard.subscribe());
                        }
                        info!(
                            "connected to {} ({:?}, storage_only={storage_only}, displays={:?})",
                            peer.name, peer.os, peer.displays
                        );
                        *remote_peer_name.lock().unwrap() = Some(peer.name.clone());
                        if let Some(mesh) = &storage_mesh {
                            let initial = pending_shares.lock().unwrap().take();
                            let probe_mesh = mesh.clone();
                            let probe_name = peer.name.clone();
                            let probe_input = input.clone();
                            let sid_slot = storage_session_id.clone();
                            if let Some(prev) = storage_probe_task.take() {
                                prev.abort();
                            }
                            storage_probe_task = Some(tokio::spawn(async move {
                                if let Ok(sid) = probe_mesh
                                    .probe_and_attach_peer(probe_name.clone(), probe_input, initial)
                                    .await
                                {
                                    let mut guard = sid_slot.lock().unwrap();
                                    if guard.is_some() {
                                        probe_mesh.detach_peer_session(&probe_name, sid);
                                    } else {
                                        *guard = Some(sid);
                                    }
                                }
                            }));
                            let _ = control.send(&ControlMessage::ListShares).await;
                        }
                        if let Some(host) = &storage_host {
                            let _ = control
                                .send(&ControlMessage::ShareList(host.list_shares_info()))
                                .await;
                        }
                        if let Some(tx) = &events_tx {
                            let _ = tx.send(HostSessionEvent::PeerIdentified {
                                name: peer.name,
                                os: peer.os,
                                storage_only,
                            });
                        }
                    }
                    ControlMessage::EnterScreen { edge, normalized_pos } => {
                        let bounds = virtual_desktop_bounds();
                        let (x, y) = entry_point(bounds, edge, normalized_pos);
                        if let Ok(mut inj) = SystemInputInjector::new() {
                            inj.set_allow_elevated(allow_elevated.load(Ordering::SeqCst));
                            let _ = inj.inject(InputEvent::MouseMoveAbs { x, y });
                        }
                        *remote_cursor.lock().unwrap() = Some((x, y, edge));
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
                        let cb = clipboard.clone();
                        tokio::spawn(async move {
                            if let Err(err) = cb.set_text(text).await {
                                warn!("clipboard write failed: {err}");
                            }
                        });
                    }
                    ControlMessage::ClipboardImage { png, .. } => {
                        let cb = clipboard.clone();
                        tokio::spawn(async move {
                            if let Err(err) = cb.set_image_png(png).await {
                                warn!("clipboard image write failed: {err}");
                            }
                        });
                    }
                    ControlMessage::ListMonitors => {
                        let monitors = tokio::task::spawn_blocking(list_monitors)
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .unwrap_or_default();
                        if let Err(err) = control.send(&ControlMessage::MonitorList(monitors)).await {
                            break Err(Box::new(err));
                        }
                    }
                    ControlMessage::ListWindows => {
                        let windows = tokio::task::spawn_blocking(list_windows)
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .unwrap_or_default();
                        if let Err(err) = control.send(&ControlMessage::WindowList(windows)).await {
                            break Err(Box::new(err));
                        }
                    }
                    ControlMessage::RequestScreenStream { monitor_index, fps, quality } => {
                        if let Some(prev) = stream_task.take() {
                            prev.abort();
                        }
                        if let Some(tx) = &events_tx {
                            let _ = tx.send(HostSessionEvent::StreamingChanged(true));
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
                        if let Some(tx) = &events_tx {
                            let _ = tx.send(HostSessionEvent::StreamingChanged(true));
                        }
                        stream_task = Some(spawn_video_stream(
                            input.clone(),
                            StreamTarget::Window(window_id),
                            fps,
                            quality,
                        ));
                    }
                    ControlMessage::RequestThumbnail { max_width } => {
                        if !thumb_in_flight.swap(true, Ordering::SeqCst) {
                            let width_cap = max_width.clamp(120, 640);
                            let flag = thumb_in_flight.clone();
                            let tx = out_ctrl_tx.clone();
                            tokio::spawn(async move {
                                let res = tokio::task::spawn_blocking(move || {
                                    capture_thumbnail_jpeg(width_cap, 55)
                                })
                                .await;
                                flag.store(false, Ordering::SeqCst);
                                if let Ok(Ok((width, height, jpeg))) = res {
                                    let _ = tx.send(ControlMessage::Thumbnail { width, height, jpeg });
                                }
                            });
                        }
                    }
                    ControlMessage::Thumbnail { .. } => {}
                    ControlMessage::StopStream => {
                        if let Some(prev) = stream_task.take() {
                            prev.abort();
                        }
                        if let Some(tx) = &events_tx {
                            let _ = tx.send(HostSessionEvent::StreamingChanged(false));
                        }
                    }
                    ControlMessage::SetElevatedControl(allow) => {
                        allow_elevated.store(allow, Ordering::SeqCst);
                        info!(
                            "remote elevated/UAC control {}",
                            if allow { "enabled" } else { "disabled" }
                        );
                    }
                    ControlMessage::ListShares => {
                        let shares = storage_host
                            .as_ref()
                            .map(|h| h.list_shares_info())
                            .unwrap_or_default();
                        if let Err(err) = control.send(&ControlMessage::ShareList(shares)).await {
                            break Err(Box::new(err));
                        }
                    }
                    ControlMessage::ShareList(shares) => {
                        if let Some(mesh) = &storage_mesh {
                            if let Some(peer_name) = remote_peer_name.lock().unwrap().clone() {
                                let existing_sid = *storage_session_id.lock().unwrap();
                                if let Some(sid) = existing_sid {
                                    mesh.update_peer_shares_for_session(&peer_name, sid, shares);
                                } else {
                                    // Peer explicitly announced ShareList over control channel;
                                    // attach it so shares appear immediately and cancel redundant probe.
                                    if let Some(prev) = storage_probe_task.take() {
                                        prev.abort();
                                    }
                                    let sid = mesh.attach_peer(peer_name, input.clone(), shares);
                                    *storage_session_id.lock().unwrap() = Some(sid);
                                }
                            } else {
                                *pending_shares.lock().unwrap() = Some(shares);
                            }
                        }
                    }
                    ControlMessage::MonitorList(_) | ControlMessage::WindowList(_) => {}
                    ControlMessage::Ping(seq) => {
                        if let Err(err) = control.send(&ControlMessage::Pong(seq)).await {
                            break Err(Box::new(err));
                        }
                    }
                    ControlMessage::Pong(_) => {}
                }
            }
        }
    };

    if let Some(task) = stream_task.take() {
        task.abort();
    }
    if let Some(task) = storage_probe_task.take() {
        task.abort();
    }
    if let Some(task) = storage_host_task {
        task.abort();
    }
    if let (Some(mesh), Some(peer_name), Some(sid)) = (
        &storage_mesh,
        remote_peer_name.lock().unwrap().clone(),
        *storage_session_id.lock().unwrap(),
    ) {
        if result.is_err() {
            mesh.mark_session_disconnected(&peer_name, sid);
        } else {
            mesh.detach_peer_session(&peer_name, sid);
        }
    }
    input_task.abort();
    file_task.abort();
    input.close("session_ended");
    result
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
        let (frame_tx, mut frame_rx) = mpsc::channel::<desksplice_media::EncodedFrame>(2);

        // Run capture + software H.264 encode on a dedicated OS thread so Tokio async input I/O never stalls.
        std::thread::Builder::new()
            .name("desksplice-video-enc".into())
            .spawn(move || {
                let mut encoder: Option<H264StreamEncoder> = None;
                let mut h264_disabled = false;
                let mut last_hash: Option<u64> = None;
                let mut capture_err_count: u32 = 0;
                info!("started video stream (target={target:?}, fps={fps}, quality={quality})");

                loop {
                    let loop_start = std::time::Instant::now();
                    if frame_tx.is_closed() {
                        break;
                    }
                    let raw = match target {
                        StreamTarget::Window(id) => capture_window_rgba(id),
                        StreamTarget::Monitor(idx) => capture_monitor_rgba(idx),
                    };
                    let frame = match raw {
                        Ok(f) => {
                            capture_err_count = 0;
                            f
                        }
                        Err(err) => {
                            capture_err_count = capture_err_count.saturating_add(1);
                            if capture_err_count == 1 || capture_err_count.is_multiple_of(30) {
                                warn!("screen capture failed ({target:?}): {err}");
                            }
                            std::thread::sleep(period);
                            continue;
                        }
                    };

                    let mut hasher = DefaultHasher::new();
                    frame.rgba.hash(&mut hasher);
                    let hash = hasher.finish();
                    if last_hash == Some(hash) {
                        if let Some(rem) = period.checked_sub(loop_start.elapsed()) {
                            std::thread::sleep(rem);
                        }
                        continue;
                    }

                    let encoded = if !h264_disabled {
                        let encode_result = match encoder.as_mut() {
                            Some(e) => {
                                e.encode_rgba(frame.width, frame.height, &frame.rgba, fps, quality)
                            }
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

                    if let Some(encoded) = encoded {
                        if frame_tx.blocking_send(encoded).is_err() {
                            break;
                        }
                        last_hash = Some(hash);
                    }

                    if let Some(rem) = period.checked_sub(loop_start.elapsed()) {
                        std::thread::sleep(rem);
                    }
                }
            })
            .ok();

        while let Some(encoded) = frame_rx.recv().await {
            if let Err(err) = sender.send_frame(&encoded.header, &encoded.payload).await {
                warn!("video stream stopped: {err}");
                break;
            }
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
