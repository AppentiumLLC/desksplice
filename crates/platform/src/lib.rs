#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod fallback;

use arboard::ImageData;
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder};
use desksplice_protocol::{DisplayRect, InputEvent, KeyCode, MouseButton};
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot};

pub const MAX_CLIPBOARD_IMAGE_PNG_BYTES: usize = 3_500_000;
const MAX_CLIPBOARD_RAW_IMAGE_BYTES: usize = 64 * 1024 * 1024;
const CLIPBOARD_POLL_MS: u64 = 300;

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("clipboard error: {0}")]
    Clipboard(#[from] arboard::Error),
    #[error("input init error: {0}")]
    InputInit(#[from] enigo::NewConError),
    #[error("input injection error: {0}")]
    Input(#[from] enigo::InputError),
    #[error("input capture failed (check Accessibility permission on macOS): {0}")]
    Capture(String),
}

#[derive(Debug, Clone)]
pub enum CaptureEvent {
    CursorMoved { x: i32, y: i32, dx: i32, dy: i32 },
    Input(InputEvent),
    EmergencyRelease,
}

#[derive(Clone)]
pub struct CaptureHandle {
    grabbed: Arc<AtomicBool>,
}

impl CaptureHandle {
    pub(crate) fn new(grabbed: Arc<AtomicBool>) -> Self {
        Self { grabbed }
    }

    pub fn is_grabbed(&self) -> bool {
        self.grabbed.load(Ordering::SeqCst)
    }

    pub fn set_grabbed(&self, grabbed: bool) {
        let prev = self.grabbed.swap(grabbed, Ordering::SeqCst);
        if prev != grabbed {
            apply_grab_state(grabbed);
        }
    }

    pub fn warp_cursor(&self, x: i32, y: i32) {
        warp_cursor_os(x, y);
    }
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct PermissionStatus {
    pub accessibility: bool,
    pub screen_recording: bool,
}

pub fn check_permissions() -> PermissionStatus {
    #[cfg(target_os = "macos")]
    {
        macos::check_permissions()
    }
    #[cfg(not(target_os = "macos"))]
    {
        PermissionStatus {
            accessibility: true,
            screen_recording: true,
        }
    }
}

pub fn is_running_elevated() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows::is_running_elevated()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

pub fn relaunch_as_admin() -> Result<(), PlatformError> {
    #[cfg(target_os = "windows")]
    {
        windows::relaunch_as_admin()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(PlatformError::Capture(
            "elevation is only supported on Windows".into(),
        ))
    }
}

pub fn primary_display() -> DisplayRect {
    #[cfg(target_os = "macos")]
    {
        macos::primary_display()
    }
    #[cfg(target_os = "windows")]
    {
        windows::primary_display()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        fallback::primary_display()
    }
}

pub fn virtual_desktop_bounds() -> DisplayRect {
    #[cfg(target_os = "macos")]
    {
        macos::virtual_desktop_bounds()
    }
    #[cfg(target_os = "windows")]
    {
        windows::virtual_desktop_bounds()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        fallback::virtual_desktop_bounds()
    }
}

pub fn unshifted_base_key(c: char) -> Option<char> {
    if c.is_ascii_lowercase()
        || c.is_ascii_digit()
        || matches!(
            c,
            '-' | '=' | '[' | ']' | '\\' | ';' | '\'' | ',' | '.' | '/' | '`'
        )
    {
        return Some(c);
    }
    if c.is_ascii_uppercase() {
        return Some(c.to_ascii_lowercase());
    }
    Some(match c {
        '!' => '1',
        '@' => '2',
        '#' => '3',
        '$' => '4',
        '%' => '5',
        '^' => '6',
        '&' => '7',
        '*' => '8',
        '(' => '9',
        ')' => '0',
        '_' => '-',
        '+' => '=',
        '{' => '[',
        '}' => ']',
        '|' => '\\',
        ':' => ';',
        '"' => '\'',
        '<' => ',',
        '>' => '.',
        '?' => '/',
        '~' => '`',
        _ => return None,
    })
}

pub fn start_input_capture() -> Result<(CaptureHandle, mpsc::UnboundedReceiver<CaptureEvent>), PlatformError> {
    #[cfg(target_os = "macos")]
    {
        macos::start_input_capture()
    }
    #[cfg(target_os = "windows")]
    {
        windows::start_input_capture()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        fallback::start_input_capture()
    }
}

fn apply_grab_state(grabbed: bool) {
    #[cfg(target_os = "macos")]
    macos::apply_grab_state(grabbed);
    #[cfg(target_os = "windows")]
    windows::apply_grab_state(grabbed);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = grabbed;
}

fn warp_cursor_os(x: i32, y: i32) {
    #[cfg(target_os = "macos")]
    macos::warp_cursor(x, y);
    #[cfg(target_os = "windows")]
    windows::warp_cursor(x, y);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = (x, y);
}

fn clipboard_change_count() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        macos::clipboard_change_count()
    }
    #[cfg(target_os = "windows")]
    {
        windows::clipboard_change_count()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        fallback::clipboard_change_count()
    }
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

fn encode_rgba_png(width: usize, height: usize, rgba: &[u8]) -> Result<(u32, u32, Vec<u8>), PlatformError> {
    let w = width as u32;
    let h = height as u32;
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(rgba, w, h, ColorType::Rgba8.into())
        .map_err(|e| PlatformError::Capture(e.to_string()))?;
    Ok((w, h, png))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardContent {
    Text(String),
    ImagePng { width: u32, height: u32, png: Vec<u8> },
}

#[derive(Default, Debug)]
struct ClipboardState {
    last_seq: Option<u64>,
    last_text: Option<String>,
    last_raw_image: Option<(usize, usize, u64)>,
    last_png_hash: Option<u64>,
}

impl ClipboardState {
    fn should_skip_poll(&self, seq: Option<u64>) -> bool {
        seq.is_some() && seq == self.last_seq
    }

    fn record_text(&mut self, text: String, seq: Option<u64>) -> bool {
        self.last_seq = seq;
        if self.last_text.as_deref() == Some(text.as_str()) {
            return false;
        }
        self.last_text = Some(text);
        self.last_raw_image = None;
        self.last_png_hash = None;
        true
    }

    fn record_remote_text(&mut self, text: String, seq: Option<u64>) {
        self.last_seq = seq;
        self.last_text = Some(text);
        self.last_raw_image = None;
        self.last_png_hash = None;
    }

    fn is_same_raw_image(&self, width: usize, height: usize, raw_hash: u64) -> bool {
        self.last_raw_image == Some((width, height, raw_hash))
    }

    fn record_raw_image_seen(&mut self, width: usize, height: usize, raw_hash: u64, seq: Option<u64>) {
        self.last_seq = seq;
        self.last_raw_image = Some((width, height, raw_hash));
        self.last_text = None;
    }

    fn record_image_png(
        &mut self,
        width: usize,
        height: usize,
        raw_hash: u64,
        png_hash: u64,
        seq: Option<u64>,
    ) -> bool {
        self.last_seq = seq;
        self.last_raw_image = Some((width, height, raw_hash));
        self.last_text = None;
        if self.last_png_hash == Some(png_hash) {
            return false;
        }
        self.last_png_hash = Some(png_hash);
        true
    }

    fn record_remote_image(
        &mut self,
        width: usize,
        height: usize,
        raw_hash: u64,
        png_hash: u64,
        seq: Option<u64>,
    ) {
        self.last_seq = seq;
        self.last_raw_image = Some((width, height, raw_hash));
        self.last_png_hash = Some(png_hash);
        self.last_text = None;
    }

    fn note_seq(&mut self, seq: Option<u64>) {
        self.last_seq = seq;
    }
}

enum ClipboardCommand {
    GetText(oneshot::Sender<Result<String, PlatformError>>),
    GetImagePng(oneshot::Sender<Result<(u32, u32, Vec<u8>), PlatformError>>),
    SetText {
        text: String,
        reply: oneshot::Sender<Result<(), PlatformError>>,
    },
    SetImagePng {
        png: Vec<u8>,
        reply: oneshot::Sender<Result<(), PlatformError>>,
    },
}

#[derive(Clone)]
pub struct ClipboardService {
    cmd_tx: Arc<Mutex<std::sync::mpsc::Sender<ClipboardCommand>>>,
    events_tx: broadcast::Sender<ClipboardContent>,
}

static CLIPBOARD_SERVICE: OnceLock<ClipboardService> = OnceLock::new();

fn ensure_clipboard(slot: &mut Option<arboard::Clipboard>) -> Result<&mut arboard::Clipboard, PlatformError> {
    if slot.is_none() {
        *slot = Some(arboard::Clipboard::new()?);
    }
    Ok(slot.as_mut().expect("clipboard just initialized"))
}

fn seed_clipboard_state(cb: &mut arboard::Clipboard, state: &mut ClipboardState) -> bool {
    let seq = clipboard_change_count();
    match cb.get_text() {
        Ok(text) => {
            state.record_remote_text(text, seq);
            true
        }
        Err(arboard::Error::ClipboardOccupied) => false,
        Err(_) => match cb.get_image() {
            Ok(img) => {
                if img.bytes.len() <= MAX_CLIPBOARD_RAW_IMAGE_BYTES {
                    let raw_hash = hash_bytes(&img.bytes);
                    state.record_raw_image_seen(img.width, img.height, raw_hash, seq);
                } else {
                    state.note_seq(seq);
                }
                true
            }
            Err(arboard::Error::ClipboardOccupied) => false,
            Err(_) => {
                state.note_seq(seq);
                true
            }
        },
    }
}

fn poll_clipboard_once(
    cb: &mut arboard::Clipboard,
    state: &mut ClipboardState,
    events_tx: &broadcast::Sender<ClipboardContent>,
) {
    let seq = clipboard_change_count();
    if state.should_skip_poll(seq) {
        return;
    }

    match cb.get_text() {
        Ok(text) => {
            if state.record_text(text.clone(), seq) {
                let _ = events_tx.send(ClipboardContent::Text(text));
            }
        }
        Err(arboard::Error::ClipboardOccupied) => {
            // Do not advance last_seq so the next tick retries once the owning app releases it.
        }
        Err(_) => match cb.get_image() {
            Ok(img) => {
                if img.bytes.len() > MAX_CLIPBOARD_RAW_IMAGE_BYTES {
                    state.note_seq(seq);
                    return;
                }
                let raw_hash = hash_bytes(&img.bytes);
                if state.is_same_raw_image(img.width, img.height, raw_hash) {
                    state.note_seq(seq);
                    return;
                }
                match encode_rgba_png(img.width, img.height, &img.bytes) {
                    Ok((width, height, png)) => {
                        let png_hash = hash_bytes(&png);
                        if png.len() < MAX_CLIPBOARD_IMAGE_PNG_BYTES {
                            if state.record_image_png(img.width, img.height, raw_hash, png_hash, seq)
                            {
                                let _ = events_tx.send(ClipboardContent::ImagePng {
                                    width,
                                    height,
                                    png,
                                });
                            }
                        } else {
                            // Record oversized image once so we never re-encode it on every poll.
                            state.record_raw_image_seen(img.width, img.height, raw_hash, seq);
                        }
                    }
                    Err(_) => {
                        state.record_raw_image_seen(img.width, img.height, raw_hash, seq);
                    }
                }
            }
            Err(arboard::Error::ClipboardOccupied) => {
                // Retry on next tick without advancing last_seq.
            }
            Err(_) => {
                state.note_seq(seq);
            }
        },
    }
}

fn run_clipboard_worker(
    cmd_rx: std::sync::mpsc::Receiver<ClipboardCommand>,
    events_tx: broadcast::Sender<ClipboardContent>,
) {
    let poll_interval = Duration::from_millis(CLIPBOARD_POLL_MS);
    let mut clipboard: Option<arboard::Clipboard> = arboard::Clipboard::new().ok();
    let mut state = ClipboardState::default();
    let mut had_subscribers = false;
    let mut last_poll = Instant::now();

    loop {
        let wait = poll_interval.saturating_sub(last_poll.elapsed());
        match cmd_rx.recv_timeout(wait) {
            Ok(cmd) => match cmd {
                ClipboardCommand::GetText(reply) => {
                    let res = ensure_clipboard(&mut clipboard).and_then(|cb| Ok(cb.get_text()?));
                    let _ = reply.send(res);
                }
                ClipboardCommand::GetImagePng(reply) => {
                    let res = ensure_clipboard(&mut clipboard).and_then(|cb| {
                        let img = cb.get_image()?;
                        encode_rgba_png(img.width, img.height, &img.bytes)
                    });
                    let _ = reply.send(res);
                }
                ClipboardCommand::SetText { text, reply } => {
                    let res = ensure_clipboard(&mut clipboard).and_then(|cb| {
                        cb.set_text(text.clone())?;
                        state.record_remote_text(text, clipboard_change_count());
                        Ok(())
                    });
                    let _ = reply.send(res);
                }
                ClipboardCommand::SetImagePng { png, reply } => {
                    let res = (|| {
                        let decoded =
                            image::load_from_memory_with_format(&png, image::ImageFormat::Png)
                                .map_err(|e| PlatformError::Capture(e.to_string()))?
                                .to_rgba8();
                        let width = decoded.width() as usize;
                        let height = decoded.height() as usize;
                        let raw = decoded.into_raw();
                        let raw_hash = hash_bytes(&raw);
                        let png_hash = hash_bytes(&png);
                        let cb = ensure_clipboard(&mut clipboard)?;
                        let data = ImageData {
                            width,
                            height,
                            bytes: Cow::Owned(raw),
                        };
                        cb.set_image(data)?;
                        state.record_remote_image(
                            width,
                            height,
                            raw_hash,
                            png_hash,
                            clipboard_change_count(),
                        );
                        Ok(())
                    })();
                    let _ = reply.send(res);
                }
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if last_poll.elapsed() >= poll_interval {
            last_poll = Instant::now();
            if events_tx.receiver_count() == 0 {
                had_subscribers = false;
                continue;
            }
            let Ok(cb) = ensure_clipboard(&mut clipboard) else {
                continue;
            };
            if !had_subscribers {
                if seed_clipboard_state(cb, &mut state) {
                    had_subscribers = true;
                }
            } else {
                poll_clipboard_once(cb, &mut state, &events_tx);
            }
        }
    }
}

impl ClipboardService {
    pub fn global() -> Self {
        CLIPBOARD_SERVICE
            .get_or_init(|| {
                let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
                let (events_tx, _) = broadcast::channel(16);
                let tx_for_worker = events_tx.clone();
                std::thread::Builder::new()
                    .name("desksplice-clipboard".into())
                    .spawn(move || run_clipboard_worker(cmd_rx, tx_for_worker))
                    .expect("failed to spawn clipboard worker thread");
                Self {
                    cmd_tx: Arc::new(Mutex::new(cmd_tx)),
                    events_tx,
                }
            })
            .clone()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ClipboardContent> {
        self.events_tx.subscribe()
    }

    fn send_cmd(&self, cmd: ClipboardCommand) -> Result<(), PlatformError> {
        self.cmd_tx
            .lock()
            .map_err(|_| PlatformError::Capture("clipboard command lock poisoned".into()))?
            .send(cmd)
            .map_err(|_| PlatformError::Capture("clipboard worker stopped".into()))
    }

    pub async fn set_text(&self, text: String) -> Result<(), PlatformError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(ClipboardCommand::SetText { text, reply: tx })?;
        rx.await
            .map_err(|_| PlatformError::Capture("clipboard worker dropped reply".into()))?
    }

    pub async fn set_image_png(&self, png: Vec<u8>) -> Result<(), PlatformError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(ClipboardCommand::SetImagePng { png, reply: tx })?;
        rx.await
            .map_err(|_| PlatformError::Capture("clipboard worker dropped reply".into()))?
    }
}

pub struct SystemClipboard {
    service: ClipboardService,
}

impl SystemClipboard {
    pub fn new() -> Result<Self, PlatformError> {
        Ok(Self {
            service: ClipboardService::global(),
        })
    }

    pub fn get_text(&mut self) -> Result<String, PlatformError> {
        let (tx, rx) = oneshot::channel();
        self.service.send_cmd(ClipboardCommand::GetText(tx))?;
        rx.blocking_recv()
            .map_err(|_| PlatformError::Capture("clipboard worker dropped reply".into()))?
    }

    pub fn set_text(&mut self, text: &str) -> Result<(), PlatformError> {
        let (tx, rx) = oneshot::channel();
        self.service.send_cmd(ClipboardCommand::SetText {
            text: text.to_string(),
            reply: tx,
        })?;
        rx.blocking_recv()
            .map_err(|_| PlatformError::Capture("clipboard worker dropped reply".into()))?
    }

    pub fn get_image_png(&mut self) -> Result<(u32, u32, Vec<u8>), PlatformError> {
        let (tx, rx) = oneshot::channel();
        self.service.send_cmd(ClipboardCommand::GetImagePng(tx))?;
        rx.blocking_recv()
            .map_err(|_| PlatformError::Capture("clipboard worker dropped reply".into()))?
    }

    pub fn set_image_png(&mut self, png: &[u8]) -> Result<(), PlatformError> {
        let (tx, rx) = oneshot::channel();
        self.service.send_cmd(ClipboardCommand::SetImagePng {
            png: png.to_vec(),
            reply: tx,
        })?;
        rx.blocking_recv()
            .map_err(|_| PlatformError::Capture("clipboard worker dropped reply".into()))?
    }
}

pub struct SystemInputInjector {
    enigo: Enigo,
    #[cfg(target_os = "windows")]
    allow_elevated: bool,
}

impl SystemInputInjector {
    pub fn new() -> Result<Self, PlatformError> {
        Ok(Self {
            enigo: Enigo::new(&Settings::default())?,
            #[cfg(target_os = "windows")]
            allow_elevated: false,
        })
    }

    pub fn set_allow_elevated(&mut self, allow: bool) {
        #[cfg(target_os = "windows")]
        {
            self.allow_elevated = allow;
        }
        #[cfg(not(target_os = "windows"))]
        let _ = allow;
    }

    pub fn inject(&mut self, event: InputEvent) -> Result<(), PlatformError> {
        #[cfg(target_os = "windows")]
        {
            if self.allow_elevated {
                windows::sync_input_desktop();
            } else if windows::is_non_default_desktop() {
                return Ok(());
            }
        }
        match event {
            InputEvent::MouseMove { dx, dy } => {
                self.enigo.move_mouse(dx, dy, Coordinate::Rel)?;
            }
            InputEvent::MouseMoveAbs { x, y } => {
                self.enigo.move_mouse(x, y, Coordinate::Abs)?;
            }
            InputEvent::MouseButton { button, pressed } => {
                let btn = match button {
                    MouseButton::Left => Button::Left,
                    MouseButton::Right => Button::Right,
                    MouseButton::Middle => Button::Middle,
                };
                let dir = if pressed {
                    Direction::Press
                } else {
                    Direction::Release
                };
                self.enigo.button(btn, dir)?;
            }
            InputEvent::MouseScroll { dx, dy } => {
                if dx != 0 {
                    self.enigo.scroll(dx, Axis::Horizontal)?;
                }
                if dy != 0 {
                    self.enigo.scroll(dy, Axis::Vertical)?;
                }
            }
            InputEvent::Key { code, pressed } => {
                let dir = if pressed {
                    Direction::Press
                } else {
                    Direction::Release
                };
                if let KeyCode::Char(c) = code {
                    // Send the unshifted physical key so enigo uses real VK/CGKeyCode while OS Shift applies natively.
                    if let Some(base) = unshifted_base_key(c) {
                        self.enigo.key(Key::Unicode(base), dir)?;
                    } else if pressed {
                        let mut buf = [0u8; 4];
                        self.enigo.text(c.encode_utf8(&mut buf))?;
                    }
                    return Ok(());
                }
                if let Some(key) = map_keycode(code) {
                    self.enigo.key(key, dir)?;
                }
            }
        }
        Ok(())
    }
}

fn map_keycode(code: KeyCode) -> Option<Key> {
    Some(match code {
        KeyCode::Char(c) => Key::Unicode(c),
        KeyCode::Enter => Key::Return,
        KeyCode::Tab => Key::Tab,
        KeyCode::Space => Key::Space,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Delete => Key::Delete,
        KeyCode::Escape => Key::Escape,
        KeyCode::Left => Key::LeftArrow,
        KeyCode::Right => Key::RightArrow,
        KeyCode::Up => Key::UpArrow,
        KeyCode::Down => Key::DownArrow,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Shift => Key::Shift,
        KeyCode::Control => Key::Control,
        KeyCode::Alt => Key::Alt,
        KeyCode::Meta => Key::Meta,
        KeyCode::CapsLock => Key::CapsLock,
        KeyCode::F(1) => Key::F1,
        KeyCode::F(2) => Key::F2,
        KeyCode::F(3) => Key::F3,
        KeyCode::F(4) => Key::F4,
        KeyCode::F(5) => Key::F5,
        KeyCode::F(6) => Key::F6,
        KeyCode::F(7) => Key::F7,
        KeyCode::F(8) => Key::F8,
        KeyCode::F(9) => Key::F9,
        KeyCode::F(10) => Key::F10,
        KeyCode::F(11) => Key::F11,
        KeyCode::F(12) => Key::F12,
        KeyCode::F(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_shifted_ascii_to_unshifted_physical_base_key() {
        assert_eq!(unshifted_base_key('A'), Some('a'));
        assert_eq!(unshifted_base_key('a'), Some('a'));
        assert_eq!(unshifted_base_key('!'), Some('1'));
        assert_eq!(unshifted_base_key('@'), Some('2'));
        assert_eq!(unshifted_base_key('_'), Some('-'));
        assert_eq!(unshifted_base_key('?'), Some('/'));
        assert_eq!(unshifted_base_key('é'), None);
    }

    #[test]
    fn clipboard_state_skips_unchanged_sequence_number() {
        let mut state = ClipboardState::default();
        assert!(!state.should_skip_poll(Some(10)));
        state.note_seq(Some(10));
        assert!(state.should_skip_poll(Some(10)));
        assert!(!state.should_skip_poll(Some(11)));
        assert!(!state.should_skip_poll(None));
    }

    #[test]
    fn clipboard_state_deduplicates_and_suppresses_remote_text_echo() {
        let mut state = ClipboardState::default();
        assert!(state.record_text("hello".into(), Some(1)));
        assert!(!state.record_text("hello".into(), Some(2)));
        assert!(state.record_text("world".into(), Some(3)));

        state.record_remote_text("from-mac".into(), Some(4));
        assert!(!state.record_text("from-mac".into(), Some(5)));
        assert!(state.record_text("local-again".into(), Some(6)));
    }

    #[test]
    fn clipboard_state_deduplicates_raw_image_and_suppresses_remote_echo() {
        let mut state = ClipboardState::default();
        assert!(!state.is_same_raw_image(100, 100, 42));
        assert!(state.record_image_png(100, 100, 42, 999, Some(1)));
        assert!(state.is_same_raw_image(100, 100, 42));
        assert!(!state.record_image_png(100, 100, 42, 999, Some(2)));

        // Switching to text clears cached image identity.
        assert!(state.record_text("caption".into(), Some(3)));
        assert!(!state.is_same_raw_image(100, 100, 42));

        // Remote image suppresses echoing the same content back.
        state.record_remote_image(200, 150, 77, 888, Some(4));
        assert!(state.is_same_raw_image(200, 150, 77));
        assert!(!state.record_image_png(200, 150, 77, 888, Some(5)));
    }

    #[test]
    fn clipboard_state_records_oversized_image_once() {
        let mut state = ClipboardState::default();
        state.record_raw_image_seen(4096, 2160, 12345, Some(7));
        assert!(state.is_same_raw_image(4096, 2160, 12345));
        assert!(state.should_skip_poll(Some(7)));
    }

    #[test]
    fn concurrent_clipboard_reads_serialize_safely() {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    let mut cb = SystemClipboard::new().expect("clipboard singleton init");
                    for _ in 0..40 {
                        let _ = cb.get_text();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("clipboard reader thread should not panic");
        }
    }
}
