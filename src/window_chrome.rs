//! Native window chrome helpers for the frameless main window.
//!
//! Slint 1.18's `WindowMoveArea` and `resize-border-width` rely on winit's
//! `drag_window` / `drag_resize_window`. On Windows those calls go through a
//! shared `WindowState::dragging` flag that is only cleared on
//! `WM_EXITSIZEMOVE`. If Windows declines to enter a modal move loop (for
//! example when resizing a maximized window, or when the left button is
//! released before the posted message is handled), the flag stays set and
//! every later drag/resize silently does nothing.
//!
//! This module keeps title-bar dragging and edge resizing native without
//! touching winit's flag:
//! - Dragging posts `WM_NCLBUTTONDOWN(HTCAPTION)` with packed screen
//!   coordinates, and our subclass posts a synthetic `WM_LBUTTONUP` after
//!   `WM_EXITSIZEMOVE` so Slint clears its pressed state.
//! - Resizing is reported from `WM_NCHITTEST` so Windows runs its own resize
//!   loop (and never calls winit's `drag_resize_window`).

#[cfg(not(windows))]
pub fn install_window_hook() {}

#[cfg(not(windows))]
pub fn begin_window_drag() {}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetCursorPos, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsZoomed,
        PostMessageW, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT, HTRIGHT,
        HTTOP, HTTOPLEFT, HTTOPRIGHT, WM_EXITSIZEMOVE, WM_LBUTTONUP, WM_NCHITTEST,
        WM_NCLBUTTONDOWN,
    };

    /// Width of the resize grip in logical pixels (matches the old Slint
    /// `resize-border-width: 6px`).
    const RESIZE_BORDER_LOGICAL: f64 = 6.0;
    const CHROME_SUBCLASS_ID: usize = 0xDEC1;

    /// A drag was started from the title bar and its real `WM_LBUTTONUP` may
    /// be swallowed by the modal move loop.
    static DRAG_RELEASE_PENDING: AtomicBool = AtomicBool::new(false);

    fn find_app_window() -> Option<HWND> {
        let hwnd = unsafe { FindWindowW(PCWSTR::null(), w!("Decro")) }.ok()?;
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        (pid == std::process::id()).then_some(hwnd)
    }

    fn try_install() {
        let Some(hwnd) = find_app_window() else {
            slint::Timer::single_shot(Duration::from_millis(100), try_install);
            return;
        };
        let installed =
            unsafe { SetWindowSubclass(hwnd, Some(chrome_subclass_proc), CHROME_SUBCLASS_ID, 0) };
        if installed.as_bool() {
            crate::logger::log("info", "window", "chrome subclass installed");
        } else {
            crate::logger::log("warn", "window", "chrome subclass install failed");
        }
    }

    pub fn install_window_hook() {
        try_install();
    }

    /// Start a native window move from the custom title bar.
    pub fn begin_window_drag() {
        let Some(hwnd) = find_app_window() else {
            return;
        };
        let mut point = POINT { x: 0, y: 0 };
        let _ = unsafe { GetCursorPos(&mut point) };
        // WM_NCLBUTTONDOWN carries two signed 16-bit screen coordinates packed
        // into lParam (low word x, high word y).
        let packed =
            (((point.y as i16 as u16) as usize) << 16) | ((point.x as i16 as u16) as usize);
        DRAG_RELEASE_PENDING.store(true, Ordering::Relaxed);
        let _ = unsafe { ReleaseCapture() };
        let _ = unsafe {
            PostMessageW(
                Some(hwnd),
                WM_NCLBUTTONDOWN,
                WPARAM(HTCAPTION as usize),
                LPARAM(packed as isize),
            )
        };
    }

    /// Hit-test the window edges so Windows resizes frameless windows natively.
    /// Maximized windows are left alone (no resize on edges).
    fn resize_hit_test(hwnd: HWND, lparam: LPARAM) -> Option<isize> {
        unsafe {
            if IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return None;
            }
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            let _ = GetWindowRect(hwnd, &mut rect);
            if rect.right <= rect.left || rect.bottom <= rect.top {
                return None;
            }
            let dpi = GetDpiForWindow(hwnd);
            let scale = if dpi == 0 { 1.0 } else { dpi as f64 / 96.0 };
            let border = ((RESIZE_BORDER_LOGICAL * scale).round() as i32).max(4);
            let raw = lparam.0 as u32;
            let x = (raw & 0xffff) as u16 as i16 as i32;
            let y = ((raw >> 16) & 0xffff) as u16 as i16 as i32;
            let west = x < rect.left + border;
            let east = x >= rect.right - border;
            let north = y < rect.top + border;
            let south = y >= rect.bottom - border;
            match (west, east, north, south) {
                (true, _, true, _) => Some(HTTOPLEFT as isize),
                (_, true, true, _) => Some(HTTOPRIGHT as isize),
                (true, _, _, true) => Some(HTBOTTOMLEFT as isize),
                (_, true, _, true) => Some(HTBOTTOMRIGHT as isize),
                (true, _, _, _) => Some(HTLEFT as isize),
                (_, true, _, _) => Some(HTRIGHT as isize),
                (_, _, true, _) => Some(HTTOP as isize),
                (_, _, _, true) => Some(HTBOTTOM as isize),
                _ => None,
            }
        }
    }

    unsafe extern "system" fn chrome_subclass_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        if message == WM_NCHITTEST {
            let default = DefSubclassProc(hwnd, message, wparam, lparam);
            if default.0 == HTCLIENT as isize {
                if let Some(hit) = resize_hit_test(hwnd, lparam) {
                    return LRESULT(hit);
                }
            }
            return default;
        }
        if message == WM_EXITSIZEMOVE {
            let result = DefSubclassProc(hwnd, message, wparam, lparam);
            if DRAG_RELEASE_PENDING.swap(false, Ordering::Relaxed) {
                // The modal move loop consumed the real release; hand Slint a
                // synthetic one so its TouchArea does not stay pressed.
                let _ = PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), lparam);
            }
            return result;
        }
        if message == WM_LBUTTONUP {
            // A normal release (no modal move loop ran) clears the pending
            // marker so a later WM_EXITSIZEMOVE cannot post a stale release.
            DRAG_RELEASE_PENDING.store(false, Ordering::Relaxed);
        }
        DefSubclassProc(hwnd, message, wparam, lparam)
    }
}

#[cfg(windows)]
pub use imp::{begin_window_drag, install_window_hook};
