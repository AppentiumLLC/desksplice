use crate::{CaptureEvent, CaptureHandle, PermissionStatus, PlatformError};
use desksplice_protocol::{DisplayRect, InputEvent, KeyCode, MouseButton};
use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

type CGEventTapProxy = *mut c_void;
type CGEventRef = *mut c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type CFStringRef = *const c_void;

type CGEventTapCallBack = extern "C" fn(
    proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef;

const K_CG_SESSION_EVENT_TAP: u32 = 1;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;

const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const K_CG_EVENT_KEY_DOWN: u32 = 10;
const K_CG_EVENT_KEY_UP: u32 = 11;
const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
const K_CG_EVENT_SCROLL_WHEEL: u32 = 22;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;
const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
const K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_1: u32 = 11;
const K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_2: u32 = 12;
const K_CG_EVENT_SOURCE_UNIX_PROCESS_ID: u32 = 41;

const FLAG_CAPS_LOCK: u64 = 1 << 16;
const FLAG_SHIFT: u64 = 1 << 17;
const FLAG_CONTROL: u64 = 1 << 18;
const FLAG_ALT: u64 = 1 << 19;
const FLAG_META: u64 = 1 << 20;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGGetActiveDisplayList(max_displays: u32, active_displays: *mut u32, display_count: *mut u32) -> i32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGWarpMouseCursorPosition(point: CGPoint) -> i32;
    fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;
    fn CGDisplayHideCursor(display: u32) -> i32;
    fn CGDisplayShowCursor(display: u32) -> i32;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventGetFlags(event: CGEventRef) -> u64;
    fn CGPreflightScreenCaptureAccess() -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: CFStringRef;
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: CFMachPortRef,
        order: isize,
    ) -> CFRunLoopSourceRef;
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRun();
}

struct TapContext {
    grabbed: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<CaptureEvent>,
    tap_port: CFMachPortRef,
    last_flags: u64,
}

pub fn check_permissions() -> PermissionStatus {
    PermissionStatus {
        accessibility: unsafe { AXIsProcessTrusted() },
        screen_recording: unsafe { CGPreflightScreenCaptureAccess() },
    }
}

pub fn primary_display() -> DisplayRect {
    let rect = unsafe { CGDisplayBounds(CGMainDisplayID()) };
    DisplayRect {
        x: rect.origin.x as i32,
        y: rect.origin.y as i32,
        width: rect.size.width.max(1.0) as u32,
        height: rect.size.height.max(1.0) as u32,
    }
}

pub fn virtual_desktop_bounds() -> DisplayRect {
    let mut ids = [0u32; 16];
    let mut count: u32 = 0;
    let status = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if status != 0 || count == 0 {
        return primary_display();
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &id in &ids[..(count as usize).min(ids.len())] {
        let r = unsafe { CGDisplayBounds(id) };
        min_x = min_x.min(r.origin.x);
        min_y = min_y.min(r.origin.y);
        max_x = max_x.max(r.origin.x + r.size.width);
        max_y = max_y.max(r.origin.y + r.size.height);
    }
    if !min_x.is_finite() || !max_x.is_finite() {
        return primary_display();
    }
    DisplayRect {
        x: min_x.floor() as i32,
        y: min_y.floor() as i32,
        width: (max_x - min_x).max(1.0).ceil() as u32,
        height: (max_y - min_y).max(1.0).ceil() as u32,
    }
}

pub fn warp_cursor(x: i32, y: i32) {
    unsafe {
        let _ = CGWarpMouseCursorPosition(CGPoint {
            x: x as f64,
            y: y as f64,
        });
    }
}

pub fn apply_grab_state(grabbed: bool) {
    unsafe {
        // Decouple physical mouse movement from the local cursor so deltas keep flowing while hidden.
        let _ = CGAssociateMouseAndMouseCursorPosition(!grabbed);
        let display = CGMainDisplayID();
        if grabbed {
            let _ = CGDisplayHideCursor(display);
        } else {
            let _ = CGDisplayShowCursor(display);
        }
    }
}

pub fn start_input_capture() -> Result<(CaptureHandle, mpsc::UnboundedReceiver<CaptureEvent>), PlatformError> {
    let (tx, rx) = mpsc::unbounded_channel();
    let grabbed = Arc::new(AtomicBool::new(false));
    let handle = CaptureHandle::new(grabbed.clone());
    let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<(), String>>();

    std::thread::Builder::new()
        .name("desksplice-macos-tap".into())
        .spawn(move || {
            let mask: u64 = (1 << K_CG_EVENT_LEFT_MOUSE_DOWN)
                | (1 << K_CG_EVENT_LEFT_MOUSE_UP)
                | (1 << K_CG_EVENT_RIGHT_MOUSE_DOWN)
                | (1 << K_CG_EVENT_RIGHT_MOUSE_UP)
                | (1 << K_CG_EVENT_MOUSE_MOVED)
                | (1 << K_CG_EVENT_LEFT_MOUSE_DRAGGED)
                | (1 << K_CG_EVENT_RIGHT_MOUSE_DRAGGED)
                | (1 << K_CG_EVENT_KEY_DOWN)
                | (1 << K_CG_EVENT_KEY_UP)
                | (1 << K_CG_EVENT_FLAGS_CHANGED)
                | (1 << K_CG_EVENT_SCROLL_WHEEL)
                | (1 << K_CG_EVENT_OTHER_MOUSE_DOWN)
                | (1 << K_CG_EVENT_OTHER_MOUSE_UP)
                | (1 << K_CG_EVENT_OTHER_MOUSE_DRAGGED);

            let ctx = Box::into_raw(Box::new(TapContext {
                grabbed,
                tx,
                tap_port: ptr::null_mut(),
                last_flags: 0,
            }));

            let tap = unsafe {
                CGEventTapCreate(
                    K_CG_SESSION_EVENT_TAP,
                    K_CG_HEAD_INSERT_EVENT_TAP,
                    K_CG_EVENT_TAP_OPTION_DEFAULT,
                    mask,
                    event_tap_callback,
                    ctx.cast(),
                )
            };

            if tap.is_null() {
                unsafe { drop(Box::from_raw(ctx)) };
                let _ = init_tx.send(Err("CGEventTapCreate returned null".into()));
                return;
            }

            unsafe {
                (*ctx).tap_port = tap;
                let source = CFMachPortCreateRunLoopSource(ptr::null(), tap, 0);
                CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopCommonModes);
                CGEventTapEnable(tap, true);
            }

            let _ = init_tx.send(Ok(()));
            unsafe { CFRunLoopRun() };
        })
        .map_err(|e| PlatformError::Capture(e.to_string()))?;

    match init_rx.recv() {
        Ok(Ok(())) => Ok((handle, rx)),
        Ok(Err(msg)) => Err(PlatformError::Capture(msg)),
        Err(e) => Err(PlatformError::Capture(e.to_string())),
    }
}

extern "C" fn event_tap_callback(
    _proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    let ctx = unsafe { &mut *(user_info as *mut TapContext) };

    if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
        || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
    {
        unsafe { CGEventTapEnable(ctx.tap_port, true) };
        return event;
    }

    // Never intercept or swallow synthetic events injected by DeskSplice itself (e.g. remote viewer input).
    let src_pid = unsafe { CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_UNIX_PROCESS_ID) };
    if src_pid == std::process::id() as i64 {
        return event;
    }

    let is_grabbed = ctx.grabbed.load(Ordering::SeqCst);

    if !is_grabbed {
        if matches!(
            event_type,
            K_CG_EVENT_MOUSE_MOVED
                | K_CG_EVENT_LEFT_MOUSE_DRAGGED
                | K_CG_EVENT_RIGHT_MOUSE_DRAGGED
                | K_CG_EVENT_OTHER_MOUSE_DRAGGED
        ) {
            let loc = unsafe { CGEventGetLocation(event) };
            let dx = unsafe { CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_X) } as i32;
            let dy = unsafe { CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_Y) } as i32;
            let _ = ctx.tx.send(CaptureEvent::CursorMoved {
                x: loc.x as i32,
                y: loc.y as i32,
                dx,
                dy,
            });
        }
        return event;
    }

    match event_type {
        K_CG_EVENT_MOUSE_MOVED
        | K_CG_EVENT_LEFT_MOUSE_DRAGGED
        | K_CG_EVENT_RIGHT_MOUSE_DRAGGED
        | K_CG_EVENT_OTHER_MOUSE_DRAGGED => {
            let dx = unsafe { CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_X) } as i32;
            let dy = unsafe { CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_Y) } as i32;
            if dx != 0 || dy != 0 {
                let _ = ctx.tx.send(CaptureEvent::Input(InputEvent::MouseMove { dx, dy }));
            }
        }
        K_CG_EVENT_LEFT_MOUSE_DOWN => {
            let _ = ctx.tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            }));
        }
        K_CG_EVENT_LEFT_MOUSE_UP => {
            let _ = ctx.tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            }));
        }
        K_CG_EVENT_RIGHT_MOUSE_DOWN => {
            let _ = ctx.tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: true,
            }));
        }
        K_CG_EVENT_RIGHT_MOUSE_UP => {
            let _ = ctx.tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: false,
            }));
        }
        K_CG_EVENT_OTHER_MOUSE_DOWN => {
            let _ = ctx.tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                button: MouseButton::Middle,
                pressed: true,
            }));
        }
        K_CG_EVENT_OTHER_MOUSE_UP => {
            let _ = ctx.tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                button: MouseButton::Middle,
                pressed: false,
            }));
        }
        K_CG_EVENT_SCROLL_WHEEL => {
            let dy = unsafe { CGEventGetIntegerValueField(event, K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_1) } as i32;
            let dx = unsafe { CGEventGetIntegerValueField(event, K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_2) } as i32;
            if dx != 0 || dy != 0 {
                let _ = ctx.tx.send(CaptureEvent::Input(InputEvent::MouseScroll { dx, dy }));
            }
        }
        K_CG_EVENT_KEY_DOWN | K_CG_EVENT_KEY_UP => {
            let keycode = unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) } as u16;
            let flags = unsafe { CGEventGetFlags(event) };
            let pressed = event_type == K_CG_EVENT_KEY_DOWN;

            // Ctrl+Option+Esc always releases the grab locally so the user can never get stuck.
            if pressed && keycode == 53 && (flags & FLAG_CONTROL != 0) && (flags & FLAG_ALT != 0) {
                ctx.grabbed.store(false, Ordering::SeqCst);
                apply_grab_state(false);
                let _ = ctx.tx.send(CaptureEvent::EmergencyRelease);
                return ptr::null_mut();
            }

            if let Some(code) = macos_keycode_to_protocol(keycode, flags) {
                let _ = ctx.tx.send(CaptureEvent::Input(InputEvent::Key { code, pressed }));
            }
        }
        K_CG_EVENT_FLAGS_CHANGED => {
            let flags = unsafe { CGEventGetFlags(event) };
            let changed = flags ^ ctx.last_flags;
            ctx.last_flags = flags;
            for (mask, code) in [
                (FLAG_SHIFT, KeyCode::Shift),
                (FLAG_CONTROL, KeyCode::Control),
                (FLAG_ALT, KeyCode::Alt),
                (FLAG_META, KeyCode::Meta),
            ] {
                if changed & mask != 0 {
                    let _ = ctx.tx.send(CaptureEvent::Input(InputEvent::Key {
                        code,
                        pressed: flags & mask != 0,
                    }));
                }
            }
        }
        _ => {}
    }

    ptr::null_mut()
}

fn macos_keycode_to_protocol(code: u16, flags: u64) -> Option<KeyCode> {
    let shift = flags & FLAG_SHIFT != 0;
    let caps = flags & FLAG_CAPS_LOCK != 0;
    let key = match code {
        0 => KeyCode::Char('a'),
        1 => KeyCode::Char('s'),
        2 => KeyCode::Char('d'),
        3 => KeyCode::Char('f'),
        4 => KeyCode::Char('h'),
        5 => KeyCode::Char('g'),
        6 => KeyCode::Char('z'),
        7 => KeyCode::Char('x'),
        8 => KeyCode::Char('c'),
        9 => KeyCode::Char('v'),
        11 => KeyCode::Char('b'),
        12 => KeyCode::Char('q'),
        13 => KeyCode::Char('w'),
        14 => KeyCode::Char('e'),
        15 => KeyCode::Char('r'),
        16 => KeyCode::Char('y'),
        17 => KeyCode::Char('t'),
        18 => KeyCode::Char('1'),
        19 => KeyCode::Char('2'),
        20 => KeyCode::Char('3'),
        21 => KeyCode::Char('4'),
        22 => KeyCode::Char('6'),
        23 => KeyCode::Char('5'),
        24 => KeyCode::Char('='),
        25 => KeyCode::Char('9'),
        26 => KeyCode::Char('7'),
        27 => KeyCode::Char('-'),
        28 => KeyCode::Char('8'),
        29 => KeyCode::Char('0'),
        30 => KeyCode::Char(']'),
        31 => KeyCode::Char('o'),
        32 => KeyCode::Char('u'),
        33 => KeyCode::Char('['),
        34 => KeyCode::Char('i'),
        35 => KeyCode::Char('p'),
        36 => KeyCode::Enter,
        37 => KeyCode::Char('l'),
        38 => KeyCode::Char('j'),
        39 => KeyCode::Char('\''),
        40 => KeyCode::Char('k'),
        41 => KeyCode::Char(';'),
        42 => KeyCode::Char('\\'),
        43 => KeyCode::Char(','),
        44 => KeyCode::Char('/'),
        45 => KeyCode::Char('n'),
        46 => KeyCode::Char('m'),
        47 => KeyCode::Char('.'),
        48 => KeyCode::Tab,
        49 => KeyCode::Space,
        50 => KeyCode::Char('`'),
        51 => KeyCode::Backspace,
        53 => KeyCode::Escape,
        57 => KeyCode::CapsLock,
        96 => KeyCode::F(5),
        97 => KeyCode::F(6),
        98 => KeyCode::F(7),
        99 => KeyCode::F(3),
        100 => KeyCode::F(8),
        101 => KeyCode::F(9),
        103 => KeyCode::F(11),
        109 => KeyCode::F(10),
        111 => KeyCode::F(12),
        115 => KeyCode::Home,
        116 => KeyCode::PageUp,
        117 => KeyCode::Delete,
        118 => KeyCode::F(4),
        119 => KeyCode::End,
        120 => KeyCode::F(2),
        121 => KeyCode::PageDown,
        122 => KeyCode::F(1),
        123 => KeyCode::Left,
        124 => KeyCode::Right,
        125 => KeyCode::Down,
        126 => KeyCode::Up,
        _ => return None,
    };
    Some(match key {
        KeyCode::Char(c) => KeyCode::Char(crate::apply_shift_and_caps(c, shift, caps)),
        other => other,
    })
}
