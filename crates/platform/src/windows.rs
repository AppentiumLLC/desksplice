use crate::{CaptureEvent, CaptureHandle, PlatformError};
use desksplice_protocol::{DisplayRect, InputEvent, KeyCode, MouseButton};
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::mpsc;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, HANDLE, LPARAM, LRESULT, WPARAM};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DF_ALLOWOTHERACCOUNTHOOK, OpenInputDesktop,
    SetThreadDesktop,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;

struct HookState {
    grabbed: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<CaptureEvent>,
    last_x: AtomicI32,
    last_y: AtomicI32,
}

static HOOK_STATE: OnceLock<HookState> = OnceLock::new();

pub fn is_running_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

pub fn relaunch_as_admin() -> Result<(), PlatformError> {
    let exe = std::env::current_exe().map_err(|e| PlatformError::Capture(e.to_string()))?;
    let exe_w: Vec<u16> = exe.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let op_w: Vec<u16> = "runas".encode_utf16().chain(std::iter::once(0)).collect();
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR::from_raw(op_w.as_ptr()),
            PCWSTR::from_raw(exe_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize <= 32 {
        return Err(PlatformError::Capture(format!(
            "ShellExecuteW(runas) failed with code {}",
            result.0 as isize
        )));
    }
    Ok(())
}

pub fn sync_input_desktop() {
    unsafe {
        if let Ok(desk) =
            OpenInputDesktop(DF_ALLOWOTHERACCOUNTHOOK, false, DESKTOP_ACCESS_FLAGS(0x01FF))
        {
            let _ = SetThreadDesktop(desk);
            let _ = CloseDesktop(desk);
        }
    }
}

pub fn is_non_default_desktop() -> bool {
    unsafe {
        match OpenInputDesktop(DF_ALLOWOTHERACCOUNTHOOK, false, DESKTOP_ACCESS_FLAGS(0x01FF)) {
            Ok(desk) => {
                let _ = CloseDesktop(desk);
                false
            }
            Err(err) => err.code() == E_ACCESSDENIED,
        }
    }
}

pub fn primary_display() -> DisplayRect {
    let width = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1) as u32;
    let height = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(1) as u32;
    DisplayRect {
        x: 0,
        y: 0,
        width,
        height,
    }
}

pub fn virtual_desktop_bounds() -> DisplayRect {
    let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    if width <= 0 || height <= 0 {
        return primary_display();
    }
    DisplayRect {
        x,
        y,
        width: width as u32,
        height: height as u32,
    }
}

pub fn warp_cursor(x: i32, y: i32) {
    let _ = unsafe { SetCursorPos(x, y) };
}

pub fn apply_grab_state(_grabbed: bool) {}

pub fn clipboard_change_count() -> Option<u64> {
    let seq = unsafe { GetClipboardSequenceNumber() };
    if seq == 0 {
        None
    } else {
        Some(u64::from(seq))
    }
}

pub fn start_input_capture() -> Result<(CaptureHandle, mpsc::UnboundedReceiver<CaptureEvent>), PlatformError> {
    let (tx, rx) = mpsc::unbounded_channel();
    let grabbed = Arc::new(AtomicBool::new(false));
    let handle = CaptureHandle::new(grabbed.clone());

    if HOOK_STATE
        .set(HookState {
            grabbed,
            tx,
            last_x: AtomicI32::new(0),
            last_y: AtomicI32::new(0),
        })
        .is_err()
    {
        return Err(PlatformError::Capture(
            "input capture already active".into(),
        ));
    }

    std::thread::Builder::new()
        .name("desksplice-windows-hook".into())
        .spawn(move || unsafe {
            let _mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0);
            let _kbd = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), None, 0);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .map_err(|e| PlatformError::Capture(e.to_string()))?;

    Ok((handle, rx))
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    let Some(state) = HOOK_STATE.get() else {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    };

    let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
    if info.flags & LLMHF_INJECTED != 0 {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let is_grabbed = state.grabbed.load(Ordering::SeqCst);
    let msg = wparam.0 as u32;

    if msg == WM_MOUSEMOVE {
        if is_grabbed {
            // Returning LRESULT(1) pins the OS cursor, so deltas stay relative to the last ungrabbed point.
            let dx = info.pt.x - state.last_x.load(Ordering::SeqCst);
            let dy = info.pt.y - state.last_y.load(Ordering::SeqCst);
            if dx != 0 || dy != 0 {
                let _ = state.tx.send(CaptureEvent::Input(InputEvent::MouseMove { dx, dy }));
            }
            return LRESULT(1);
        }
        let prev_x = state.last_x.swap(info.pt.x, Ordering::SeqCst);
        let prev_y = state.last_y.swap(info.pt.y, Ordering::SeqCst);
        let dx = info.pt.x - prev_x;
        let dy = info.pt.y - prev_y;
        let _ = state.tx.send(CaptureEvent::CursorMoved {
            x: info.pt.x,
            y: info.pt.y,
            dx,
            dy,
        });
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    if !is_grabbed {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let event = match msg {
        WM_LBUTTONDOWN => Some(InputEvent::MouseButton { button: MouseButton::Left, pressed: true }),
        WM_LBUTTONUP => Some(InputEvent::MouseButton { button: MouseButton::Left, pressed: false }),
        WM_RBUTTONDOWN => Some(InputEvent::MouseButton { button: MouseButton::Right, pressed: true }),
        WM_RBUTTONUP => Some(InputEvent::MouseButton { button: MouseButton::Right, pressed: false }),
        WM_MBUTTONDOWN => Some(InputEvent::MouseButton { button: MouseButton::Middle, pressed: true }),
        WM_MBUTTONUP => Some(InputEvent::MouseButton { button: MouseButton::Middle, pressed: false }),
        WM_MOUSEWHEEL => {
            let delta = ((info.mouseData >> 16) as i16) as i32 / 120;
            Some(InputEvent::MouseScroll { dx: 0, dy: delta })
        }
        _ => None,
    };

    if let Some(ev) = event {
        let _ = state.tx.send(CaptureEvent::Input(ev));
    }
    LRESULT(1)
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    let Some(state) = HOOK_STATE.get() else {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    };
    if !state.grabbed.load(Ordering::SeqCst) {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    if info.flags.0 & LLKHF_INJECTED.0 != 0 {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let msg = wparam.0 as u32;
    let pressed = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    if let Some(key) = vk_to_protocol(info.vkCode as u16) {
        if pressed && key == KeyCode::Escape {
            let ctrl = unsafe { GetAsyncKeyState(VK_CONTROL.0 as i32) } < 0;
            let alt = unsafe { GetAsyncKeyState(VK_MENU.0 as i32) } < 0;
            if ctrl && alt {
                state.grabbed.store(false, Ordering::SeqCst);
                let _ = state.tx.send(CaptureEvent::EmergencyRelease);
                return LRESULT(1);
            }
        }
        let _ = state.tx.send(CaptureEvent::Input(InputEvent::Key { code: key, pressed }));
    }
    LRESULT(1)
}

fn vk_to_protocol(vk: u16) -> Option<KeyCode> {
    Some(match VIRTUAL_KEY(vk) {
        VK_RETURN => KeyCode::Enter,
        VK_TAB => KeyCode::Tab,
        VK_SPACE => KeyCode::Space,
        VK_BACK => KeyCode::Backspace,
        VK_DELETE => KeyCode::Delete,
        VK_ESCAPE => KeyCode::Escape,
        VK_LEFT => KeyCode::Left,
        VK_RIGHT => KeyCode::Right,
        VK_UP => KeyCode::Up,
        VK_DOWN => KeyCode::Down,
        VK_HOME => KeyCode::Home,
        VK_END => KeyCode::End,
        VK_PRIOR => KeyCode::PageUp,
        VK_NEXT => KeyCode::PageDown,
        VK_SHIFT | VK_LSHIFT | VK_RSHIFT => KeyCode::Shift,
        VK_CONTROL | VK_LCONTROL | VK_RCONTROL => KeyCode::Control,
        VK_MENU | VK_LMENU | VK_RMENU => KeyCode::Alt,
        VK_LWIN | VK_RWIN => KeyCode::Meta,
        VK_CAPITAL => KeyCode::CapsLock,
        VK_F1 => KeyCode::F(1),
        VK_F2 => KeyCode::F(2),
        VK_F3 => KeyCode::F(3),
        VK_F4 => KeyCode::F(4),
        VK_F5 => KeyCode::F(5),
        VK_F6 => KeyCode::F(6),
        VK_F7 => KeyCode::F(7),
        VK_F8 => KeyCode::F(8),
        VK_F9 => KeyCode::F(9),
        VK_F10 => KeyCode::F(10),
        VK_F11 => KeyCode::F(11),
        VK_F12 => KeyCode::F(12),
        VK_OEM_1 => KeyCode::Char(';'),
        VK_OEM_PLUS => KeyCode::Char('='),
        VK_OEM_COMMA => KeyCode::Char(','),
        VK_OEM_MINUS => KeyCode::Char('-'),
        VK_OEM_PERIOD => KeyCode::Char('.'),
        VK_OEM_2 => KeyCode::Char('/'),
        VK_OEM_3 => KeyCode::Char('`'),
        VK_OEM_4 => KeyCode::Char('['),
        VK_OEM_5 => KeyCode::Char('\\'),
        VK_OEM_6 => KeyCode::Char(']'),
        VK_OEM_7 => KeyCode::Char('\''),
        _ => {
            if (b'A'..=b'Z').contains(&(vk as u8)) {
                KeyCode::Char((vk as u8).to_ascii_lowercase() as char)
            } else if (b'0'..=b'9').contains(&(vk as u8)) {
                KeyCode::Char(vk as u8 as char)
            } else {
                return None;
            }
        }
    })
}
