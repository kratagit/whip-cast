//! Win32 pieces of the C# app, ported: `WindowManager.cs` (finding Discord, positioning, owner
//! and fullscreen tricks), `GlobalHotkey.cs` (low-level keyboard hook) and `Program.cs`'s
//! single-instance mutex.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, w};

pub fn hwnd(raw: isize) -> HWND {
    HWND(raw as *mut _)
}

// ---------------------------------------------------------------- single instance (Program.cs)

/// Takes the same named mutex as the C# build, so the two can never run at once either.
/// Returns false, after telling the user, when another instance already holds it.
pub fn claim_single_instance() -> bool {
    unsafe {
        // WHIPCAST_DEV_INSTANCE=1 runs a separate test instance next to the user's own one.
        let name = if std::env::var_os("WHIPCAST_DEV_INSTANCE").is_some() {
            w!("Global\\whip-cast_SingleInstance_Mutex_dev")
        } else {
            w!("Global\\whip-cast_SingleInstance_Mutex")
        };
        let handle = CreateMutexW(None, false, name);
        if handle.is_ok() && GetLastError() != ERROR_ALREADY_EXISTS {
            // Held for the life of the process; the OS releases it on exit.
            std::mem::forget(handle);
            return true;
        }
        MessageBoxW(
            None,
            w!("WhipCast is already running.\n\nPlease check your taskbar for the settings window, or use your configured hotkey to toggle the stream visibility."),
            w!("WhipCast"),
            MB_OK | MB_ICONINFORMATION,
        );
        false
    }
}

// ---------------------------------------------------------------- windows (WindowManager.cs)

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WinRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl From<RECT> for WinRect {
    fn from(r: RECT) -> Self {
        Self { x: r.left, y: r.top, w: r.right - r.left, h: r.bottom - r.top }
    }
}

/// The first visible window titled "Discord" or "… - Discord" that is wider than 200 px
/// (narrower ones are Discord's transient mini-windows).
pub fn find_discord() -> Option<isize> {
    unsafe extern "system" fn visit(h: HWND, found: LPARAM) -> BOOL {
        unsafe {
            if IsWindowVisible(h).as_bool() {
                let mut buf = [0u16; 512];
                let n = GetWindowTextW(h, &mut buf);
                if n > 0 {
                    let title = String::from_utf16_lossy(&buf[..n as usize]);
                    if title == "Discord" || title.ends_with(" - Discord") {
                        if window_rect(h.0 as isize).is_some_and(|r| r.w > 200) {
                            *(found.0 as *mut isize) = h.0 as isize;
                            return false.into();
                        }
                    }
                }
            }
            true.into()
        }
    }
    let mut found: isize = 0;
    unsafe {
        let _ = EnumWindows(Some(visit), LPARAM(&raw mut found as isize));
    }
    (found != 0).then_some(found)
}

pub fn window_rect(h: isize) -> Option<WinRect> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd(h), &mut r).ok().map(|_| r.into()) }
}

pub fn is_window(h: isize) -> bool {
    unsafe { IsWindow(Some(hwnd(h))).as_bool() }
}

pub fn is_iconic(h: isize) -> bool {
    unsafe { IsIconic(hwnd(h)).as_bool() }
}

pub fn is_visible(h: isize) -> bool {
    unsafe { IsWindowVisible(hwnd(h)).as_bool() }
}

pub fn show(h: isize, visible: bool) {
    unsafe {
        let _ = ShowWindow(hwnd(h), if visible { SW_SHOWNA } else { SW_HIDE });
    }
}

/// Attached-mode window style: a tool window (no taskbar button, no Alt+Tab entry).
pub fn make_tool_window(h: isize) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd(h), GWL_EXSTYLE);
        let ex = (ex | WS_EX_TOOLWINDOW.0 as isize) & !(WS_EX_APPWINDOW.0 as isize);
        SetWindowLongPtrW(hwnd(h), GWL_EXSTYLE, ex);
    }
}

/// Sets (or with 0 clears) the owner window, which is what `GWL_HWNDPARENT` means for a
/// top-level window: an owned window stays above its owner and minimizes with it.
pub fn set_owner(h: isize, owner: isize) {
    unsafe {
        SetWindowLongPtrW(hwnd(h), GWL_HWNDPARENT, owner);
    }
}

/// The attached overlay's rect: Discord's rect inset by the offsets and margins, at least
/// 100x100 px (same arithmetic as the C# timer).
pub fn overlay_rect(discord: WinRect, p: crate::config::Placement) -> WinRect {
    WinRect {
        x: discord.x + p.offset_x as i32,
        y: discord.y + p.offset_y as i32,
        w: (discord.w - p.offset_x as i32 - p.margin_right as i32).max(100),
        h: (discord.h - p.offset_y as i32 - p.margin_bottom as i32).max(100),
    }
}

/// Moves without touching z-order or focus, showing the window if it was hidden.
pub fn place(h: isize, r: WinRect) {
    unsafe {
        let _ = SetWindowPos(
            hwnd(h),
            None,
            r.x,
            r.y,
            r.w,
            r.h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
        );
    }
}

/// Attached fullscreen: detach from Discord and cover the monitor Discord is on, topmost.
pub fn enter_attached_fullscreen(h: isize, discord: isize) {
    unsafe {
        set_owner(h, 0);
        let monitor = MonitorFromWindow(hwnd(discord), MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let m = WinRect::from(info.rcMonitor);
            if m.w > 0 && m.h > 0 {
                let _ = SetWindowPos(hwnd(h), Some(HWND_TOPMOST), m.x, m.y, m.w, m.h, SWP_SHOWWINDOW);
            }
        }
    }
}

/// Undo [`enter_attached_fullscreen`]: owned by Discord again, no longer topmost. Size and
/// position are left to the tracking tick (whose cache the caller must invalidate).
pub fn leave_attached_fullscreen(h: isize, discord: isize) {
    unsafe {
        set_owner(h, discord);
        let _ = SetWindowPos(hwnd(h), Some(HWND_NOTOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
    }
}

/// The immersive dark title bar the C# form asks DWM for in standalone mode.
pub fn dark_title_bar(h: isize) {
    let on: i32 = 1;
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd(h), DWMWA_USE_IMMERSIVE_DARK_MODE, (&raw const on).cast(), 4);
    }
}

// ---------------------------------------------------------------- hotkeys (GlobalHotkey.cs)

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hotkey {
    ToggleStream,
    ToggleMode,
    /// Tray: show the window and open the settings menu.
    OpenSettings,
    /// Tray: quit.
    Exit,
}

/// Left-hand modifier codes stand for "either side", as in the C# matcher.
const VK_LSHIFT: u32 = 0xA0;
const VK_LCONTROL: u32 = 0xA2;
const VK_LMENU: u32 = 0xA4;

/// Parses "f7+f8", "ctrl+shift+s" and the like: `+`-separated names from .NET's `Keys` enum
/// (case-insensitive, also numeric codes), plus "ctrl", "alt" and "shift".
pub fn parse_hotkey(text: &str) -> Vec<u32> {
    text.to_lowercase().split('+').filter_map(|part| key_code(part.trim())).collect()
}

fn key_code(name: &str) -> Option<u32> {
    if name.is_empty() {
        return None;
    }
    if let Ok(n) = name.parse::<u32>() {
        return (n > 0 && n < 256).then_some(n);
    }
    let b = name.as_bytes();
    if b.len() == 1 && b[0].is_ascii_lowercase() {
        return Some(b[0].to_ascii_uppercase() as u32);
    }
    if b.len() == 2 && b[0] == b'd' && b[1].is_ascii_digit() {
        return Some(b[1] as u32);
    }
    if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
        return (1..=24).contains(&n).then_some(0x70 + n - 1);
    }
    if let Some(n) = name.strip_prefix("numpad").and_then(|n| n.parse::<u32>().ok()) {
        return (n <= 9).then_some(0x60 + n);
    }
    Some(match name {
        "ctrl" | "control" | "controlkey" | "lcontrolkey" => VK_LCONTROL,
        "rcontrolkey" => 0xA3,
        "alt" | "menu" | "lmenu" => VK_LMENU,
        "rmenu" => 0xA5,
        "shift" | "shiftkey" | "lshiftkey" => VK_LSHIFT,
        "rshiftkey" => 0xA1,
        "lwin" => 0x5B,
        "rwin" => 0x5C,
        "space" => 0x20,
        "enter" | "return" => 0x0D,
        "escape" | "esc" => 0x1B,
        "tab" => 0x09,
        "back" | "backspace" => 0x08,
        "insert" => 0x2D,
        "delete" => 0x2E,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "prior" => 0x21,
        "pagedown" | "next" => 0x22,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "pause" => 0x13,
        "capital" | "capslock" => 0x14,
        "scroll" => 0x91,
        "numlock" => 0x90,
        "printscreen" | "snapshot" => 0x2C,
        "multiply" => 0x6A,
        "add" => 0x6B,
        "subtract" => 0x6D,
        "decimal" => 0x6E,
        "divide" => 0x6F,
        "oemtilde" | "oem3" => 0xC0,
        "oemminus" => 0xBD,
        "oemplus" => 0xBB,
        "oemopenbrackets" | "oem4" => 0xDB,
        "oemclosebrackets" | "oem6" => 0xDD,
        "oempipe" | "oem5" => 0xDC,
        "oemsemicolon" | "oem1" => 0xBA,
        "oemquotes" | "oem7" => 0xDE,
        "oemcomma" => 0xBC,
        "oemperiod" => 0xBE,
        "oemquestion" | "oem2" => 0xBF,
        "volumemute" => 0xAD,
        "volumedown" => 0xAE,
        "volumeup" => 0xAF,
        "medianexttrack" => 0xB0,
        "mediaprevioustrack" => 0xB1,
        "mediastop" => 0xB2,
        "mediaplaypause" => 0xB3,
        _ => return None,
    })
}

/// Where a key event came from: the global hook, or our own window's key events.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    Hook,
    Window,
}

/// One combination and the keys currently held, like one C# `GlobalHotkey` instance.
#[derive(Default)]
struct Combo {
    target: Vec<u32>,
    pressed: HashSet<u32>,
}

impl Combo {
    fn held(pressed: &HashSet<u32>, k: u32) -> bool {
        pressed.contains(&k)
            || match k {
                VK_LCONTROL => pressed.contains(&0xA3),
                VK_LMENU => pressed.contains(&0xA5),
                VK_LSHIFT => pressed.contains(&0xA1),
                _ => false,
            }
    }
}

struct HookState {
    combos: [Combo; 2],
    /// When the hook last saw each key go down. A window key event for a key the hook has
    /// just seen is the same keystroke delivered twice, and is skipped.
    hook_down: std::collections::HashMap<u32, std::time::Instant>,
    /// Keys physically held, per source. A second "down" for a held key is auto-repeat (or
    /// winit reporting the same press twice) and must not complete a combination again.
    held: [HashSet<u32>; 2],
    notify: Box<dyn Fn(Hotkey) + Send>,
}

static HOOK: OnceLock<Mutex<HookState>> = OnceLock::new();

/// Installs the WH_KEYBOARD_LL hook on a dedicated thread with its own message loop, so
/// key events are serviced promptly no matter what the UI thread is doing. `notify` runs on
/// that thread when a combination completes.
pub fn install_hotkeys(notify: impl Fn(Hotkey) + Send + 'static) {
    let state = HookState {
        combos: Default::default(),
        hook_down: Default::default(),
        held: Default::default(),
        notify: Box::new(notify),
    };
    if HOOK.set(Mutex::new(state)).is_err() {
        return;
    }
    std::thread::Builder::new()
        .name("hotkeys".into())
        .spawn(|| unsafe {
            // Like the C# hook: the module handle of our own executable.
            let module = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).ok().map(|m| m.into());
            match SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), module, 0) {
                Ok(_) => {}
                Err(e) => {
                    eprintln!("[hotkey] hook failed: {e}");
                    return;
                }
            }
            create_tray();
            // Hook callbacks and tray notifications are delivered while this thread waits.
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .expect("spawn hotkey thread");
}

// ---------------------------------------------------------------- tray icon

/// State the tray menu shows as check marks; kept current by the UI thread.
pub static TRAY_VISIBLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
pub static TRAY_ATTACHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

const WM_TRAY: u32 = WM_APP + 1;
const CMD_STREAM: usize = 1;
const CMD_ATTACH: usize = 2;
const CMD_SETTINGS: usize = 3;
const CMD_EXIT: usize = 4;

fn notify(h: Hotkey) {
    if let Some(m) = HOOK.get() {
        if let Ok(s) = m.lock() {
            (s.notify)(h);
        }
    }
}

/// A notification-area icon, always reachable even when no window is on screen (attached mode
/// with Discord minimized, or the stream hidden): left click opens the settings, right click
/// a menu with the visibility and attach toggles. Runs on the hotkey thread's message loop.
unsafe fn create_tray() {
    use windows::Win32::UI::Shell::*;
    unsafe {
        let module = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap_or_default();
        let class = w!("WhipCastTray");
        let wc = WNDCLASSW { lpfnWndProc: Some(tray_proc), hInstance: module.into(), lpszClassName: class, ..Default::default() };
        if RegisterClassW(&wc) == 0 {
            eprintln!("[tray] RegisterClassW failed: {}", windows::core::Error::from_thread());
        }
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("WhipCast"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(module.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("[tray] window: {e}");
                return;
            }
        };
        let icon = LoadImageW(
            Some(module.into()),
            windows::core::PCWSTR(1 as _),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_DEFAULTCOLOR,
        )
        .map(|h| HICON(h.0))
        .unwrap_or_default();
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: icon,
            ..Default::default()
        };
        for (d, c) in data.szTip.iter_mut().zip("WhipCast".encode_utf16()) {
            *d = c;
        }
        if !Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
            eprintln!("[tray] Shell_NotifyIconW failed");
        }
        TRAY_DATA.set(TrayData(data)).ok();
    }
}

struct TrayData(windows::Win32::UI::Shell::NOTIFYICONDATAW);
unsafe impl Send for TrayData {}
unsafe impl Sync for TrayData {}
static TRAY_DATA: OnceLock<TrayData> = OnceLock::new();

/// Removes the tray icon (call on exit, or it lingers until the mouse passes over it).
pub fn remove_tray() {
    if let Some(d) = TRAY_DATA.get() {
        unsafe {
            let _ = windows::Win32::UI::Shell::Shell_NotifyIconW(windows::Win32::UI::Shell::NIM_DELETE, &d.0);
        }
    }
}

unsafe extern "system" fn tray_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_TRAY {
            match lparam.0 as u32 {
                WM_LBUTTONUP => notify(Hotkey::OpenSettings),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_tray_menu(hwnd),
                _ => {}
            }
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

unsafe fn show_tray_menu(hwnd: HWND) {
    use std::sync::atomic::Ordering;
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let check = |on: bool| if on { MF_CHECKED } else { MF_UNCHECKED };
        let _ = AppendMenuW(menu, MF_STRING | check(TRAY_VISIBLE.load(Ordering::Relaxed)), CMD_STREAM, w!("Show stream"));
        let _ = AppendMenuW(menu, MF_STRING | check(TRAY_ATTACHED.load(Ordering::Relaxed)), CMD_ATTACH, w!("Attach to Discord"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, CMD_SETTINGS, w!("Settings..."));
        let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT, w!("Exit WhipCast"));
        let mut pt = windows::Win32::Foundation::POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Without this the menu does not close when clicking elsewhere (documented quirk).
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, None, hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            CMD_STREAM => notify(Hotkey::ToggleStream),
            CMD_ATTACH => notify(Hotkey::ToggleMode),
            CMD_SETTINGS => notify(Hotkey::OpenSettings),
            CMD_EXIT => notify(Hotkey::Exit),
            _ => {}
        }
    }
}

pub fn set_hotkeys(stream: &str, mode: &str) {
    if let Some(m) = HOOK.get() {
        let mut s = m.lock().unwrap();
        s.combos[0] = Combo { target: parse_hotkey(stream), ..Default::default() };
        s.combos[1] = Combo { target: parse_hotkey(mode), ..Default::default() };
    }
}

/// Shared by the global hook and the window's own key events. Windows does not run the
/// low-level hook for input aimed at a window of this very process (seen when our window is
/// in the foreground), so the window's key events are fed in too. The hook always sees a
/// keystroke before the window does; a window event for a key the hook already reported is
/// the same keystroke twice and is ignored, so each source covers exactly the other's gap.
pub fn feed_key(source: KeySource, vk: u32, down: bool) {
    let Some(m) = HOOK.get() else { return };
    let Ok(mut s) = m.try_lock() else { return };
    let now = std::time::Instant::now();
    match source {
        KeySource::Hook if down => {
            s.hook_down.insert(vk, now);
        }
        KeySource::Window if down => {
            let seen = s.hook_down.get(&vk).is_some_and(|t| now.duration_since(*t) < std::time::Duration::from_secs(1));
            if seen {
                return;
            }
        }
        _ => {}
    }
    let held = &mut s.held[source as usize];
    if down && !held.insert(vk) {
        return;
    }
    if !down {
        held.remove(&vk);
    }
    let mut fired = Vec::new();
    for (i, combo) in s.combos.iter_mut().enumerate() {
        if !down {
            combo.pressed.remove(&vk);
            continue;
        }
        combo.pressed.insert(vk);
        if !combo.target.is_empty() && combo.target.iter().all(|&k| Combo::held(&combo.pressed, k)) {
            // Cleared so holding the keys does not fire again on auto-repeat.
            combo.pressed.clear();
            fired.push(if i == 0 { Hotkey::ToggleStream } else { Hotkey::ToggleMode });
        }
    }
    for h in fired {
        (s.notify)(h);
    }
}

/// The virtual-key code for a scan code from a window key event (`0xE0..` for extended keys).
pub fn scancode_to_vk(scancode: u32) -> Option<u32> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VSC_TO_VK_EX, MapVirtualKeyW};
    let vk = unsafe { MapVirtualKeyW(scancode, MAPVK_VSC_TO_VK_EX) };
    (vk != 0).then_some(vk)
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let vk = unsafe { (*(lparam.0 as *const KBDLLHOOKSTRUCT)).vkCode };
        match wparam.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => feed_key(KeySource::Hook, vk, true),
            WM_KEYUP | WM_SYSKEYUP => feed_key(KeySource::Hook, vk, false),
            _ => {}
        }
    }
    // Never swallow the key: other apps still see it, as with the C# hook.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
