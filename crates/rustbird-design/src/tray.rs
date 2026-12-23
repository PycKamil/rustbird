// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Windows notification-area icon, hide-to-tray window helpers and the
//! desktop notification sound. Other platforms get no-op stubs (GPUI still
//! posts native notifications there).

use std::sync::mpsc::Receiver;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    Show,
    Quit,
}

/// Start the tray icon once per process and hand its event receiver to the
/// current main window. Returns `None` on platforms without a tray backend.
pub fn take_receiver() -> Option<Receiver<TrayEvent>> {
    #[cfg(target_os = "windows")]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Mutex;
        static STARTED: AtomicBool = AtomicBool::new(false);
        static RX: Mutex<Option<Receiver<TrayEvent>>> = Mutex::new(None);
        if !STARTED.swap(true, Ordering::SeqCst) {
            if let Some(rx) = imp::spawn_tray() {
                if let Ok(mut slot) = RX.lock() {
                    *slot = Some(rx);
                }
            }
        }
        RX.lock().ok().and_then(|mut slot| slot.take())
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Raw HWND of a GPUI window on Windows; `None` elsewhere.
pub fn window_hwnd(window: &gpui::Window) -> Option<isize> {
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let handle = HasWindowHandle::window_handle(window).ok()?;
        match handle.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
            _ => None,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = window;
        None
    }
}

pub fn hide_window(hwnd: isize) {
    #[cfg(target_os = "windows")]
    {
        if hwnd != 0 {
            unsafe {
                imp::ShowWindow(hwnd as imp::HWND, imp::SW_HIDE);
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
    }
}

pub fn show_window(hwnd: isize) {
    #[cfg(target_os = "windows")]
    {
        if hwnd != 0 {
            unsafe {
                let h = hwnd as imp::HWND;
                if imp::IsIconic(h) != 0 {
                    imp::ShowWindow(h, imp::SW_RESTORE);
                }
                imp::ShowWindow(h, imp::SW_SHOW);
                imp::SetForegroundWindow(h);
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
    }
}

pub fn window_is_minimized(hwnd: isize) -> bool {
    #[cfg(target_os = "windows")]
    {
        if hwnd == 0 {
            return false;
        }
        unsafe { imp::IsIconic(hwnd as imp::HWND) != 0 }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
        false
    }
}

/// Remember the main window handle so notification clicks can restore it
/// even when the window is hidden in the tray.
pub fn remember_main_window(hwnd: Option<isize>) {
    #[cfg(target_os = "windows")]
    {
        imp::MAIN_HWND.store(hwnd.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
    }
}

pub fn show_main_window() {
    #[cfg(target_os = "windows")]
    {
        let hwnd = imp::MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed);
        show_window(hwnd);
    }
}

/// If another Rustbird main window is already open, restore/foreground it
/// and return true. Used to prevent two GUI processes writing one profile.
pub fn focus_existing_window() -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;
        let title: Vec<u16> = "Bloodbird\0".encode_utf16().collect();
        let hwnd = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
        if hwnd.is_null() {
            return false;
        }
        show_window(hwnd as isize);
        true
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Play the user's notification sound asynchronously. Windows uses the
/// system "SystemNotification" sound scheme alias and falls back to the
/// default beep if that alias is not configured.
pub fn play_notification_sound() {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC, SND_NODEFAULT};
        let alias: Vec<u16> = "SystemNotification\0".encode_utf16().collect();
        let played = unsafe {
            PlaySoundW(
                alias.as_ptr(),
                std::ptr::null_mut(),
                SND_ALIAS | SND_ASYNC | SND_NODEFAULT,
            )
        };
        if played == 0 {
            unsafe {
                windows_sys::Win32::System::Diagnostics::Debug::MessageBeep(
                    windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONASTERISK,
                );
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("afplay")
            .arg("/System/Library/Sounds/Glass.aiff")
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("canberra-gtk-play")
            .args(["-i", "complete"])
            .spawn();
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::{Receiver, TrayEvent};
    use std::mem::size_of;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::AtomicIsize;
    use std::sync::mpsc::{channel, Sender};
    use std::sync::{Mutex, OnceLock};

    pub use windows_sys::Win32::Foundation::HWND;
    pub use windows_sys::Win32::UI::WindowsAndMessaging::{
        IsIconic, SetForegroundWindow, ShowWindow, SW_HIDE, SW_RESTORE, SW_SHOW,
    };

    pub static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

    const TRAY_ID: u32 = 1;
    const CALLBACK_MSG: u32 = WM_APP + 1;
    const MENU_OPEN: usize = 1;
    const MENU_QUIT: usize = 2;

    use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetMessagePos, GetMessageW, LoadIconW, PostMessageW, PostQuitMessage,
        RegisterClassExW, TrackPopupMenu, TranslateMessage, IDI_APPLICATION, MF_STRING, MSG,
        TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_DESTROY, WM_LBUTTONDBLCLK,
        WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSEXW,
    };

    static TX: OnceLock<Mutex<Sender<TrayEvent>>> = OnceLock::new();

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn send(event: TrayEvent) {
        if let Some(tx) = TX.get() {
            if let Ok(tx) = tx.lock() {
                let _ = tx.send(event);
            }
        }
    }

    pub(super) fn spawn_tray() -> Option<Receiver<TrayEvent>> {
        let (tx, rx) = channel();
        let _ = TX.set(Mutex::new(tx));
        std::thread::Builder::new()
            .name("bloodbird-tray".into())
            .spawn(|| unsafe { run_tray() })
            .ok()?;
        Some(rx)
    }

    unsafe fn run_tray() {
        let hinstance = GetModuleHandleW(null());
        let class_name = wide("BloodbirdTrayWindow");
        let window_title = wide("Bloodbird");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tray_wndproc),
            hInstance: hinstance,
            lpszClassName: class_name.as_ptr(),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        );
        if hwnd.is_null() {
            return;
        }
        let mut icon = LoadIconW(hinstance, std::ptr::without_provenance(1usize));
        if icon.is_null() {
            icon = LoadIconW(null_mut(), IDI_APPLICATION);
        }
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = CALLBACK_MSG;
        nid.hIcon = icon;
        let tip = wide("Bloodbird");
        for (dst, src) in nid.szTip.iter_mut().zip(tip.iter()) {
            *dst = *src;
        }
        if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
            DestroyWindow(hwnd);
            return;
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let mut cleanup: NOTIFYICONDATAW = std::mem::zeroed();
        cleanup.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        cleanup.hWnd = hwnd;
        cleanup.uID = TRAY_ID;
        Shell_NotifyIconW(NIM_DELETE, &cleanup);
    }

    unsafe fn show_menu(hwnd: HWND) {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let open = wide("Open Bloodbird");
        let quit = wide("Quit Bloodbird");
        AppendMenuW(menu, MF_STRING, MENU_OPEN, open.as_ptr());
        AppendMenuW(menu, MF_STRING, MENU_QUIT, quit.as_ptr());
        let pos = GetMessagePos();
        let x = (pos & 0xffff) as i16 as i32;
        let y = ((pos >> 16) & 0xffff) as i16 as i32;
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            x,
            y,
            0,
            hwnd,
            null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        match cmd as usize {
            MENU_OPEN => send(TrayEvent::Show),
            MENU_QUIT => send(TrayEvent::Quit),
            _ => {}
        }
    }

    unsafe extern "system" fn tray_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            CALLBACK_MSG => {
                match (lparam as u32) & 0xffff {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => send(TrayEvent::Show),
                    WM_RBUTTONUP => show_menu(hwnd),
                    _ => {}
                }
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}
