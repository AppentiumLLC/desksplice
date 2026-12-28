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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use thiserror::Error;
use tokio::sync::mpsc;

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

pub struct SystemClipboard {
    inner: arboard::Clipboard,
}

impl SystemClipboard {
    pub fn new() -> Result<Self, PlatformError> {
        Ok(Self {
            inner: arboard::Clipboard::new()?,
        })
    }

    pub fn get_text(&mut self) -> Result<String, PlatformError> {
        Ok(self.inner.get_text()?)
    }

    pub fn set_text(&mut self, text: &str) -> Result<(), PlatformError> {
        Ok(self.inner.set_text(text.to_string())?)
    }

    pub fn get_image_png(&mut self) -> Result<(u32, u32, Vec<u8>), PlatformError> {
        let img = self.inner.get_image()?;
        let width = img.width as u32;
        let height = img.height as u32;
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(&img.bytes, width, height, ColorType::Rgba8.into())
            .map_err(|e| PlatformError::Capture(e.to_string()))?;
        Ok((width, height, png))
    }

    pub fn set_image_png(&mut self, png: &[u8]) -> Result<(), PlatformError> {
        let decoded = image::load_from_memory_with_format(png, image::ImageFormat::Png)
            .map_err(|e| PlatformError::Capture(e.to_string()))?
            .to_rgba8();
        let data = ImageData {
            width: decoded.width() as usize,
            height: decoded.height() as usize,
            bytes: Cow::Owned(decoded.into_raw()),
        };
        Ok(self.inner.set_image(data)?)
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
}
